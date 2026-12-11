//! Per-cell index registry (M4.5-S03, ADR-0216 D10; registration surface
//! ADR-0072 D2): the §3.2-frozen entry `{index id, generation, ns, path
//! program bytes, key type, state}`, one [`OrderedMap`] tree per entry
//! (scheme chosen by [`IndexKeyType::fixed8`]), the lifecycle state
//! machine whose transitions are the only way planning sees an index,
//! and the `idx_tree_bytes`/`idx_slack_bytes` memory domains (L5).
//!
//! Two state scopes share one vocabulary ([`IndexState`]): the
//! **catalog** state (replicated to every cell by the DDL fan; planning
//! reads it — never per-cell state, or the partially-ready-fleet query
//! §3.1 forbids comes back) and this cell's **machine** state (its own
//! backfill progress, published to the control-plane `IndexBoard`).
//! The registry is never probed on the data plane: S04's mutation path
//! reads a cached per-namespace flag recomputed here at DDL transitions
//! (ADR-0072 D2), and everything else is DDL/MAINTAIN-rate work.

use core::num::NonZeroU32;

use inf_log::NsId;

use crate::index_alias::AliasView;
use crate::index_key::{INDEX_KEY_ENCODING_VERSION, IndexKeyType};
use crate::instance::InstanceStamp;
use crate::ns::valid_ns_name;
use crate::ordered::{
    AppendError, FitState, Fixed8, Keep, OrderedCursor, OrderedMap, OrderedMapBacking,
    OrderedMapError, OrderedMapInvalid, OrderedMapMemory, PkRef, Taken, TreeStage, VarKey,
};

/// First allocatable index id; `IndexId(0)` is reserved (the board's
/// "no report" null — ADR-0216 D10).
pub const FIRST_INDEX_ID: u32 = 1;

/// First generation; 0 is reserved like the id null.
pub const FIRST_INDEX_GENERATION: u64 = 1;

/// Live index declarations per node (ADR-0216 D10): a typed refusal at
/// create, the readiness board's fixed size, and a documented limit —
/// 3× the DynamoDB per-table GSI cap.
pub const INDEXES_PER_NODE_MAX: usize = 64;

/// Cap on stored path-program bytes (decode strictness; real programs
/// are far smaller — the M3 parser caps text well below this).
pub const INDEX_PROGRAM_MAX: usize = 4096;

/// Node-unique index id, allocated once from the catalog counter and
/// never reused (the ADR-0015 D2 namespace-id rule, applied verbatim).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct IndexId(pub u32);

/// Lifecycle state (§3.2 freeze; transitions per ADR-0075 D3). Used at
/// both scopes — see the module docs.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum IndexState {
    /// Registered; distribution/backfill not yet started.
    Declared,
    /// Contents building (initial backfill or post-restart rebuild).
    Backfilling,
    /// Complete and servable — the only state planning accepts.
    Ready,
    /// Teardown in progress; no new statement plans against it.
    Dropping,
}

impl IndexState {
    pub fn name(self) -> &'static str {
        match self {
            IndexState::Declared => "declared",
            IndexState::Backfilling => "backfilling",
            IndexState::Ready => "ready",
            IndexState::Dropping => "dropping",
        }
    }

    /// The edge set at both scopes (ADR-0216 D2): no edge leaves `Ready`
    /// inside a generation; a rebuild is its own function and moves the
    /// generation ([`IndexRegistry::rebuild`]).
    fn can_transition(self, to: IndexState) -> bool {
        use IndexState::{Backfilling, Declared, Dropping, Ready};
        matches!(
            (self, to),
            (Declared, Backfilling)
                | (Backfilling, Ready)
                | (Declared | Backfilling | Ready, Dropping)
        )
    }
}

/// A cell's replica of an index's catalog scope (ADR-0216 D1): the
/// catalog's state as this cell holds it, which only the flip moves to
/// `Ready`. Constructed by [`IndexRegistry::replica`] alone; the cell
/// machine's state, the same enum, never converts into it.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct ReplicaState(IndexState);

impl ReplicaState {
    /// The flip has reached this cell: a loss here asks the node-wide
    /// rebuild (ADR-0216 D6).
    #[must_use]
    pub fn is_ready(self) -> bool {
        self.0 == IndexState::Ready
    }
}

/// One index registry entry — the §3.2 freeze row as data. `state` is
/// the **catalog** state; the per-cell machine state lives beside it in
/// the registry, never in this replicated record.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IndexSpec {
    pub id: IndexId,
    /// Bumps on create and rebuild under the same name (never at boot —
    /// ADR-0216 D8; sidecars bind it exactly, ADR-0073 D5.1).
    pub generation: u64,
    /// The indexed namespace; ids `0..16` are the default dbs.
    pub ns: NsId,
    /// Unique per `(ns, name)`; the namespace-name charset.
    pub name: Vec<u8>,
    /// M3 path-program bytecode v1, opaque at rest; validated at the
    /// trust boundaries (catalog decode + DDL) by
    /// [`validate_index_program`].
    pub program: Vec<u8>,
    pub key_type: IndexKeyType,
    pub state: IndexState,
}

/// An index name: the namespace-name charset, and not the word `.SCAN`
/// reads (reserved in any case).
#[must_use]
pub fn valid_index_name(name: &[u8]) -> bool {
    const SCAN_WORD: &[u8] = b"SCAN";
    valid_ns_name(name) && !name.eq_ignore_ascii_case(SCAN_WORD)
}

/// Typed registry failures (the command layer maps them to replies).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum IndexError {
    /// Duplicate `(ns, name)` — or a duplicate id, which is a caller bug
    /// (ids are allocated once) and additionally trips a debug assert.
    Exists,
    Unknown,
    /// The target namespace is not registered (named ids only — the
    /// default dbs `0..16` are implicit; checked by the keyspace layer).
    UnknownNamespace(u32),
    InvalidName,
    /// The [`INDEXES_PER_NODE_MAX`] cap (documented limit, ADR-0216 D10).
    TooManyIndexes,
    /// An ADR-0075 D3-illegal lifecycle edge — explicit, never a silent no-op.
    InvalidTransition {
        from: IndexState,
        to: IndexState,
    },
    /// Path-program bytes failed the gauntlet; the reason names it.
    InvalidProgram(&'static str),
    /// `INF.IDX` on a tiered namespace (ADR-0072 D8a: string-only —
    /// the doc-tiering deferral; checked by the keyspace layer).
    TierRefusesIndexes,
    /// The allocator refused a `CREATE`'s validate leg the registry's or the
    /// attach block's room for one entry (ADR-0160:
    /// `ResourceRefused(Index)`).
    Reserve,
    /// A `DROP`'s validate leg found every reclaim slot holding a tree still
    /// being freed (`CapacityBusy(Index)`: the queue drains by itself).
    ReclaimFull,
    /// A rebuild named a generation at or below the current one (ADR-0216
    /// D2): a generation is never reused.
    StaleGeneration,
}

/// Why a cursor/compile binding failed (ADR-0216 D13) — S09's compile
/// check and S11's cursor decode consult this; a wrong page is
/// unrepresentable through the seam.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum IndexBindError {
    /// No such `(ns, id)` — dropped, or never existed.
    UnknownIndex,
    /// The index was rebuilt or re-created since the cursor was issued.
    StaleGeneration { bound: u64, current: u64 },
    /// The index exists but is not servable.
    NotReady(IndexState),
}

/// Why a sidecar load ended in a rebuild (M4.5-S06, ADR-0250 D6) —
/// recorded per index per boot (L10); per-index rendering rides S10's
/// `INF.IDX LIST` beside the other per-index rows.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SidecarRebuildReason {
    /// The checkpoint carried no sections for this index (never
    /// converged pre-crash, or no checkpoint at all).
    NoSidecar,
    /// Sections named a declaration the seeded catalog does not hold
    /// (dropped before the crash). Never surfaces on a row — the id no
    /// longer exists to carry one — but the state machine still
    /// swallows the stream's remaining sections.
    StaleDeclaration,
    /// Sections bound a generation the seeded catalog does not hold
    /// (rebuilt or re-created since the checkpoint — ADR-0073 D5.1).
    GenerationMismatch,
    /// Sections bound a key-encoding version this binary does not
    /// produce (ADR-0073 D5.2).
    EncodingVersion,
    /// The section's key scheme disagrees with the declared key type.
    SchemeMismatch,
    /// The pairs were maintained under other rules than this binary's
    /// (ADR-0250 D2): a tree built before ADR-0139's identity rules can
    /// hold a stale pair or lack one, and the `|G| = 1` resolve path
    /// would serve it without re-evaluating.
    MaintenanceRules,
    /// A section's `entries_before` broke the ordinal chain (writer
    /// abandonment or unattributed damage resolving here — ADR-0250
    /// D4/D6).
    NonContiguous,
    /// A pair failed the cross-section strictly-ascending canon.
    OutOfOrder,
    /// The tree refused an append (structural capacity).
    Capacity,
    /// The stream ended without a FINAL section.
    Incomplete,
    /// A section arrived after the FINAL marker.
    AfterFinal,
    /// The FINAL total disagreed with what loaded.
    TotalMismatch,
    /// The cell-local veto rose during the replayed tail (ADR-0139
    /// D5/D7): the loaded tree stopped tracking the tail at the trip,
    /// so it commits as a rebuild, never as converged + `Ready`
    /// (ADR-0250 D6).
    Degraded,
    /// The walk that takes a dead document's rows out of the loaded trees
    /// could not end within its bounds, so none of its store's is served
    /// (ADR-0250 D9).
    Unreconciled,
    /// The section was sealed at a wall clock past the one this boot judges
    /// deadlines by, or states none: a document it lacks because it was
    /// reaped can stand again (ADR-0250 D10).
    ClockBehind,
}

impl SidecarRebuildReason {
    pub fn name(self) -> &'static str {
        match self {
            SidecarRebuildReason::NoSidecar => "no-sidecar",
            SidecarRebuildReason::StaleDeclaration => "stale-declaration",
            SidecarRebuildReason::GenerationMismatch => "generation-mismatch",
            SidecarRebuildReason::EncodingVersion => "encoding-version",
            SidecarRebuildReason::SchemeMismatch => "scheme-mismatch",
            SidecarRebuildReason::MaintenanceRules => "maintenance-rules",
            SidecarRebuildReason::NonContiguous => "non-contiguous",
            SidecarRebuildReason::OutOfOrder => "out-of-order",
            SidecarRebuildReason::Capacity => "capacity",
            SidecarRebuildReason::Incomplete => "incomplete",
            SidecarRebuildReason::AfterFinal => "after-final",
            SidecarRebuildReason::TotalMismatch => "total-mismatch",
            SidecarRebuildReason::Degraded => "degraded",
            SidecarRebuildReason::Unreconciled => "unreconciled",
            SidecarRebuildReason::ClockBehind => "clock-behind",
        }
    }
}

/// The per-boot rebuild-vs-load decision, recorded for each index at every
/// boot (ADR-0250 D6).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SidecarBootDecision {
    /// The sidecar loaded whole and tail catch-up will finish the job.
    Loaded { entries: u64 },
    /// The projection rebuilds from scratch (the S05 machine).
    Rebuilt { reason: SidecarRebuildReason },
}

/// One index's tree: the projection contents, scheme-monomorphized per
/// the declared key type (ADR-0074 D1 — i64/f64/bool keys are exactly
/// 8 bytes and ride `Fixed8`; utf8 rides `VarKey`). Custody: trees live
/// in the owning store's attach block (`index_maint`, ADR-0139 D1); the
/// registry stays the catalog authority. The scheme is private: a tree
/// is built by the attach block, and nothing outside matches it apart.
pub struct IndexTree(TreeScheme);

#[cfg_attr(
    not(any(test, feature = "doc", feature = "test-support")),
    allow(
        dead_code,
        reason = "a slim build refuses index-bearing catalogs: no tree is ever built"
    )
)]
enum TreeScheme {
    Fixed8(OrderedMap<Fixed8>),
    Var(OrderedMap<VarKey>),
}

impl IndexTree {
    #[cfg(feature = "doc")]
    pub(crate) fn new(key_type: IndexKeyType, stamp: InstanceStamp) -> IndexTree {
        IndexTree::with_scheme(key_type.fixed8(), stamp)
    }

    /// A bare tree for suites that page or load one with no store behind
    /// it. Absent from shipping builds (`check-shipping-features.sh`).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn for_tests(key_type: IndexKeyType, stamp: InstanceStamp) -> IndexTree {
        IndexTree::with_scheme(key_type.fixed8(), stamp)
    }

    #[cfg(any(test, feature = "doc", feature = "test-support"))]
    fn with_scheme(fixed8: bool, stamp: InstanceStamp) -> IndexTree {
        IndexTree(if fixed8 {
            TreeScheme::Fixed8(OrderedMap::new(stamp))
        } else {
            TreeScheme::Var(OrderedMap::new(stamp))
        })
    }

    pub fn len(&self) -> u64 {
        match &self.0 {
            TreeScheme::Fixed8(map) => map.len(),
            TreeScheme::Var(map) => map.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// L5 snapshot (O(1) — the tree maintains its own attribution).
    pub fn memory(&self) -> OrderedMapMemory {
        match &self.0 {
            TreeScheme::Fixed8(map) => map.memory(),
            TreeScheme::Var(map) => map.memory(),
        }
    }

    /// Empties the tree in O(1); it is the instance `stamp` names.
    pub fn truncate(&mut self, stamp: InstanceStamp) {
        match &mut self.0 {
            TreeScheme::Fixed8(map) => map.truncate(stamp),
            TreeScheme::Var(map) => map.truncate(stamp),
        }
    }

    /// See [`OrderedMap::plant_fault`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn plant_fault(&mut self) {
        match &mut self.0 {
            TreeScheme::Fixed8(map) => map.plant_fault(),
            TreeScheme::Var(map) => map.plant_fault(),
        }
    }

    /// See [`OrderedMap::plant_heap_full`].
    #[cfg(test)]
    pub fn plant_heap_full(&mut self) {
        match &mut self.0 {
            TreeScheme::Fixed8(map) => map.plant_heap_full(),
            TreeScheme::Var(map) => map.plant_heap_full(),
        }
    }

    /// Whether [`trim_step`](Self::trim_step) can free something.
    #[inline]
    pub fn trim_marked(&self, keep: u32) -> bool {
        match &self.0 {
            TreeScheme::Fixed8(map) => map.trim_marked(keep),
            TreeScheme::Var(map) => map.trim_marked(keep),
        }
    }

    /// Frees spare chunks; see [`OrderedMap::trim_step`].
    pub fn trim_step(&mut self, budget: u32, keep: u32) -> u32 {
        match &mut self.0 {
            TreeScheme::Fixed8(map) => map.trim_step(budget, keep),
            TreeScheme::Var(map) => map.trim_step(budget, keep),
        }
    }

    /// Chunks the tree holds, spares included.
    pub fn chunks(&self) -> u64 {
        match &self.0 {
            TreeScheme::Fixed8(map) => map.chunks(),
            TreeScheme::Var(map) => map.chunks(),
        }
    }

    /// See [`OrderedMap::backing`]: at a diagnostic's rate.
    pub fn backing(&self) -> OrderedMapBacking {
        match &self.0 {
            TreeScheme::Fixed8(map) => map.backing(),
            TreeScheme::Var(map) => map.backing(),
        }
    }

    /// Owned-only draws that found nothing owned, since the tree was made.
    pub fn reserve_shorts(&self) -> u64 {
        match &self.0 {
            TreeScheme::Fixed8(map) => map.reserve_shorts(),
            TreeScheme::Var(map) => map.reserve_shorts(),
        }
    }

    /// The tree's check of itself; see [`OrderedMap::validate`].
    ///
    /// # Errors
    /// The first fault it reads.
    pub fn validate(&self) -> Result<(), OrderedMapInvalid> {
        match &self.0 {
            TreeScheme::Fixed8(map) => map.validate(),
            TreeScheme::Var(map) => map.validate(),
        }
    }

    /// Insert-if-absent on the `(typed key, pk)` pair (ADR-0072 D5
    /// idempotent entry ops — one semantics everywhere).
    ///
    /// # Errors
    /// Capacity refusals ([`OrderedMapError`]) — the tree is unchanged;
    /// S04's plan-then-commit reservation turns them into typed refusals.
    pub fn insert(&mut self, key: &[u8], entry_ref: PkRef) -> Result<bool, OrderedMapError> {
        match &mut self.0 {
            TreeScheme::Fixed8(map) => map.insert(key, entry_ref),
            TreeScheme::Var(map) => map.insert(key, entry_ref),
        }
    }

    /// Owns what `ins` inserts can draw; see [`OrderedMap::reserve`].
    ///
    /// # Errors
    /// The tree's refusal; it is as it was.
    pub fn reserve(&mut self, ins: NonZeroU32) -> Result<u32, OrderedMapError> {
        match &mut self.0 {
            TreeScheme::Fixed8(map) => map.reserve(ins),
            TreeScheme::Var(map) => map.reserve(ins),
        }
    }

    /// The admit's share for one stage, its tier the tree's choice; see
    /// [`OrderedMap::reserve_stage`].
    ///
    /// # Errors
    /// The tree's refusal; its share is as it was.
    pub fn reserve_stage(&mut self, stage: TreeStage) -> Result<Taken, OrderedMapError> {
        match &mut self.0 {
            TreeScheme::Fixed8(map) => map.reserve_stage(stage),
            TreeScheme::Var(map) => map.reserve_stage(stage),
        }
    }

    /// A held share no insert reaches any more; see [`OrderedMap::relax`].
    pub fn relax(&mut self) -> bool {
        match &mut self.0 {
            TreeScheme::Fixed8(map) => map.relax(),
            TreeScheme::Var(map) => map.relax(),
        }
    }

    /// The skip's reads; see [`OrderedMap::fit_state`].
    #[must_use]
    pub fn fit_state(&self) -> FitState {
        match &self.0 {
            TreeScheme::Fixed8(map) => map.fit_state(),
            TreeScheme::Var(map) => map.fit_state(),
        }
    }

    /// Whether the tree is as its share's admit found it; see
    /// [`OrderedMap::share_current`].
    #[must_use]
    pub fn share_current(&self) -> bool {
        match &self.0 {
            TreeScheme::Fixed8(map) => map.share_current(),
            TreeScheme::Var(map) => map.share_current(),
        }
    }

    /// The last admit's share given back; see [`OrderedMap::undo`].
    pub fn undo(&mut self) {
        match &mut self.0 {
            TreeScheme::Fixed8(map) => map.undo(),
            TreeScheme::Var(map) => map.undo(),
        }
    }

    /// The reservation's close; see [`OrderedMap::close`].
    pub fn close(&mut self, keep: Keep) {
        match &mut self.0 {
            TreeScheme::Fixed8(map) => map.close(keep),
            TreeScheme::Var(map) => map.close(keep),
        }
    }

    /// Whether a bracket's share is held; see
    /// [`OrderedMap::holds_reservation`].
    #[must_use]
    pub fn holds_reservation(&self) -> bool {
        match &self.0 {
            TreeScheme::Fixed8(map) => map.holds_reservation(),
            TreeScheme::Var(map) => map.holds_reservation(),
        }
    }

    /// Append a strictly-ascending pair — the S06 sidecar load path
    /// (ADR-0250 D5). Same semantics as `insert` on ascending input;
    /// out-of-order input refuses typed (the loader's bytes come from
    /// disk — a body-class discard, never a panic).
    ///
    /// # Errors
    /// [`AppendError`] — the tree is unchanged.
    pub fn append(&mut self, key: &[u8], entry_ref: PkRef) -> Result<(), AppendError> {
        match &mut self.0 {
            TreeScheme::Fixed8(map) => map.append(key, entry_ref),
            TreeScheme::Var(map) => map.append(key, entry_ref),
        }
    }

    /// True when the tree keys ride the `Fixed8` scheme (the sidecar
    /// meta's `key_scheme` byte — ADR-0250 D2).
    pub fn fixed8(&self) -> bool {
        matches!(self.0, TreeScheme::Fixed8(_))
    }

    /// Remove-if-present on the exact pair; `true` when it was present.
    /// `aliases` witnesses the ref's alias-group enumeration (ADR-0139
    /// D2 rule 2) — see [`OrderedMap::remove`].
    pub fn remove(&mut self, key: &[u8], aliases: &AliasView<'_>) -> bool {
        match &mut self.0 {
            TreeScheme::Fixed8(map) => map.remove(key, aliases),
            TreeScheme::Var(map) => map.remove(key, aliases),
        }
    }

    #[cfg(feature = "doc")]
    pub(crate) fn take(&mut self, key: &[u8], owed: &crate::index_reconcile::OwedRef) -> bool {
        match &mut self.0 {
            TreeScheme::Fixed8(map) => map.take(key, owed),
            TreeScheme::Var(map) => map.take(key, owed),
        }
    }

    pub fn contains(&self, key: &[u8], entry_ref: PkRef) -> bool {
        match &self.0 {
            TreeScheme::Fixed8(map) => map.contains(key, entry_ref),
            TreeScheme::Var(map) => map.contains(key, entry_ref),
        }
    }

    /// One cursor step (re-seek semantics — the S01 freeze); `None`
    /// past the end.
    pub fn cursor_next<'c>(&self, cursor: &'c mut OrderedCursor) -> Option<(&'c [u8], PkRef)> {
        match &self.0 {
            TreeScheme::Fixed8(map) => cursor.next(map),
            TreeScheme::Var(map) => cursor.next(map),
        }
    }
}

/// The per-namespace `idx_*` byte fold (L5 domains, plan-named).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexMemory {
    /// Reserved tree bytes (pools + heap, capacity — the RSS side).
    pub idx_tree_bytes: u64,
    /// Slack inside `idx_tree_bytes` (diagnostic overlay, like
    /// `doc_slack_bytes`).
    pub idx_slack_bytes: u64,
    /// Live entries across the folded trees.
    pub entries: u64,
}

impl IndexMemory {
    #[cfg(feature = "doc")]
    pub(crate) fn absorb(&mut self, m: OrderedMapMemory) {
        self.idx_tree_bytes += m.total_bytes();
        self.idx_slack_bytes += m.slack_bytes;
        self.entries += m.entries;
    }
}

struct RegEntry {
    spec: IndexSpec,
    /// This cell's machine state (backfill progress) — never replicated,
    /// never consulted by planning.
    cell_state: IndexState,
    /// ADR-0216 D8 rebuild-class hint: the pre-crash persisted state was
    /// `ready`. S06 reads it for *severity*, not outcome (ADR-0250 D6):
    /// a was-ready index that ends rebuilt was serving before the crash
    /// and now is not — that downgrade is named loudly in the boot log.
    was_ready: bool,
    /// "`Ready` at no generation" cleared (ADR-0227 D17, D21 rule 2): set by
    /// this cell's flip and a boot's `was_ready`, left by a `REBUILD`, gone
    /// with the entry. Volatile: a boot reads `was_ready` alone.
    served: bool,
    /// This boot's rebuild-vs-load decision (M4.5-S06, ADR-0250 D6).
    /// `None` until recovery decides (and forever on a fresh cell).
    sidecar_boot: Option<SidecarBootDecision>,
}

/// The per-cell registry (ADR-0072 D2; ADR-0216 D10): every declaration
/// replicated, with this cell's machine state beside it; the trees live
/// in the stores' attach blocks (ADR-0139 D1). Linear scans
/// everywhere — the entry count is ≤ [`INDEXES_PER_NODE_MAX`] and no
/// lookup is on the data plane.
pub struct IndexRegistry {
    entries: Vec<RegEntry>,
    /// Namespaces with ≥ 1 live entry, recomputed at DDL transitions —
    /// the source the store-side cached flags (S04) refresh from.
    ns_flagged: Vec<NsId>,
    /// Monotone catalog epoch (ADR-0238 D5.3): bumps on every mutation
    /// that can change what a statement compiles to — create, remove,
    /// catalog-state flip, rebuild. Cell-machine state changes do not
    /// bump it (planning reads catalog state only, ADR-0216 D13). The
    /// statement cache guards entries with the keyspace's sum of it and
    /// the namespace epoch.
    epoch: u64,
}

impl IndexRegistry {
    /// An empty registry, its epoch 0. Built only inside this crate
    /// (ADR-0238 D5.3): a registry put in a keyspace's place restarts the
    /// epoch, so only the keyspace's own seed does it, moving the
    /// namespace half past every value the sum held.
    pub(crate) fn empty() -> IndexRegistry {
        IndexRegistry { entries: Vec::new(), ns_flagged: Vec::new(), epoch: 0 }
    }

    /// Registers a declaration and creates its empty tree. `was_ready`
    /// marks a boot-seeded entry whose pre-crash state was `ready`
    /// (ADR-0216 D8); live DDL passes `false`.
    ///
    /// # Errors
    /// `InvalidName` / `InvalidProgram` / `TooManyIndexes` / `Exists` —
    /// nothing registers on any refusal.
    pub fn create(&mut self, spec: IndexSpec, was_ready: bool) -> Result<(), IndexError> {
        self.check_create(&spec)?;
        debug_assert!(spec.id.0 >= FIRST_INDEX_ID, "id 0 is reserved");
        debug_assert!(spec.generation >= FIRST_INDEX_GENERATION, "generation 0 is reserved");
        let cell_state = spec.state;
        let served = was_ready;
        self.entries.push(RegEntry { spec, cell_state, was_ready, served, sidecar_boot: None });
        self.recompute_flags();
        self.epoch += 1;
        Ok(())
    }

    /// What [`create`](Self::create) refuses, read without registering: a
    /// `CREATE`'s validate leg and its apply check the one table.
    ///
    /// # Errors
    /// As [`create`](Self::create).
    pub fn check_create(&self, spec: &IndexSpec) -> Result<(), IndexError> {
        if !valid_index_name(&spec.name) {
            return Err(IndexError::InvalidName);
        }
        if spec.program.is_empty() || spec.program.len() > INDEX_PROGRAM_MAX {
            return Err(IndexError::InvalidProgram("path program length out of range"));
        }
        if self.entries.len() >= INDEXES_PER_NODE_MAX {
            return Err(IndexError::TooManyIndexes);
        }
        if self.get(spec.ns, &spec.name).is_some() {
            return Err(IndexError::Exists);
        }
        if self.get_by_id(spec.id).is_some() {
            debug_assert!(false, "index ids are allocated once and never reused");
            return Err(IndexError::Exists);
        }
        Ok(())
    }

    /// Room for one more entry, fallibly (ADR-0160): a `CREATE`'s validate
    /// leg reserves it, so its apply's `create` cannot fail for memory.
    pub fn try_reserve_one(&mut self) -> Result<(), std::collections::TryReserveError> {
        self.entries.try_reserve(1)
    }

    /// Removes the entry and its tree (drop completion / `dropping`
    /// resumed at boot). The id stays retired forever.
    pub fn remove(&mut self, id: IndexId) -> Result<IndexSpec, IndexError> {
        let at = self.entries.iter().position(|e| e.spec.id == id).ok_or(IndexError::Unknown)?;
        let entry = self.entries.remove(at);
        self.recompute_flags();
        self.epoch += 1;
        Ok(entry.spec)
    }

    /// Drops every entry of `ns` (namespace drop takes its indexes and
    /// their trees with it); returns how many were removed.
    pub fn remove_ns(&mut self, ns: NsId) -> usize {
        let before = self.entries.len();
        self.entries.retain(|e| e.spec.ns != ns);
        let removed = before - self.entries.len();
        if removed > 0 {
            self.recompute_flags();
            self.epoch += 1;
        }
        removed
    }

    /// One catalog-state transition, checked by `can_transition` (ADR-0075
    /// D3). The rebuild edge (`Ready → Backfilling`) is not one of them:
    /// [`rebuild`](Self::rebuild) takes it with a new generation and refuses
    /// one at or below the current, because a same-generation rebuild would
    /// let stale cursors and sidecars bind the new contents.
    ///
    /// # Errors
    /// `Unknown` / the explicit `InvalidTransition`.
    pub fn set_catalog_state(&mut self, id: IndexId, to: IndexState) -> Result<(), IndexError> {
        let entry = self.entry_mut(id).ok_or(IndexError::Unknown)?;
        let from = entry.spec.state;
        if !from.can_transition(to) {
            return Err(IndexError::InvalidTransition { from, to });
        }
        entry.spec.state = to;
        // The flip sets the bit; nothing but the entry's end clears it.
        entry.served |= to == IndexState::Ready;
        self.epoch += 1;
        Ok(())
    }

    /// Rebuild: `Backfilling` at the fresh generation from the catalog
    /// allocator, from every state (ADR-0216 D2). The keyspace resets the
    /// owning store's attach tree in the same transition (ADR-0139 D1 —
    /// custody lives with the store).
    ///
    /// # Errors
    /// `Unknown`; `StaleGeneration` at or below the current generation.
    pub fn rebuild(&mut self, id: IndexId, new_generation: u64) -> Result<(), IndexError> {
        let entry = self.entry_mut(id).ok_or(IndexError::Unknown)?;
        if new_generation <= entry.spec.generation {
            return Err(IndexError::StaleGeneration);
        }
        entry.spec.generation = new_generation;
        entry.spec.state = IndexState::Backfilling;
        entry.cell_state = IndexState::Backfilling;
        // A `REBUILD` leaves the bit (ADR-0227 D21 rule 2's reverse case).
        // The plant: it clears it, and the new generation's stop marks.
        if cfg!(inf_canary_ddl_rebuild_clears_served) {
            entry.served = false;
        }
        self.epoch += 1;
        Ok(())
    }

    /// One cell-machine transition (this cell's backfill progress),
    /// same ADR-0075 D3 edge set.
    ///
    /// # Errors
    /// `Unknown` / the explicit `InvalidTransition`.
    pub fn set_cell_state(&mut self, id: IndexId, to: IndexState) -> Result<(), IndexError> {
        let entry = self.entry_mut(id).ok_or(IndexError::Unknown)?;
        let from = entry.cell_state;
        if !from.can_transition(to) {
            return Err(IndexError::InvalidTransition { from, to });
        }
        entry.cell_state = to;
        Ok(())
    }

    /// The ADR-0216 D13 binding gate — the one function compile checks
    /// and cursor decodes consult. Catalog state only (§3.1).
    ///
    /// # Errors
    /// Typed [`IndexBindError`] — a wrong page is unrepresentable here.
    pub fn validate_binding(
        &self,
        ns: NsId,
        id: IndexId,
        generation: u64,
    ) -> Result<(), IndexBindError> {
        let entry = self
            .entries
            .iter()
            .find(|e| e.spec.id == id && e.spec.ns == ns)
            .ok_or(IndexBindError::UnknownIndex)?;
        if entry.spec.generation != generation {
            return Err(IndexBindError::StaleGeneration {
                bound: generation,
                current: entry.spec.generation,
            });
        }
        if entry.spec.state != IndexState::Ready {
            return Err(IndexBindError::NotReady(entry.spec.state));
        }
        Ok(())
    }

    pub fn get(&self, ns: NsId, name: &[u8]) -> Option<&IndexSpec> {
        self.entries.iter().find(|e| e.spec.ns == ns && e.spec.name == name).map(|e| &e.spec)
    }

    pub fn get_by_id(&self, id: IndexId) -> Option<&IndexSpec> {
        self.entries.iter().find(|e| e.spec.id == id).map(|e| &e.spec)
    }

    /// This cell's machine state for `id`.
    pub fn cell_state(&self, id: IndexId) -> Option<IndexState> {
        self.entries.iter().find(|e| e.spec.id == id).map(|e| e.cell_state)
    }

    /// This cell's replica of `id`'s catalog scope (ADR-0216 D1): the state
    /// only the flip moves to `Ready` (D7), never the cell machine's. The one
    /// constructor of [`ReplicaState`], so a loss's settle cannot be handed
    /// the cell machine where it reads the replica.
    pub fn replica(&self, id: IndexId) -> Option<ReplicaState> {
        let entry = self.entries.iter().find(|e| e.spec.id == id)?;
        // The plant: the settle reads the cell machine, so a copy converged
        // here before the flip moves a generation where it restarts one walk.
        if cfg!(inf_canary_ddl_loss_reads_cell_scope) {
            return Some(ReplicaState(entry.cell_state));
        }
        Some(ReplicaState(entry.spec.state))
    }

    /// The cell's restart of a loss (ADR-0216 D5): the cell machine reads
    /// `Backfilling` again at the same generation, so it moves `Ready` only
    /// when the walk the restart queues ends. Not an edge of
    /// `can_transition`: no generation moves. A machine not `Ready` stays.
    ///
    /// # Errors
    /// `Unknown`.
    pub fn restart_cell(&mut self, id: IndexId) -> Result<(), IndexError> {
        let entry = self.entry_mut(id).ok_or(IndexError::Unknown)?;
        if entry.cell_state == IndexState::Ready {
            entry.cell_state = IndexState::Backfilling;
        }
        Ok(())
    }

    /// Whether this copy has read `Ready` since the boot, or the boot seeded
    /// it so (ADR-0227 D21 rule 2): a set bit neither marks nor is parked.
    pub fn served(&self, id: IndexId) -> Option<bool> {
        self.entries.iter().find(|e| e.spec.id == id).map(|e| e.served)
    }

    /// The ADR-0216 D8 sidecar-eligibility hint (S06 reads it at boot).
    pub fn was_ready(&self, id: IndexId) -> Option<bool> {
        self.entries.iter().find(|e| e.spec.id == id).map(|e| e.was_ready)
    }

    /// Records this boot's rebuild-vs-load decision for `id` (M4.5-S06,
    /// ADR-0250 D6). Unknown ids are ignored — a stale sidecar's
    /// declaration no longer exists to carry a record.
    pub fn note_sidecar_boot(&mut self, id: IndexId, decision: SidecarBootDecision) {
        if let Some(entry) = self.entry_mut(id) {
            entry.sidecar_boot = Some(decision);
        }
    }

    /// This boot's rebuild-vs-load decision for `id` (`None` until
    /// recovery decides — and forever on a fresh cell).
    pub fn sidecar_boot(&self, id: IndexId) -> Option<SidecarBootDecision> {
        self.entries.iter().find(|e| e.spec.id == id).and_then(|e| e.sidecar_boot)
    }

    /// Monotone catalog epoch (ADR-0238 D5.3) — changes iff an index fact
    /// a statement compiles from changes. The statement cache reads it
    /// folded with namespace DDL, as `Keyspace::catalog_epoch`.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn iter(&self) -> impl Iterator<Item = &IndexSpec> {
        self.entries.iter().map(|e| &e.spec)
    }

    /// Every declaration with its bit, `served` (ADR-0227 D17): one pass,
    /// where a [`served`](Self::served) a declaration would search again.
    #[cfg(feature = "doc")]
    pub(crate) fn iter_with_served(&self) -> impl Iterator<Item = (&IndexSpec, bool)> {
        self.entries.iter().map(|e| (&e.spec, e.served))
    }

    /// Every declaration with this cell's machine state, in the registry's
    /// order: a position in it is the one [`spec_at`](Self::spec_at) reads.
    pub(crate) fn iter_with_cell_state(&self) -> impl Iterator<Item = (&IndexSpec, IndexState)> {
        self.entries.iter().map(|e| (&e.spec, e.cell_state))
    }

    /// The declaration at `position` in the registry's order.
    pub(crate) fn spec_at(&self, position: usize) -> Option<&IndexSpec> {
        self.entries.get(position).map(|e| &e.spec)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Canary: every record as the registry holds it, for an export that
    /// claims index state.
    #[cfg(inf_canary_idx_snapshot_wins)]
    pub fn specs(&self) -> Vec<IndexSpec> {
        self.entries.iter().map(|e| e.spec.clone()).collect()
    }

    /// Whether `ns` has any live index — the recomputed source behind
    /// the store-side one-branch cached flag (ADR-0072 D2). DDL-rate
    /// callers only; the mutation path reads the store's cache.
    pub fn has_indexes(&self, ns: NsId) -> bool {
        self.ns_flagged.contains(&ns)
    }

    fn entry_mut(&mut self, id: IndexId) -> Option<&mut RegEntry> {
        self.entries.iter_mut().find(|e| e.spec.id == id)
    }

    fn recompute_flags(&mut self) {
        self.ns_flagged.clear();
        for entry in &self.entries {
            if !self.ns_flagged.contains(&entry.spec.ns) {
                self.ns_flagged.push(entry.spec.ns);
            }
        }
    }
}

/// The one program gauntlet (ADR-0216 D11.4), shared by catalog decode
/// and the DDL path: byte-valid M3 bytecode v1, inside the §3.1
/// indexable-path fence. Doc-build only — a slim build refuses
/// index-bearing catalogs before ever reaching this.
///
/// # Errors
/// A static reason naming the violated rule.
#[cfg(feature = "doc")]
pub fn validate_index_program(bytes: &[u8]) -> Result<(), &'static str> {
    if bytes.is_empty() || bytes.len() > INDEX_PROGRAM_MAX {
        return Err("path program length out of range");
    }
    let program = inf_doc::PathProgram::from_bytes(bytes)
        .map_err(|_| "invalid path-program bytes (M3 bytecode v1)")?;
    if !program.within_index_fence() {
        return Err("path outside the indexable fence (child steps, [*], array index only)");
    }
    Ok(())
}

/// Compile-time guard: the encoding version this registry records is the
/// one the S02 module exports (a drifted constant would bind wrong
/// versions into catalogs and sidecars).
const _: () = assert!(INDEX_KEY_ENCODING_VERSION == 1);

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "doc")]
    impl IndexTree {
        pub(crate) fn instance(&self) -> crate::instance::InstanceId {
            match &self.0 {
                TreeScheme::Fixed8(map) => map.instance(),
                TreeScheme::Var(map) => map.instance(),
            }
        }

        pub(crate) fn draw_short(&mut self) {
            match &mut self.0 {
                TreeScheme::Fixed8(map) => map.draw_short(),
                TreeScheme::Var(map) => map.draw_short(),
            }
        }
    }

    fn spec(id: u32, ns: u32, name: &[u8], state: IndexState) -> IndexSpec {
        IndexSpec {
            id: IndexId(id),
            generation: u64::from(id),
            ns: NsId(ns),
            name: name.to_vec(),
            program: program_bytes("$.price"),
            key_type: IndexKeyType::F64,
            state,
        }
    }

    #[cfg(feature = "doc")]
    fn program_bytes(text: &str) -> Vec<u8> {
        inf_doc::path::compile(text.as_bytes()).expect("valid path").as_bytes().to_vec()
    }

    #[cfg(not(feature = "doc"))]
    fn program_bytes(_text: &str) -> Vec<u8> {
        vec![1, 0, 1] // version, flags, Root — opaque without `doc`.
    }

    /// The catalog epoch (ADR-0238 D5.3) moves on exactly the mutations
    /// that can change what a statement compiles to — and not on
    /// cell-machine progress, which planning never reads (ADR-0216 D13).
    #[test]
    fn epoch_moves_on_catalog_mutations_only() {
        let mut reg = IndexRegistry::empty();
        assert_eq!(reg.epoch(), 0);
        reg.create(spec(1, 16, b"by-price", IndexState::Declared), false).expect("create");
        assert_eq!(reg.epoch(), 1);
        reg.set_catalog_state(IndexId(1), IndexState::Backfilling).expect("flip");
        assert_eq!(reg.epoch(), 2);
        reg.set_cell_state(IndexId(1), IndexState::Backfilling).expect("cell flip");
        assert_eq!(reg.epoch(), 2, "cell-machine state never influences planning");
        reg.set_catalog_state(IndexId(1), IndexState::Ready).expect("ready");
        assert_eq!(reg.epoch(), 3);
        reg.rebuild(IndexId(1), 2).expect("rebuild");
        assert_eq!(reg.epoch(), 4);
        assert!(reg.set_catalog_state(IndexId(1), IndexState::Declared).is_err());
        assert_eq!(reg.epoch(), 4, "refused transitions do not move the epoch");
        reg.remove(IndexId(1)).expect("remove");
        assert_eq!(reg.epoch(), 5);
        reg.create(spec(2, 16, b"by-score", IndexState::Declared), false).expect("create");
        assert_eq!(reg.remove_ns(NsId(16)), 1);
        assert_eq!(reg.epoch(), 7);
    }

    /// Every legal edge transitions; every illegal edge is the explicit typed
    /// rejection — at both state scopes. No edge leaves `Ready` inside a
    /// generation (ADR-0216 D2).
    #[test]
    fn lifecycle_edges_are_exactly_the_d3_set() {
        use IndexState::{Backfilling, Declared, Dropping, Ready};
        let all = [Declared, Backfilling, Ready, Dropping];
        let legal = [
            (Declared, Backfilling),
            (Backfilling, Ready),
            (Declared, Dropping),
            (Backfilling, Dropping),
            (Ready, Dropping),
        ];
        for from in all {
            for to in all {
                let mut reg = IndexRegistry::empty();
                reg.create(spec(1, 16, b"by-price", from), false).expect("create");
                let expect_ok = legal.contains(&(from, to));
                let catalog = reg.set_catalog_state(IndexId(1), to);
                let cell = reg.set_cell_state(IndexId(1), to);
                if expect_ok {
                    catalog.expect("legal edge");
                    cell.expect("legal edge");
                } else {
                    assert_eq!(catalog, Err(IndexError::InvalidTransition { from, to }));
                    assert_eq!(cell, Err(IndexError::InvalidTransition { from, to }));
                }
            }
        }
    }

    #[test]
    fn create_validations_refuse_typed() {
        let mut reg = IndexRegistry::empty();
        reg.create(spec(1, 16, b"by-price", IndexState::Declared), false).expect("create");
        // Duplicate (ns, name); the same name on another ns is fine.
        assert_eq!(
            reg.create(spec(2, 16, b"by-price", IndexState::Declared), false),
            Err(IndexError::Exists)
        );
        reg.create(spec(2, 17, b"by-price", IndexState::Declared), false).expect("other ns");
        // Bad name; bad program length.
        assert_eq!(
            reg.create(spec(3, 16, b"has space", IndexState::Declared), false),
            Err(IndexError::InvalidName)
        );
        let empty = IndexSpec { program: Vec::new(), ..spec(3, 16, b"p", IndexState::Declared) };
        assert_eq!(
            reg.create(empty, false),
            Err(IndexError::InvalidProgram("path program length out of range"))
        );
        assert_eq!(reg.len(), 2);
    }

    #[test]
    fn the_node_cap_is_a_typed_refusal() {
        let mut reg = IndexRegistry::empty();
        for i in 0..INDEXES_PER_NODE_MAX as u32 {
            let name = format!("idx-{i}");
            reg.create(spec(i + 1, 16, name.as_bytes(), IndexState::Declared), false)
                .expect("under the cap");
        }
        assert_eq!(
            reg.create(spec(1000, 16, b"one-more", IndexState::Declared), false),
            Err(IndexError::TooManyIndexes)
        );
    }

    /// The ADR-0216 D13 binding gate: unknown, stale-generation, and non-`ready`
    /// bindings each fail with their own typed error — the
    /// drop-during-query and rebuild-during-query verdicts at the seam.
    #[test]
    fn binding_gate_answers_typed() {
        let mut reg = IndexRegistry::empty();
        reg.create(spec(1, 16, b"by-price", IndexState::Declared), false).expect("create");
        assert_eq!(
            reg.validate_binding(NsId(16), IndexId(1), 1),
            Err(IndexBindError::NotReady(IndexState::Declared))
        );
        reg.set_catalog_state(IndexId(1), IndexState::Backfilling).expect("edge");
        reg.set_catalog_state(IndexId(1), IndexState::Ready).expect("edge");
        reg.validate_binding(NsId(16), IndexId(1), 1).expect("ready + exact generation binds");
        assert_eq!(
            reg.validate_binding(NsId(16), IndexId(1), 7),
            Err(IndexBindError::StaleGeneration { bound: 7, current: 1 })
        );
        // Wrong namespace and dropped index are both UnknownIndex.
        assert_eq!(
            reg.validate_binding(NsId(17), IndexId(1), 1),
            Err(IndexBindError::UnknownIndex)
        );
        reg.set_catalog_state(IndexId(1), IndexState::Dropping).expect("edge");
        assert_eq!(
            reg.validate_binding(NsId(16), IndexId(1), 1),
            Err(IndexBindError::NotReady(IndexState::Dropping))
        );
        reg.remove(IndexId(1)).expect("remove");
        assert_eq!(
            reg.validate_binding(NsId(16), IndexId(1), 1),
            Err(IndexBindError::UnknownIndex)
        );
    }

    /// Rebuild bumps the generation and regresses the states: a cursor
    /// bound to the old generation fails typed. (Tree contents live in
    /// the owning store's attach block since ADR-0139 D1 — the reset leg
    /// is covered by the keyspace rebuild test.)
    #[test]
    fn rebuild_bumps_generation_and_state() {
        let mut reg = IndexRegistry::empty();
        reg.create(spec(1, 16, b"by-price", IndexState::Ready), false).expect("create");
        reg.rebuild(IndexId(1), 9).expect("rebuild from ready");
        let spec_after = reg.get_by_id(IndexId(1)).expect("entry");
        assert_eq!(spec_after.generation, 9);
        assert_eq!(spec_after.state, IndexState::Backfilling);
        assert_eq!(reg.cell_state(IndexId(1)), Some(IndexState::Backfilling));
        assert_eq!(
            reg.validate_binding(NsId(16), IndexId(1), 1),
            Err(IndexBindError::StaleGeneration { bound: 1, current: 9 })
        );
        // From every state (ADR-0216 D2), at a generation above the current.
        assert_eq!(reg.rebuild(IndexId(1), 9), Err(IndexError::StaleGeneration));
        assert_eq!(reg.rebuild(IndexId(1), 8), Err(IndexError::StaleGeneration));
        reg.rebuild(IndexId(1), 10).expect("rebuild from backfilling");
        assert_eq!(reg.get_by_id(IndexId(1)).map(|s| s.generation), Some(10));
    }

    #[test]
    fn ns_flags_track_ddl_transitions() {
        let mut reg = IndexRegistry::empty();
        assert!(!reg.has_indexes(NsId(16)));
        reg.create(spec(1, 16, b"a", IndexState::Declared), false).expect("create");
        reg.create(spec(2, 16, b"b", IndexState::Declared), false).expect("create");
        reg.create(spec(3, 0, b"c", IndexState::Declared), false).expect("default db");
        assert!(reg.has_indexes(NsId(16)));
        assert!(reg.has_indexes(NsId(0)));
        assert!(!reg.has_indexes(NsId(17)));
        reg.remove(IndexId(1)).expect("remove");
        assert!(reg.has_indexes(NsId(16)), "one entry remains");
        assert_eq!(reg.remove_ns(NsId(16)), 1);
        assert!(!reg.has_indexes(NsId(16)));
        assert!(reg.has_indexes(NsId(0)), "other namespaces untouched");
    }

    // The L5 memory-fold reconciliation moved with tree custody
    // (ADR-0139 D1): per-store attach folds are covered beside the
    // maintenance hook and the keyspace accounting tests.

    /// The fence gauntlet splits accepted and rejected programs (the
    /// catalog-decode trust boundary shares this exact function).
    #[cfg(feature = "doc")]
    #[test]
    fn program_gauntlet_enforces_the_fence() {
        for text in ["$.a", "$.items[2].price", "$.tags[*]"] {
            validate_index_program(&program_bytes(text)).expect("inside the fence");
        }
        for text in ["$..a", "$[1:3]", "$['a','b']"] {
            assert!(validate_index_program(&program_bytes(text)).is_err(), "{text} refused");
        }
        assert!(validate_index_program(&[]).is_err(), "empty refused");
        assert!(validate_index_program(&[0xFF; 8]).is_err(), "garbage refused");
    }
}
