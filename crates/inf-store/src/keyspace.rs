//! `Keyspace` — one cell's slice of every namespace (M1-E3/E4): the 16
//! default Redis databases (`SELECT 0..15`) as lazily-materialized
//! [`CellStore`]s, the named-namespace registry, and the memory-pressure
//! driver that turns `maxmemory`/`maxmemory-policy` into bounded eviction.
//!
//! ## Pressure model (M1-S07; per-namespace legs M4-S27, ADR-0068)
//!
//! `maxmemory` is the node-wide budget (Redis semantics); the server layer
//! hands each cell `maxmemory / cells` — cells are symmetric by contiguous
//! slot ranges, so per-cell division preserves the global bound without any
//! shared state (L1). The default databases share the budget exactly like
//! Redis databases share the instance budget. Named **memory** namespaces
//! are enforced per ADR-0068: a store without its own `MAXMEMORY` inherits
//! the node policy and joins the global eviction hand; a store with its own
//! budget carries a cached per-store `over_limit` flag and reclaims through
//! its own step-limited pass — never through the global hand, and its
//! bytes never drive the global hand either (ADR-0068 A1: the node
//! `maxmemory` bounds the **pool** — numbered dbs plus every named store
//! without a budget of its own — while a budgeted namespace is its own
//! authority), so a namespace at or under its budget cannot disturb the
//! numbered dbs (structural isolation, not tuning). `used_bytes` still
//! counts everything (L5 attribution, D5). Durable named namespaces stay hard-`NoEviction`
//! (ADR-0015 D5 — eviction without `Delete` records resurrects keys on
//! replay); tiered namespaces refuse the knobs outright (ADR-0062 owns
//! their budget — one authority per namespace, never two).
//!
//! The write path pays **one branch on a cached flag** (`over_limit`): the
//! flag is recomputed after mutations and after eviction slices, never
//! probed by summation on the per-command fast path when no limit is set.
//! Pressure work is bounded everywhere: inline (write-blocking) eviction
//! frees at most [`INLINE_MAX_EVICTIONS`] victims before issuing the honest
//! OOM verdict; the MAINTAIN slice drives usage down to the low watermark
//! (`limit − limit/16`, hysteresis) under its own budget so a storm of
//! writes cannot monopolize the loop (the bounded-everything rule).

use std::rc::Rc;

use inf_foundation::bounded::CapCensus;
use inf_foundation::time::Nanos;
use inf_foundation::{KeyHasher, hash64};
use inf_log::{FsyncClass, NsId, RecordView as LogRecordView};

use inf_foundation::LogicalAddr;

use crate::address_space::{AddressSpaceConfig, TieringCounters};
use crate::catalog::{DurableCatalog, NsCatalog, NsExport};
use crate::death::DeathRun;
use crate::demote::{DemoteStats, DemotionConfig, EvictionPressure};
#[cfg(feature = "doc")]
use crate::doc::ReplyLimit;
use crate::evict::{EvictStats, EvictionPolicy};
use crate::index_backfill::{BackfillInfo, BackfillJob, BackfillTickStats};
use crate::index_registry::{IndexError, IndexId, IndexRegistry, IndexSpec, IndexState};
use crate::instance::InstanceIssuer;
use crate::limits::PathEntriesMax;
use crate::ns::ddl::{DropApplied, DropPersisted};
use crate::ns::{FIRST_NAMED_NS_ID, NsError, NsMode, NsRegistry, NsSpec};
use crate::record::{ExtentRef, InternalDeadline};
use crate::replay_note::ReplayFindings;
use crate::store::{
    CellHolds, CellStore, CellStores, CheckpointImage, ExpiryStats, FabricIn, Lent, MemoryReport,
    NamedStore, OpError, OwnStep, Pulled, StoreConfig, StoreMut, StoreStats, StreamLimits,
    StreamOwner, SweepStop,
};
use crate::tiered::TieredTable;
use crate::tiered::need::NeedCounters;
use crate::tiered::promote::PromotionCounters;
use crate::tiered::replay::{BootIo, DemoteProgress, Placement, ReplayRefusal, ReplaySpill};
use crate::tiered::shadow::ShadowCounters;
use crate::wall::WallAnchor;
use crate::wheel::ExpiryBudget;
use crate::write_accounting::{WriteAccountingTotals, WriteAmpSummary};

mod index;
pub use index::{IdxCreateReserved, IdxDropReserved, IdxRebuildReserved};
mod tiering;
mod trim;

pub use trim::{IdxBacking, TrimAllowance};
use trim::{TrimScope, TrimStep};

// ---- shared data definitions (behaviour lives in the child modules) ----------

/// Redis default database count (`SELECT 0..15`; CONFIG `databases`).
pub const DEFAULT_DBS: usize = 16;

/// Victims one blocked write may evict inline before the OOM verdict
/// (eviction-vs-write races resolve by escalation, bounded — M1-S07).
/// Steady-state pressure needs ~1 victim per write; the headroom covers
/// bursts. A budget shrink larger than this answers OOM transiently until
/// the MAINTAIN slice drains to the watermark — the bounded-everything
/// trade (Redis evicts unboundedly inline; recorded deviation).
const INLINE_MAX_EVICTIONS: u32 = 512;
// A spare freed inline counts against the pass's bound too, so a row above it
// could never bind.
const _: () = assert!(
    crate::limits::IDX_TRIM_ALLOCATIONS_PER_WRITE_MAX <= INLINE_MAX_EVICTIONS,
    "the write's trim row binds within the inline pass"
);
/// Zero-yield eviction steps tolerated per rotation member before the
/// global sweep concludes nothing is evictable (each step examines ≤ 256
/// slots). The effective limit scales with the rotation set — ADR-0068 D2:
/// `2 × (DEFAULT_DBS + eligible named stores)`.
const DRY_STEPS_PER_MEMBER: u32 = 2;
/// Zero-yield steps tolerated by one namespace's own budget pass before it
/// concludes nothing qualifies this slice (8 × 256 = 2 Ki slots examined).
/// The store's hand persists across passes, so successive MAINTAIN slices
/// cover the whole table even when each pass gives up early.
const NS_DRY_STEP_LIMIT: u32 = 8;
/// Replay displacement-register bound (ADR-0059 D9): one displacing
/// mutation stages at most `RELOC_ORIGIN_CAP + 1` markers, so a longer
/// run inside one pairing is corrupt input, not load. Public for the plane
/// (ADR-0093 A11): the delete run checks its run against it and the twin
/// scratch is sized from it; the write admission (`staged_worst`) restates it
/// as the literal `4 * marker`.
pub const DISPLACE_REGISTER_CAP: usize = 4;

/// Per-cell pressure configuration (pushed from the typed CONFIG store
/// within one MAINTAIN round — the M1-S03 `hot-per-cell` class).
#[derive(Copy, Clone, Debug, Default)]
pub struct PressureConfig {
    /// This cell's budget share in bytes; 0 = unlimited.
    pub limit_bytes: u64,
    pub policy: EvictionPolicy,
    /// Candidates examined per victim selection (`maxmemory-samples`).
    pub samples: u32,
}

/// Per-cell default for the aggregate reserved-Region-VA admission bound
/// (M4-S19, ADR-0062 D4 — the ADR-0051 accepted debt, retired): an
/// explicit bounded default, never an inferred host maximum. The node
/// key `tiered-reserved-va-limit` divides by cell count exactly like
/// `maxmemory` (cells are symmetric), and the CONFIG sweep pushes the
/// share via [`Keyspace::set_tiered_va_limit`].
pub const TIERED_VA_LIMIT_DEFAULT: u64 = 256 << 30;

/// Why a tiered-table materialization was refused (M4-S19, ADR-0062 D4).
/// Refusal mutates nothing: no `Region` is constructed, no entry is left
/// behind — the S01 refusal contract at DDL scale.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TieredCreateError {
    /// A table for this namespace already exists on the cell.
    Exists,
    /// The ring reservation or budget window is unrepresentable
    /// (`TieredTable::new` refused — nonsense configuration).
    Unrepresentable,
    /// The aggregate reserved-VA admission bound would be exceeded —
    /// checked **before** any mmap.
    VaLimitExceeded { requested_bytes: u64, admitted_bytes: u64, limit_bytes: u64 },
}

impl From<TieredCreateError> for NsError {
    fn from(refused: TieredCreateError) -> NsError {
        match refused {
            TieredCreateError::Exists => NsError::Exists,
            TieredCreateError::Unrepresentable => NsError::InvalidTierConfig(
                "MEM-BUDGET + MAINTAIN-SLICE has no representable ring reservation",
            ),
            TieredCreateError::VaLimitExceeded { requested_bytes, admitted_bytes, limit_bytes } => {
                NsError::TierVaLimitExceeded { requested_bytes, admitted_bytes, limit_bytes }
            }
        }
    }
}

/// Budget for one eviction MAINTAIN slice.
#[derive(Copy, Clone, Debug)]
pub struct EvictBudget {
    pub max_evictions: u32,
}

impl Default for EvictBudget {
    fn default() -> EvictBudget {
        EvictBudget { max_evictions: 64 }
    }
}

impl NamedStore {
    /// What the namespace's own budget is compared with: the store and its
    /// index trees (ADR-0216 D12).
    fn pressure_bytes(&self) -> u64 {
        self.store().used_bytes() + self.store().idx_memory().idx_tree_bytes
    }
}

/// The trim step an eviction pass takes: the smallest sure to free something,
/// so it reads its target again after each, within what the pass has left of
/// its evictions.
fn trim_budget(max_evictions: u32, spent: &EvictStats) -> u32 {
    max_evictions.saturating_sub(spent.spent()).min(crate::limits::IDX_TRIM_STEP_ALLOCATIONS)
}

/// One cell's keyspace: default dbs + named-namespace registry + pressure.
/// The cell's durable log at a MAINTAIN tick, as the plane passes it in.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct IdxLog {
    /// The last durable seq staged on the cell.
    pub staged: u64,
    /// Every seq at or below it is durable.
    pub durable: u64,
}

pub struct Keyspace {
    /// The numbered databases and the named stores (ADR-0224 D1).
    stores: CellStores,
    /// The cell's hold table, lent with every store (ADR-0229 D9).
    holds: CellHolds,
    cfg: StoreConfig,
    named: NsRegistry,
    /// Durable-tiered record tables (M4-S02 landing site; the S04 steel
    /// thread materializes the first entry). Empty on memory/durable-arena
    /// nodes — which is exactly what the S03 degenerate-case zero-counter
    /// assertion observes through [`tiering_counters`](Self::tiering_counters).
    tiered_stores: Vec<(NsId, Box<TieredTable>)>,
    pressure: PressureConfig,
    /// Divisor for per-namespace `MAXMEMORY` shares (the node's cell
    /// count, pushed with the CONFIG sweep — same symmetric-cells
    /// argument as `maxmemory / cells`; 1 on planeless/embedded tiers).
    budget_shares: u64,
    /// Cached `used > limit` (the M1-S07 one-branch write-path flag).
    over_limit: bool,
    /// Eviction rotation cursor across the global hand's rotation set:
    /// `0..DEFAULT_DBS` are the numbered dbs, `DEFAULT_DBS..` index into
    /// the named stores (ADR-0068 D2 inheritance leg).
    hand_db: usize,
    /// Expiry rotation cursor over the same position space as `hand_db`:
    /// the first store the previous slice left unserved (F-L05-03).
    expire_hand: usize,
    /// The clock of the last expiry tick.
    #[cfg(inf_canary_sidecar_clock_running)]
    pub(crate) expiry_ran_at: Nanos,
    /// The charges a run of deaths spends: `DEATH_RUN_CHARGES_MAX`, or a
    /// test's lowered value (ADR-0223 D15).
    death_run_charges: u64,
    /// Runs of deaths their budget stopped with work left, a command's and a
    /// tick's (`idx_death_runs_cut`, the cell's).
    death_runs_cut: u64,
    /// This cell's share of the node's reserved-VA admission bound
    /// (M4-S19, ADR-0062 D4). Admission-only: lowering it under standing
    /// reservations refuses new creations, never evicts.
    tiered_va_limit_bytes: u64,
    /// Read-driven promotion admission (M4.5-S30, ADR-0085 D6): the
    /// `tiered-promote-on-read` CONFIG key's cell-local value, applied
    /// to every standing and future tiered table.
    tier_promote: bool,
    /// Shadow-slot admission (M4.5-S37, ADR-0093 D8): the
    /// `tiered-shadow-overwrite` CONFIG key's cell-local value — the
    /// A/B arm, default off.
    tier_shadow: bool,
    /// `tiered-shadow-reconcile` (ADR-0093 A8): `false` pauses every
    /// table's reconciler; tickets stay open, bounded by their caps.
    tier_shadow_reconcile: bool,
    /// Replay displacement register (ADR-0057 D4, widened to a bounded
    /// list by ADR-0059 D9): `ColdDisplace` markers park here until the
    /// paired mutation record — the very next record, same namespace —
    /// drains them. Non-empty at end-of-log is a decode error the
    /// recovery driver checks via [`displace_register_len`](Self::displace_register_len).
    pending_displace: Vec<(NsId, u64)>,
    /// The parked markers as addresses, handed to the replay entry with
    /// their paired mutation (capacity retained: no allocation per record).
    displace_scratch: Vec<LogicalAddr>,
    /// The log life replay reads ([`replay_frame`](Self::replay_frame)).
    #[cfg(feature = "doc")]
    replay_life: crate::replay_note::ReplayLife,
    /// What this boot's replay met ([`replay_findings`](Self::replay_findings)).
    replay_findings: ReplayFindings,
    /// Per-cell index registry (M4.5-S03, ADR-0216 D10, ADR-0072 D2):
    /// declarations replicated by the DDL fan, with this cell's machine
    /// states beside them; the trees live in the stores' attach blocks
    /// (ADR-0139 D1). Consulted at DDL/MAINTAIN rate only — the mutation
    /// path reads a cached flag (S04).
    indexes: IndexRegistry,
    /// The namespace half of [`catalog_epoch`](Self::catalog_epoch)
    /// (ADR-0238 D5.3): moved by 1 at every namespace create and drop, and
    /// by the whole epoch it replaces plus 1 at a seed. It lives here,
    /// outside the `NsRegistry` a seed replaces, and wraps: a `u64` moved
    /// once a DDL event repeats only after 2^64 of them.
    ns_epoch: u64,
    /// The cell's log as the plane read it for this MAINTAIN tick: the last
    /// staged durable seq and the watermark (ADR-0227 D21 rule 5). 0 and 0
    /// on a cell that has staged nothing, so its words wait for nothing.
    #[cfg(feature = "doc")]
    pub(crate) idx_log: IdxLog,
    /// Per-cell backfill jobs (M4.5-S05, ADR-0216 D16): volatile by design —
    /// nothing here is durable or recovery-load-bearing; boot re-derives
    /// jobs from the seeded registry (D15: crash ⇒ restart the walk).
    pub(crate) backfill: Vec<BackfillJob>,
    /// Cumulative walk totals for INFO (per boot, like the S04 `idx_*`
    /// counter lines).
    backfill_docs_total: u64,
    backfill_inserted_total: u64,
    backfill_ticks_cut: u64,
    /// This boot's sidecar load fold (M4.5-S06, ADR-0250 D6) — written
    /// once by the loader's commit, rendered by `INFO stats`.
    sidecar_info: crate::index_sidecar::SidecarBootInfo,
    /// Drop tombstones as the boot catalog carried them (ADR-0100 D6):
    /// recovery's read-only witness that a `MANIFEST` tier section or
    /// `ns-N/` directory naming an unknown id is the residue of an acked
    /// `DROP`. The live set is the catalog writer's; this is a snapshot.
    dropped_ns: Vec<NsId>,
    /// Tiered entries whose `BLOB-THRESHOLD` the last `seed_catalog`
    /// clamped to their ring's inline bound (ADR-0102 D4 — a catalog
    /// written before the rule); reported on the boot line, never
    /// silent.
    seed_normalized_thresholds: u32,
    /// Whether this is the node's keyspace, whose namespace entries change
    /// only with the catalog writer's receipt (ADR-0189 D4).
    cataloging: Cataloging,
    /// The cell's one issuer (ADR-0213 D1): it is lent to whatever builds or
    /// empties a table or a tree, and nothing resets it.
    issuer: InstanceIssuer,
    /// What the stores' attached trees add up to.
    #[cfg(feature = "doc")]
    trees: crate::index_trim::CellTrees,
    /// The last tree a trim freed something of, by identity.
    #[cfg(feature = "doc")]
    trim_at: Option<(NsId, IndexId)>,
    /// Allocations trims freed this boot.
    #[cfg(feature = "doc")]
    trim_allocations: u64,
    /// The trees `DROP` retired, until their chunks are freed (ADR-0216 D9).
    #[cfg(feature = "doc")]
    idx_reclaim: crate::index_trim::ReclaimQueue,
    /// The debug walk: the last tree read, the entries earned since, and the
    /// walks so far.
    #[cfg(all(feature = "doc", debug_assertions))]
    walk_at: Option<(NsId, IndexId)>,
    #[cfg(all(feature = "doc", debug_assertions))]
    walk_earned: u64,
    /// The next tree's entries when its turn came.
    #[cfg(all(feature = "doc", debug_assertions))]
    walk_price: Option<u64>,
    #[cfg(all(feature = "doc", debug_assertions))]
    walks: u64,
}

/// What a keyspace is built from (ADR-0189 D4), handed to the host of its
/// cap census: a plane that serves the keyspace builds the census first,
/// then the keyspace on it through [`build`](KeyspaceSeed::build), its one
/// builder, so every capped store of the cell registers on that census.
#[derive(Clone, Debug)]
pub enum KeyspaceSeed {
    /// The node's keyspace: the boot's catalog, `META`'s or the empty one of
    /// a fresh data directory. It is cataloged.
    Cataloged { cfg: StoreConfig, catalog: DurableCatalog },
    /// A host with no data directory, so no catalog writer: its namespace
    /// specs, each created uncataloged, in order.
    Uncataloged { cfg: StoreConfig, specs: Vec<NsSpec> },
}

impl KeyspaceSeed {
    /// Builds the keyspace, every capped store of it on `census`, its hold
    /// table's owner records sized by `streams`: the server's stream limits
    /// for a cell it serves, `None` for a keyspace no server hosts, where
    /// no remote stream exists (ADR-0229 D9).
    ///
    /// # Errors
    /// The first refusal: the catalog's, as [`Keyspace::cataloged`]'s, or a
    /// spec's, as [`Keyspace::ns_create`]'s. Nothing built is returned.
    pub fn build(
        self,
        census: &Rc<CapCensus>,
        streams: Option<StreamLimits>,
    ) -> Result<Keyspace, NsError> {
        match self {
            KeyspaceSeed::Cataloged { cfg, catalog } => {
                Keyspace::cataloged(cfg, &catalog.into_catalog(), streams, census)
            }
            KeyspaceSeed::Uncataloged { cfg, specs } => {
                let mut ks = Keyspace::assemble(cfg, streams, census);
                for spec in specs {
                    ks.ns_create(spec, census)?;
                }
                Ok(ks)
            }
        }
    }
}

/// Whether a keyspace answers to a catalog writer (ADR-0189 D4).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Cataloging {
    /// The node's keyspace, built from its boot catalog: a namespace entry
    /// changes only with the catalog writer's receipt, and every mutator
    /// that takes none answers [`NsError::Cataloged`].
    Cataloged,
    /// A model's, a planeless tier's or a test's keyspace: no catalog
    /// writer answers it, so its mutators take no receipt, and every one
    /// that takes one answers [`NsError::Uncataloged`].
    Uncataloged,
}

/// Whether `rec` may follow an armed displacement marker of `pending_ns`:
/// only further markers or the paired mutation, in the marker's namespace
/// (ADR-0057 D4).
fn follows_displace_marker(rec: &LogRecordView<'_>, pending_ns: NsId) -> bool {
    match *rec {
        LogRecordView::ColdDisplace { ns, .. }
        | LogRecordView::StringPostImage { ns, .. }
        | LogRecordView::Delete { ns, .. }
        | LogRecordView::StringExtentRef { ns, .. } => ns == pending_ns,
        LogRecordView::ExpireAt { .. }
        | LogRecordView::NsOp { .. }
        | LogRecordView::CkptBegin { .. }
        | LogRecordView::DocDelta { .. }
        | LogRecordView::DocFull { .. } => false,
    }
}

/// One tiered replay entry's inputs (ADR-0174 D3): the namespace's table,
/// its parked markers as addresses and the record key's hash — answered
/// only for a namespace that is tiered here, so no arm reaches a table it
/// did not find.
struct TieredEntry<'a> {
    table: &'a mut TieredTable,
    markers: &'a [LogicalAddr],
    hash: u64,
}

/// A cell's teardown drops each store after unlinking its retained
/// entries, so no arena is dropped with a retired version in it (ADR-0224
/// D2).
impl Drop for Keyspace {
    fn drop(&mut self) {
        self.stores.drop_all(&mut self.holds);
    }
}

impl Keyspace {
    /// `cfg.evict_seed` seeds the per-db eviction streams. No caller varies it
    /// per cell: it is 0 in every shipped and simulated construction. An
    /// uncataloged keyspace (ADR-0189 D4): a model's, a planeless tier's or a
    /// test's, whose namespace mutators take no receipt. Its hold table's
    /// capped containers register on `census`, the cell's (ADR-0163 D2).
    ///
    /// No server hosts it, so its hold table has no owner records and no
    /// remote stream exists (ADR-0229 D9).
    ///
    /// # Panics
    /// When the hold table's build is refused, at the cell's assembly: an
    /// allocation the process cannot make, or a `doc_max_reply_bytes` past
    /// the table's 4 GiB ceiling.
    pub fn new(cfg: StoreConfig, census: &Rc<CapCensus>) -> Keyspace {
        Keyspace::assemble(cfg, None, census)
    }

    /// [`new`](Self::new), with the server's stream limits where a server
    /// hosts the cell.
    ///
    /// # Panics
    /// As [`new`](Self::new), and for an S past the owner records' ceiling,
    /// which the server's limits hold by a const assertion.
    fn assemble(
        cfg: StoreConfig,
        streams: Option<StreamLimits>,
        census: &Rc<CapCensus>,
    ) -> Keyspace {
        let holds = CellHolds::new(&cfg, streams, census).expect("the cell's hold table is built");
        let mut ks = Keyspace {
            stores: CellStores::new(),
            holds,
            cfg,
            named: NsRegistry::default(),
            tiered_stores: Vec::new(),
            dropped_ns: Vec::new(),
            seed_normalized_thresholds: 0,
            pressure: PressureConfig::default(),
            budget_shares: 1,
            over_limit: false,
            hand_db: 0,
            expire_hand: 0,
            #[cfg(inf_canary_sidecar_clock_running)]
            expiry_ran_at: Nanos(0),
            death_run_charges: crate::limits::DEATH_RUN_CHARGES_MAX,
            death_runs_cut: 0,
            tiered_va_limit_bytes: TIERED_VA_LIMIT_DEFAULT,
            tier_promote: true,
            tier_shadow: false,
            tier_shadow_reconcile: true,
            pending_displace: Vec::new(),
            displace_scratch: Vec::with_capacity(DISPLACE_REGISTER_CAP),
            #[cfg(feature = "doc")]
            replay_life: crate::replay_note::ReplayLife::default(),
            replay_findings: ReplayFindings::default(),
            indexes: IndexRegistry::empty(),
            ns_epoch: 0,
            #[cfg(feature = "doc")]
            idx_log: IdxLog::default(),
            backfill: Vec::new(),
            backfill_docs_total: 0,
            backfill_inserted_total: 0,
            backfill_ticks_cut: 0,
            sidecar_info: Default::default(),
            cataloging: Cataloging::Uncataloged,
            issuer: InstanceIssuer::new(),
            #[cfg(feature = "doc")]
            trees: crate::index_trim::CellTrees::default(),
            #[cfg(feature = "doc")]
            trim_at: None,
            #[cfg(feature = "doc")]
            trim_allocations: 0,
            #[cfg(feature = "doc")]
            idx_reclaim: crate::index_trim::ReclaimQueue::default(),
            #[cfg(all(feature = "doc", debug_assertions))]
            walk_at: None,
            #[cfg(all(feature = "doc", debug_assertions))]
            walk_earned: 0,
            #[cfg(all(feature = "doc", debug_assertions))]
            walk_price: None,
            #[cfg(all(feature = "doc", debug_assertions))]
            walks: 0,
        };
        // db0 is eager: it serves every connection that never SELECTs.
        let _ = ks.db_mut(0);
        ks
    }

    /// The node's keyspace (ADR-0189 D4), seeded from its boot catalog:
    /// `META`'s decode, or the empty catalog of a fresh data directory. It
    /// is cataloged, so a namespace entry changes only with the catalog
    /// writer's receipt, and the uncataloged family,
    /// [`seed_catalog`](Self::seed_catalog) included, answers
    /// [`NsError::Cataloged`]. That `catalog` is durable rests on review:
    /// each boot site passes the decode of the `META` on disk. Every
    /// tiered table it seeds registers its capped holders on `census`,
    /// the cell's (ADR-0163 D2).
    ///
    /// # Errors
    /// As [`seed_catalog`](Self::seed_catalog): the first registry-rule
    /// violation or ring the OS refuses, a boot fail-stop.
    pub fn cataloged(
        cfg: StoreConfig,
        catalog: &NsCatalog,
        streams: Option<StreamLimits>,
        census: &Rc<CapCensus>,
    ) -> Result<Keyspace, NsError> {
        let mut ks = Keyspace::assemble(cfg, streams, census);
        ks.seed_from_catalog(catalog, census)?;
        ks.cataloging = Cataloging::Cataloged;
        Ok(ks)
    }

    /// The counters of the caps an open meets and of a writer's step at the
    /// retained cap, over the cell's life (ADR-0229 D9).
    #[must_use]
    #[inline]
    pub fn reply_counts(&self) -> &crate::ReplyCounts {
        self.holds.counts()
    }

    /// A pass's one reading of the cell's clock and how its FABRIC-IN
    /// ended: the hold table's stall clock (ADR-0229 D9).
    pub fn reply_pass(&mut self, now: inf_foundation::time::Nanos, fabric_in: FabricIn) {
        self.holds.pass(now, fabric_in);
    }

    /// Lend a store with its cell (ADR-0224 D1): the store, the cell's hold
    /// table and the cell's other stores, materializing the store on first
    /// touch. `None` for a database index past the last or a named
    /// namespace this cell does not hold.
    pub fn lend(&mut self, lent: Lent) -> Option<StoreMut<'_>> {
        match lent {
            Lent::Db(db) if db < DEFAULT_DBS => Some(self.db_mut(db)),
            Lent::Db(_) | Lent::Cell => None,
            Lent::Named(id) => self.ns_store_mut(id),
        }
    }

    /// The store behind database `db`, materializing it on first touch.
    ///
    /// # Panics
    /// Panics if `db >= 16` — SELECT validates the range upstream.
    pub fn db_mut(&mut self, db: usize) -> StoreMut<'_> {
        assert!(db < DEFAULT_DBS, "db index validated at the command layer");
        let fresh = self.stores.db(db).is_none();
        if fresh {
            let mut cfg = self.cfg;
            // Distinct per-db streams from one injected seed.
            cfg.evict_seed = self.cfg.evict_seed ^ (db as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            // A numbered database has no `CREATE`, so its store meters at the
            // ceiling whatever the base config carries (ADR-0244 D1).
            cfg.doc_max_path_entries = PathEntriesMax::CEILING;
            self.stores.materialize_db(db, CellStore::new(cfg, &mut self.issuer));
        }
        let mut store =
            self.stores.lend(&mut self.holds, Lent::Db(db)).expect("materialized above");
        if fresh {
            store.set_eviction_policy(self.pressure.policy);
            // Attach-block sync point (ADR-0139 D1): declarations that
            // predate materialization install their trees now.
            #[cfg(feature = "doc")]
            install_ns_attaches(
                &self.indexes,
                NsId(db as u32),
                &mut store,
                &mut self.issuer,
                &self.trees,
            );
        }
        store
    }

    /// Read-only view of `db` when it has been materialized.
    pub fn db(&self, db: usize) -> Option<&CellStore> {
        self.stores.db(db)
    }

    /// Materialized databases, in index order.
    pub fn dbs(&self) -> impl Iterator<Item = (usize, &CellStore)> {
        self.stores.dbs()
    }

    // ---- aggregation (M1-S09: per-ns numbers must reconcile with totals) ----

    /// Aggregated memory attribution: the exact field-wise sum of every
    /// materialized db's report (the reconciliation AC checks this).
    pub fn report(&self) -> MemoryReport {
        let mut total = MemoryReport {
            records_live_bytes: 0,
            records_slack_bytes: 0,
            records_resident_bytes: 0,
            index_bytes: 0,
            wheel_bytes: 0,
            wheel_live_bytes: 0,
            evict_bytes: 0,
            doc_tape_bytes: 0,
            doc_arena_bytes: 0,
            doc_resident_bytes: 0,
            doc_intern_bytes: 0,
            doc_slack_bytes: 0,
            doc_scratch_bytes: 0,
            doc_path_cache_bytes: 0,
            idx_tree_bytes: 0,
            idx_slack_bytes: 0,
            live_records: 0,
            docs_live: 0,
        };
        for store in self.all_stores() {
            let r = store.report();
            total.records_live_bytes += r.records_live_bytes;
            total.records_slack_bytes += r.records_slack_bytes;
            total.records_resident_bytes += r.records_resident_bytes;
            total.index_bytes += r.index_bytes;
            total.wheel_bytes += r.wheel_bytes;
            total.wheel_live_bytes += r.wheel_live_bytes;
            total.evict_bytes += r.evict_bytes;
            total.doc_tape_bytes += r.doc_tape_bytes;
            total.doc_arena_bytes += r.doc_arena_bytes;
            total.doc_resident_bytes += r.doc_resident_bytes;
            total.doc_intern_bytes += r.doc_intern_bytes;
            total.doc_slack_bytes += r.doc_slack_bytes;
            total.doc_scratch_bytes += r.doc_scratch_bytes;
            total.doc_path_cache_bytes += r.doc_path_cache_bytes;
            // Index trees live in the owning store's attach block since
            // ADR-0139 D1 — the fold rides the per-store reports.
            total.idx_tree_bytes += r.idx_tree_bytes;
            total.idx_slack_bytes += r.idx_slack_bytes;
            total.live_records += r.live_records;
            total.docs_live += r.docs_live;
        }
        let retired = self.idx_reclaim_memory();
        total.idx_tree_bytes += retired.idx_tree_bytes;
        total.idx_slack_bytes += retired.idx_slack_bytes;
        // A boot's reconciliation is the cell's, no store's.
        #[cfg(feature = "doc")]
        {
            total.doc_scratch_bytes += self.idx_boot_scratch_bytes();
        }
        total
    }

    /// Aggregated lifetime counters across dbs.
    pub fn stats(&self) -> StoreStats {
        let mut total = StoreStats::default();
        for store in self.all_stores() {
            let s = store.stats();
            total.keyspace_hits += s.keyspace_hits;
            total.keyspace_misses += s.keyspace_misses;
            total.expired_lazy += s.expired_lazy;
            total.expired_active += s.expired_active;
            total.ttl_live += s.ttl_live;
            total.wheel_stale += s.wheel_stale;
            total.wheel_fallback += s.wheel_fallback;
            total.expired_swept += s.expired_swept;
            total.wheel_refiled += s.wheel_refiled;
            total.sweep_passes_voided += s.sweep_passes_voided;
            total.expiry_alias_over += s.expiry_alias_over;
            total.wheel_tombstones += s.wheel_tombstones;
            total.evicted_keys += s.evicted_keys;
            total.index_grows += s.index_grows;
            total.json_scalar_patches_in_place += s.json_scalar_patches_in_place;
        }
        total
    }

    /// `CONFIG RESETSTAT` across every db and named store.
    pub fn reset_stats(&mut self) {
        for position in 0..self.stores.positions() {
            if let Some(mut store) = self.stores.lend_position(&mut self.holds, position) {
                store.reset_stats();
            }
        }
    }

    /// `FLUSHALL` (this cell's slice): every default database plus named
    /// *memory* namespaces. Durable stores are skipped by construction — a
    /// durable flush needs per-key `Delete` records (S10/S11 territory) and
    /// the command layer refuses it first (ADR-0015 deviations); the skip
    /// here is defense in depth, never the primary gate.
    pub fn flush_all(&mut self, now: Nanos) {
        for position in 0..self.stores.positions() {
            let named = self.stores.named_at(position).map(|entry| entry.id);
            if named
                .and_then(|id| self.named.get_by_id(id))
                .is_some_and(|s| s.mode != NsMode::Memory)
            {
                continue;
            }
            if let Some(mut store) = self.stores.lend_position(&mut self.holds, position) {
                store.flush(now, &mut self.issuer);
            }
        }
        self.refresh_pressure();
    }

    /// `FLUSHDB` (this cell's slice) of one database. A durable namespace's
    /// flush is refused at the command layer, as
    /// [`flush_all`](Self::flush_all)'s.
    pub fn flush_ns(&mut self, ns: NsId, now: Nanos) {
        if let Some((mut store, issuer)) = self.store_and_issuer(ns) {
            store.flush(now, issuer);
        }
    }

    /// The cell's issuer, for what is built beside the keyspace and then
    /// installed in it (a recovered tiered table).
    pub fn instance_issuer(&mut self) -> &mut InstanceIssuer {
        &mut self.issuer
    }

    /// The store behind `ns`, materialized on first touch (`None`: unknown or
    /// dropped), and the issuer its instances are stamped by.
    fn store_and_issuer(&mut self, ns: NsId) -> Option<(StoreMut<'_>, &mut InstanceIssuer)> {
        if ns.0 < FIRST_NAMED_NS_ID {
            let _ = self.db_mut(ns.0 as usize);
        } else {
            let _ = self.ns_store_mut(ns)?;
        }
        self.existing_store_and_issuer(ns)
    }

    /// [`store_and_issuer`](Self::store_and_issuer) **iff already
    /// materialized**.
    pub(crate) fn existing_store_and_issuer(
        &mut self,
        ns: NsId,
    ) -> Option<(StoreMut<'_>, &mut InstanceIssuer)> {
        let store = self.stores.lend(&mut self.holds, lent_of(ns))?;
        Some((store, &mut self.issuer))
    }

    /// `ns`'s store, the issuer and the registry, borrowed apart: a step
    /// that moves a copy and its cell machine together.
    #[cfg(feature = "doc")]
    pub(crate) fn store_issuer_registry(
        &mut self,
        ns: NsId,
    ) -> Option<(StoreMut<'_>, &mut InstanceIssuer, &mut IndexRegistry)> {
        let store = self.stores.lend(&mut self.holds, lent_of(ns))?;
        Some((store, &mut self.issuer, &mut self.indexes))
    }

    /// One budgeted expiry MAINTAIN slice across every materialized store
    /// (M1-S05 over M1-S08): the fire, step and sweep-slot budgets are
    /// shared — later stores see what earlier ones left, so a storm in one
    /// db cannot multiply the slice by the store count (ADR-0008 A1 rule
    /// 6 for the sweep: a spent slot budget withholds only the sweep; the
    /// wheels still tick). The walk rotates: each slice starts at the
    /// first store the previous one left unserved on any budget
    /// (`expire_hand`, the Redis `current_db` shape), so a db whose storm
    /// exhausts every slice cannot starve the others — it yields one slice
    /// per rotation. `lag_ms` is the worst wheel debt across every store,
    /// served or not (it drives the plane's debt escalation and renders as
    /// `expiry_debt_ms`); a store the slice never reached reports its
    /// standing debt, never 0.
    ///
    /// Every death spends `run` (ADR-0223 D15): spent, the slice ends, its
    /// store unserved, and the tick's eviction gets nothing of it. The run is
    /// cut where a store's expiry is left behind `now`.
    pub fn expire_tick(
        &mut self,
        now: Nanos,
        budget: ExpiryBudget,
        run: &mut DeathRun,
    ) -> ExpiryStats {
        #[cfg(inf_canary_sidecar_clock_running)]
        {
            self.expiry_ran_at = now;
        }
        let mut total = ExpiryStats::default();
        let mut left = budget;
        let rotation = DEFAULT_DBS + self.stores.named().len();
        let start = self.expire_hand % rotation;
        let mut unserved: Option<usize> = None;
        for k in 0..rotation {
            let at = (start + k) % rotation;
            let Some(mut store) = self.stores.lend_position(&mut self.holds, at) else {
                continue;
            };
            if left.max_fires == 0 || left.max_steps == 0 || run.is_spent() {
                unserved.get_or_insert(at);
                break;
            }
            // A store whose sweep an earlier store's slots left no budget
            // is unserved; one that spent the budget itself had its turn.
            let withheld = left.max_sweep_slots == 0;
            run.begin_loop();
            let s = store.expire_tick(now, left, run);
            if withheld && s.sweep_stop == SweepStop::Budget {
                unserved.get_or_insert(at);
            }
            let consumed = s.fires_charged();
            left.max_fires =
                left.max_fires.saturating_sub(consumed.min(u64::from(u32::MAX)) as u32);
            left.max_steps = left.max_steps.saturating_sub(s.steps);
            left.max_sweep_slots = left.max_sweep_slots.saturating_sub(s.sweep_slots);
            fold_expiry(&mut total, &s);
        }
        self.expire_hand = unserved.unwrap_or(start);
        // The rotation and each store's loop stop on the spent run: its
        // candidates are the expiry any store still owes.
        run.stops(|| self.expiry_owed(now));
        total.lag_ms = self.expiry_lag_ms(now);
        if total.reaped + total.swept > 0 {
            self.refresh_pressure();
        }
        total
    }

    /// The drain predicate over every store (ADR-0008 A1 O3): each wheel
    /// has caught up to `now` and each sweep owes nothing a drain frozen at
    /// `now` must wait for. A pure read; the drain ticks until it holds.
    #[must_use]
    pub fn expiry_settled(&self, now: Nanos) -> bool {
        self.all_stores().all(|store| store.expiry_settled(now))
    }

    // ---- pressure (M1-S07) ----

    /// Applies pressure config (per-cell share) and pushes the policy into
    /// every materialized db (tracking mode + CMS lifecycle) and into every
    /// **inheriting** named memory store — one with its own `EVICTION`
    /// keeps it: explicit beats inherited (ADR-0068 D3).
    pub fn set_pressure(&mut self, pressure: PressureConfig) {
        self.pressure = pressure;
        for position in 0..self.stores.positions() {
            let named = self.stores.named_at(position).map(|entry| entry.id);
            let spec = named.map(|id| self.named.get_by_id(id));
            // A database inherits; a named store only if memory-mode and inheriting.
            if spec
                .is_some_and(|s| !s.is_some_and(|s| s.mode == NsMode::Memory && s.policy.is_none()))
            {
                continue;
            }
            if let Some(mut store) = self.stores.lend_position(&mut self.holds, position) {
                store.set_eviction_policy(pressure.policy);
            }
        }
        self.refresh_pressure();
    }

    /// Pushes the per-namespace budget divisor (the node's cell count —
    /// the CONFIG sweep calls this beside [`set_pressure`](Self::set_pressure)).
    /// Every materialized store's cached share and flag recompute here, so
    /// a cell-count change can never leave a stale share behind.
    pub fn set_budget_shares(&mut self, shares: u64) {
        self.budget_shares = shares.max(1);
        for i in 0..self.stores.named().len() {
            let spec = self.named.get_by_id(self.stores.named()[i].id);
            self.stores.named_mut()[i].budget_share = match spec {
                Some(s) if s.mode == NsMode::Memory => {
                    ns_budget_share(s.maxmemory, self.budget_shares)
                }
                _ => 0,
            };
        }
        self.refresh_pressure();
    }

    #[inline]
    pub fn pressure(&self) -> PressureConfig {
        self.pressure
    }

    /// The cached write-path flag: one branch, no summation (M1-S07).
    #[inline]
    pub fn over_limit(&self) -> bool {
        self.over_limit
    }

    /// Logical used bytes across dbs, named stores, and index trees —
    /// L5 attribution truth (ADR-0068 D5), the `sum(domains)` figure.
    /// Not the `maxmemory` comparable: that is
    /// [`pool_used_bytes`](Self::pool_used_bytes) (ADR-0068 A1), which
    /// leaves out the stores with a budget authority of their own.
    /// Reclaim authority differs per store: budget-less memory stores
    /// join the global hand, budgeted ones own their per-namespace pass,
    /// and durable/tiered stores never evict, so their sustained pressure
    /// resolves as honest OOM refusals. Index trees count too (ADR-0216
    /// D12: an unattributed byte is a lie) — eviction shrinks them back
    /// through the S04 removal hook, never directly.
    pub fn used_bytes(&self) -> u64 {
        let named: u64 = self.stores.named().iter().map(|e| e.store().used_bytes()).sum();
        let idx: u64 = self.all_stores().map(|s| s.idx_memory().idx_tree_bytes).sum::<u64>()
            + self.idx_reclaim_memory().idx_tree_bytes;
        self.dbs().map(|(_, s)| s.used_bytes()).sum::<u64>() + named + idx
    }

    /// Bytes the node hand may reclaim (ADR-0068 A1): the numbered dbs
    /// and every named store **without** its own budget authority, index
    /// trees included. A budgeted memory namespace is its own authority
    /// — its bytes stay in [`used_bytes`](Self::used_bytes) (D5) but never
    /// drive the global flag or the hand.
    pub fn pool_used_bytes(&self) -> u64 {
        let dbs: u64 =
            self.dbs().map(|(_, s)| s.used_bytes() + s.idx_memory().idx_tree_bytes).sum();
        let named: u64 = self
            .stores
            .named()
            .iter()
            .filter(|e| e.budget_share == 0)
            .map(|e| e.store().used_bytes() + e.store().idx_memory().idx_tree_bytes)
            .sum();
        dbs + named
    }

    /// The worst standing wheel debt across every materialized store at
    /// `now` — the `expiry_debt` figure the plane escalates on and INFO
    /// renders (F-L05-03: the fold covers stores the slice never reached).
    #[must_use]
    pub fn expiry_lag_ms(&self, now: Nanos) -> u64 {
        self.all_stores().map(|s| s.expiry_lag_ms(now)).max().unwrap_or(0)
    }

    /// Recomputes the cached pressure flags — global and per-namespace
    /// (ADR-0068 D5: the per-ns flags cache at the same touch points).
    /// Called after mutations. The per-namespace half folds each budgeted
    /// named store's `used_bytes()` and index memory on every call; the global
    /// half short-circuits when no limit is set. Per-ns comparisons include
    /// the namespace's index-tree bytes (ADR-0216 D12 — index growth tightens
    /// the document budget).
    #[inline]
    pub fn refresh_pressure(&mut self) {
        self.over_limit =
            self.pressure.limit_bytes != 0 && self.pool_used_bytes() > self.pressure.limit_bytes;
        for i in 0..self.stores.named().len() {
            let entry = &self.stores.named()[i];
            if entry.budget_share == 0 {
                self.stores.named_mut()[i].over_limit = false;
                continue;
            }
            let over = entry.pressure_bytes() > entry.budget_share;
            self.stores.named_mut()[i].over_limit = over;
        }
    }

    /// The write-path OOM gate (M1-S07): callers reach this only for
    /// DENYOOM commands when `over_limit` is already set. Unfreeable
    /// pressure answers OOM immediately (nothing in the rotation set
    /// evicts); otherwise the escalation is inline and bounded — free
    /// victims now, re-check, and only then issue the honest OOM.
    pub fn free_for_write(&mut self, now: Nanos) -> Result<(), OpError> {
        if !self.over_limit {
            return Ok(());
        }
        let limit = self.pressure.limit_bytes;
        // A command's run of deaths (ADR-0223 D15): cut, the gate answers as
        // at its last victim.
        let mut run = self.death_run();
        self.evict_toward(limit, INLINE_MAX_EVICTIONS, &mut TrimAllowance::write(), now, &mut run);
        self.refresh_pressure();
        self.death_run_end(run);
        if self.over_limit { Err(OpError::OutOfMemory) } else { Ok(()) }
    }

    /// A run of deaths at this cell's budget (ADR-0223 D15): one a command's
    /// OOM gate, one a MAINTAIN tick, ended by [`death_run_end`](Self::death_run_end).
    #[must_use]
    pub fn death_run(&self) -> DeathRun {
        DeathRun::with_limit(self.death_run_charges)
    }

    /// Ends `run`, a gate's or a MAINTAIN tick's: counted cut
    /// (`idx_death_runs_cut`) where a loop of its deaths stopped on its spent
    /// budget with a candidate left, an expiry still behind `now` or a victim
    /// over an eviction's target (ADR-0223 D15, `DeathRun::stops`).
    pub fn death_run_end(&mut self, run: DeathRun) {
        if run.is_cut() {
            self.death_runs_cut += 1;
        }
    }

    /// Whether any store's expiry is behind `now`.
    fn expiry_owed(&self, now: Nanos) -> bool {
        self.all_stores().any(|store| store.expiry_owed(now))
    }

    /// Whether a member of the global hand holds a victim its policy may take.
    fn hand_holds_victim(&self, node_evicts: bool) -> bool {
        (0..DEFAULT_DBS + self.stores.named().len()).any(|at| {
            let store = match at.checked_sub(DEFAULT_DBS) {
                None => self.stores.db(at),
                Some(named) => Some(self.stores.named()[named].store()),
            };
            self.hand_member(node_evicts, at) && store.is_some_and(holds_victim)
        })
    }

    /// Runs of deaths their budget cut, this boot (the cell's).
    #[must_use]
    pub fn death_runs_cut(&self) -> u64 {
        self.death_runs_cut
    }

    /// Tests: a run of deaths spends `charges`, lowered from the shipped
    /// `DEATH_RUN_CHARGES_MAX` and never raised past it, nor to 0: a run makes
    /// at least one death.
    #[cfg(any(test, feature = "test-support"))]
    pub fn death_run_for_test(&mut self, charges: u64) {
        self.death_run_charges = charges.clamp(1, crate::limits::DEATH_RUN_CHARGES_MAX);
    }

    /// The namespace-scoped write-path OOM gate (M4-S27, ADR-0068 D4):
    /// `None` when `ns` is not a named memory namespace with its own
    /// `MAXMEMORY` — the caller falls back to the global gate (numbered
    /// dbs, inheriting memory stores, durable, tiered). Otherwise the
    /// namespace's own verdict: one branch on its cached flag, then the
    /// bounded inline pass over **its own keys only**, then honest OOM.
    pub fn ns_free_for_write(&mut self, ns: NsId, now: Nanos) -> Option<Result<(), OpError>> {
        let spec = self.named.get_by_id(ns)?;
        if spec.mode != NsMode::Memory || spec.maxmemory.is_none() {
            return None;
        }
        // Materialize so the first write to a budgeted namespace is gated
        // by its own budget, never the global flag (D4 scope).
        self.ns_store_mut(ns)?;
        let i = self.stores.named().iter().position(|e| e.id == ns).expect("materialized above");
        if !self.stores.named()[i].over_limit {
            return Some(Ok(()));
        }
        let target = self.stores.named()[i].budget_share;
        let spares = &mut TrimAllowance::write();
        let mut run = self.death_run();
        self.evict_ns_toward(i, target, INLINE_MAX_EVICTIONS, spares, now, &mut run);
        self.refresh_pressure();
        self.death_run_end(run);
        Some(if self.stores.named()[i].over_limit { Err(OpError::OutOfMemory) } else { Ok(()) })
    }

    /// The cached per-namespace budget flag (test/introspection surface;
    /// the write path goes through [`ns_free_for_write`](Self::ns_free_for_write)).
    #[must_use]
    pub fn ns_over_limit(&self, ns: NsId) -> bool {
        self.stores.named().iter().any(|e| e.id == ns && e.over_limit)
    }

    /// A MAINTAIN turn's release of the retained account (ADR-0229 D9):
    /// Queued versions freed oldest first, each where it lies, at least one,
    /// then until `REPLY_RELEASES_PER_TURN` versions or one maximum value's
    /// bytes. Nothing Queued, it frees nothing.
    pub fn release_retained_turn(&mut self) -> crate::store::TurnWork {
        self.stores.lend_cell(&mut self.holds).release_turn()
    }

    /// A stream's own step (ADR-0229 D9) over its owner's holds in
    /// `lent`, the store it reads, lent for the pull. A store with no lend,
    /// its namespace dropped, has lost every source: `Released`.
    pub fn pull(&mut self, lent: Lent, owner: &StreamOwner) -> Pulled {
        match self.lend(lent) {
            Some(mut store) => store.pull(owner, OwnStep::Next),
            None => Pulled::Released,
        }
    }

    /// A stream's step that reads no byte (ADR-0249 D9, *The Keep*):
    /// [`Keyspace::pull`]'s reading of the sources and its stamps, the
    /// stream's place in the stale order and every entry it holds, so each
    /// clause of an open's capacity test sees a stream its consumer kept.
    pub fn keep(&mut self, lent: Lent, owner: &StreamOwner) -> Pulled {
        match self.lend(lent) {
            Some(mut store) => store.pull(owner, OwnStep::Keep),
            None => Pulled::Released,
        }
    }

    /// The cell's stall clock in milliseconds, as the latest
    /// [`Keyspace::reply_pass`] left it: the one count that a producer's
    /// stamps and a consumer's ages read (ADR-0249 D9).
    #[must_use]
    pub fn stall_ms(&self) -> u64 {
        self.holds.stall_ms()
    }

    /// One eviction MAINTAIN slice: CMS decay everywhere it is armed, the
    /// global leg toward the node low watermark (`limit − limit/16`), then
    /// each budgeted named store toward its own low watermark under what
    /// remains of the slice budget (shared like the expiry slice — later
    /// stores see what earlier ones left, so one namespace cannot multiply
    /// the slice). Proactive — a config change shows observable effect
    /// within one MAINTAIN round even with no writes arriving (M1-S03 AC).
    /// `spares` is the tick's one allowance for the index trees' spares: what
    /// [`idx_trim_tick`](Self::idx_trim_tick) left of it. `run` is the tick's
    /// run of deaths, what its expiry left (ADR-0223 D15).
    pub fn evict_tick(
        &mut self,
        now: Nanos,
        budget: EvictBudget,
        spares: &mut TrimAllowance,
        run: &mut DeathRun,
    ) -> EvictStats {
        for position in 0..self.stores.positions() {
            if let Some(mut store) = self.stores.lend_position(&mut self.holds, position) {
                store.evict_maintain(now);
            }
        }
        let mut stats = EvictStats::default();
        let mut left = budget.max_evictions;
        let limit = self.pressure.limit_bytes;
        if limit != 0 {
            let step = self.evict_toward(low_watermark(limit), left, spares, now, run);
            left -= step.spent().min(left);
            stats.absorb(step);
        }
        let mut i = 0;
        while i < self.stores.named().len() && left > 0 {
            let share = self.stores.named()[i].budget_share;
            if share != 0 {
                let step = self.evict_ns_toward(i, low_watermark(share), left, spares, now, run);
                left -= step.spent().min(left);
                stats.absorb(step);
            }
            i += 1;
        }
        self.refresh_pressure();
        stats
    }

    /// Bounded eviction loop over the global rotation set (ADR-0068 D2):
    /// the materialized dbs (under the node policy) plus every named
    /// memory store **without** its own budget whose effective policy
    /// evicts. One victim per step until usage reaches `target`, the
    /// budget is spent, or a dry rotation proves nothing qualifies —
    /// [`DRY_STEPS_PER_MEMBER`] chances per rotation member. The target
    /// is measured on the pool (ADR-0068 A1): the hand can reach every
    /// byte it is asked to reclaim, so a budgeted namespace's growth can
    /// never turn into numbered-db key death. Spares before keys:
    /// while a tree the target counts is marked, the pass trims it, each
    /// allocation freed spending of `spares` and as an eviction does, and no
    /// key dies: past either the pass ends. Each death spends `run`; spent,
    /// the pass ends before its dry-step rule, the run cut where a hand member
    /// still holds a victim (ADR-0223 D15).
    fn evict_toward(
        &mut self,
        target: u64,
        max_evictions: u32,
        spares: &mut TrimAllowance,
        now: Nanos,
        run: &mut DeathRun,
    ) -> EvictStats {
        let mut stats = EvictStats::default();
        let samples = self.pressure.samples;
        let node_evicts = self.pressure.policy != EvictionPolicy::NoEviction;
        let eligible_named = self.stores.named().iter().filter(|e| named_in_hand(e)).count() as u32;
        let dry_limit = DRY_STEPS_PER_MEMBER * (DEFAULT_DBS as u32 + eligible_named);
        let rotation = DEFAULT_DBS + self.stores.named().len();
        let mut dry_steps = 0u32;
        run.begin_loop();
        while self.pool_used_bytes() > target && stats.spent() < max_evictions {
            match self.trim_step(TrimScope::Pool, trim_budget(max_evictions, &stats), spares) {
                TrimStep::Freed(freed) => {
                    stats.spares_freed += u64::from(freed);
                    continue;
                }
                TrimStep::Short => break,
                TrimStep::Unmarked => {}
            }
            if !node_evicts && eligible_named == 0 {
                // Nothing in the rotation set may evict — the honest OOM path.
                break;
            }
            if run.stops(|| self.hand_holds_victim(node_evicts)) || dry_steps >= dry_limit {
                break;
            }
            // Rotate to the next hand member without spending dry budget
            // on holes and out-of-hand stores (at least one member is
            // eligible — checked above — so this terminates); only real
            // sweep attempts may conclude "nothing evictable".
            self.hand_db %= rotation;
            while !self.hand_member(node_evicts, self.hand_db) {
                self.hand_db = (self.hand_db + 1) % rotation;
            }
            let at = self.hand_db;
            let step = match self.stores.lend_position(&mut self.holds, at) {
                Some(mut store) if !store.is_empty() => store.evict_step(samples, now, run),
                _ => EvictStats::default(),
            };
            if step.evicted == 0 && step.freed_bytes == 0 {
                dry_steps += 1;
                self.hand_db = (self.hand_db + 1) % rotation;
            } else {
                dry_steps = 0;
            }
            stats.absorb(step);
        }
        stats
    }

    /// Whether rotation position `at` is in the global hand right now.
    fn hand_member(&self, node_evicts: bool, at: usize) -> bool {
        if at < DEFAULT_DBS {
            node_evicts && self.stores.db(at).is_some()
        } else {
            named_in_hand(&self.stores.named()[at - DEFAULT_DBS])
        }
    }

    /// One namespace's own budget pass (ADR-0068 D2): evict from **this
    /// store only** until it and its index trees (ADR-0216 D12) are at
    /// `target`, bounded by `max_evictions` and [`NS_DRY_STEP_LIMIT`].
    /// Spares before keys, as [`evict_toward`](Self::evict_toward).
    /// Isolation is structural: no other store's keys or trees and no global
    /// dry-step accounting are touched. Each death spends `run`, as
    /// [`evict_toward`](Self::evict_toward)'s, the run cut where this store
    /// still holds a victim.
    fn evict_ns_toward(
        &mut self,
        i: usize,
        target: u64,
        max_evictions: u32,
        spares: &mut TrimAllowance,
        now: Nanos,
        run: &mut DeathRun,
    ) -> EvictStats {
        let samples = self.pressure.samples;
        let scope = TrimScope::Namespace(self.stores.named()[i].id);
        let mut stats = EvictStats::default();
        let mut dry_steps = 0u32;
        run.begin_loop();
        while self.stores.named()[i].pressure_bytes() > target && stats.spent() < max_evictions {
            match self.trim_step(scope, trim_budget(max_evictions, &stats), spares) {
                TrimStep::Freed(freed) => {
                    stats.spares_freed += u64::from(freed);
                    continue;
                }
                TrimStep::Short => break,
                TrimStep::Unmarked => {}
            }
            let Some(mut store) = self.stores.lend_position(&mut self.holds, DEFAULT_DBS + i)
            else {
                break;
            };
            let evicts = store.eviction_policy() != EvictionPolicy::NoEviction;
            let left = || holds_victim(&store);
            if !evicts || run.stops(left) || dry_steps >= NS_DRY_STEP_LIMIT {
                break;
            }
            let step = store.evict_step(samples, now, run);
            let dry = step.evicted == 0 && step.freed_bytes == 0;
            dry_steps = if dry { dry_steps + 1 } else { 0 };
            stats.absorb(step);
        }
        stats
    }

    // ---- cross-db ops (M1-S08) ----

    /// `COPY source destination DB n` across databases: value, TTL, and encoding move
    /// exactly like the single-db copy. Same-db calls delegate.
    pub fn copy_between(
        &mut self,
        source_db: usize,
        source: &[u8],
        target_db: usize,
        target: &[u8],
        replace: bool,
        now: Nanos,
    ) -> Result<crate::store::CopyResult, OpError> {
        if source_db == target_db {
            return self.db_mut(source_db).copy(source, target, replace, now);
        }
        let Some(rec) = self.db_mut(source_db).copy_out(source, now) else {
            return Ok(crate::store::CopyResult::SourceMissing);
        };
        // Cross-db COPY is excluded from the plane brackets (ADR-0139
        // D3): the destination store is only unambiguous here.
        let mut dst_store = self.db_mut(target_db);
        #[cfg(feature = "doc")]
        {
            dst_store.idx_copy_bracket(target, |store| store.copy_in(target, &rec, replace, now))
        }
        #[cfg(not(feature = "doc"))]
        dst_store.copy_in(target, &rec, replace, now)
    }

    // ---- named namespaces (M1-S08 registry; M2-S08 stores + catalog) ----

    /// Tiered entries whose threshold the last [`seed_catalog`]
    /// (Self::seed_catalog) normalized (ADR-0102 D4).
    #[must_use]
    pub fn seed_normalized_thresholds(&self) -> u32 {
        self.seed_normalized_thresholds
    }

    /// Everything [`ns_create`](Self::ns_create) would refuse, without
    /// applying anything (ADR-0103 D3): the registry rules, the tier
    /// gauntlet, and the reserved-VA admission arithmetic. The apply-time
    /// failures it cannot foresee are the OS refusing the ring reservation
    /// itself and an admission bound lowered between the check and the
    /// apply; a node's `CREATE` whose apply is refused after its answer
    /// rolls back.
    ///
    /// # Errors
    /// The refusal `ns_create` would answer.
    pub fn ns_create_check(&self, spec: &NsSpec) -> Result<(), NsError> {
        self.named.check(spec)?;
        if let Some(tier) = &spec.tier {
            let reserve = tier.ring_bytes().ok_or(NsError::InvalidTierConfig(
                "MEM-BUDGET + MAINTAIN-SLICE has no representable ring reservation",
            ))?;
            if self.tiered_store(spec.id).is_some() {
                return Err(NsError::Exists);
            }
            self.tiered_admit_check(reserve)?;
        }
        Ok(())
    }

    /// Creates the namespace `spec`: every admission a creation asks
    /// ([`ns_create_check`](Self::ns_create_check)), then the namespace.
    /// The capped holders of a tiered spec's table register on `census`,
    /// the cell's (ADR-0163 D2). A refusal leaves nothing behind.
    ///
    /// # Errors
    /// The admissions', or the OS refusing the ring's reservation.
    pub fn ns_create(&mut self, spec: NsSpec, census: &Rc<CapCensus>) -> Result<(), NsError> {
        self.ns_create_check(&spec)?;
        self.ns_install(spec, census)
    }

    /// Registers `spec` and, for a tiered spec (M4-S19), materializes the
    /// cell's `TieredTable`; the two succeed or fail together. It does not
    /// ask the reserved-VA limit, which is a creation's: a namespace the
    /// catalog holds stands whatever the limit is now (ADR-0062 D4).
    fn ns_install(&mut self, spec: NsSpec, census: &Rc<CapCensus>) -> Result<(), NsError> {
        let tier = spec.tier;
        let (id, name) = (spec.id, spec.name.clone());
        self.named.create(spec)?;
        if let Some(tier) = tier
            && let Err(e) = self.install_tiered_spec(id, &tier, census)
        {
            self.named.drop_ns(&name).expect("just created");
            return Err(e.into());
        }
        // A name now resolves to this id: compiles that read it are stale.
        self.ns_epoch = self.ns_epoch.wrapping_add(1);
        Ok(())
    }

    /// Hot-reloads a memory namespace's pressure knobs (M4-S27, ADR-0068
    /// D3): the registry entry, the materialized store's policy, and the
    /// cached budget share update together. `policy = None` returns the
    /// store to inheriting the node policy; `maxmemory = None` removes the
    /// per-namespace budget (the store rejoins the global hand).
    ///
    /// # Errors
    /// Typed refusals for unknown, durable, and tiered namespaces (D1:
    /// durable never evicts; tiered budgets belong to ADR-0062).
    pub fn ns_set_memory(
        &mut self,
        name: &[u8],
        policy: Option<EvictionPolicy>,
        maxmemory: Option<u64>,
    ) -> Result<(), NsError> {
        self.named.set_memory_pressure(name, policy, maxmemory)?;
        let spec = self.named.get(name).expect("just updated");
        let (id, effective) = (spec.id, spec.policy.unwrap_or(self.pressure.policy));
        let share = ns_budget_share(spec.maxmemory, self.budget_shares);
        if let Ok(at) = self.stores.named_position(id) {
            self.stores.named_mut()[at].budget_share = share;
            if let Some(mut store) = self.stores.lend(&mut self.holds, Lent::Named(id)) {
                store.set_eviction_policy(effective);
            }
        }
        self.refresh_pressure();
        Ok(())
    }

    /// Everything [`ns_drop`](Self::ns_drop) of the namespace `name`
    /// holds would need, without applying anything (ADR-0189 D5): the
    /// default databases are immutable and the name must be registered.
    ///
    /// # Errors
    /// `DefaultImmutable` / `Unknown`, as the registry answers a drop.
    pub fn ns_drop_check(&self, name: &[u8]) -> Result<&NsSpec, NsError> {
        if crate::ns::is_default_name(name) {
            return Err(NsError::DefaultImmutable);
        }
        self.named.get(name).ok_or(NsError::Unknown)
    }

    /// Applies an accepted `DROP` on the node's keyspace (ADR-0189 D4):
    /// the namespace the receipt names leaves the registry **and** its
    /// store, with all its data, or was never here. The id is never
    /// reused; log records naming it are skipped on replay. A tiered
    /// namespace's table drops with it (ADR-0062 D7): the `Region` unmaps,
    /// returning exactly its ring to the D4 admitted sum. The plane owns
    /// the file half of the teardown: `inf-store` does no I/O.
    ///
    /// # Errors
    /// [`NsError::Uncataloged`] on a keyspace no catalog writer answers.
    pub fn ns_drop(&mut self, receipt: &DropPersisted) -> Result<DropApplied, NsError> {
        if self.cataloging == Cataloging::Uncataloged {
            return Err(NsError::Uncataloged);
        }
        let Some(name) = self.named.get_by_id(receipt.id()).map(|spec| spec.name.clone()) else {
            return Ok(DropApplied::Absent);
        };
        self.drop_named(&name).map(DropApplied::Removed)
    }

    /// Drops a named namespace on a keyspace no catalog writer answers (a
    /// model's, a planeless tier's or a test's), returning the spec it had.
    ///
    /// # Errors
    /// `Unknown` / `DefaultImmutable` from the registry;
    /// [`NsError::Cataloged`] on the node's keyspace, which drops only with
    /// a receipt ([`ns_drop`](Self::ns_drop)).
    pub fn ns_drop_uncataloged(&mut self, name: &[u8]) -> Result<NsSpec, NsError> {
        if self.cataloging == Cataloging::Cataloged {
            return Err(NsError::Cataloged);
        }
        self.drop_named(name)
    }

    /// The planted canary's drop before the catalog writer's answer (the
    /// order the receipt replaces).
    #[cfg(inf_canary_ns_apply_before_swap)]
    pub fn ns_drop_planted(&mut self, name: &[u8]) -> Result<NsSpec, NsError> {
        self.drop_named(name)
    }

    /// The one drop body: the registry entry, its store, its tiered table
    /// and its index declarations go together.
    fn drop_named(&mut self, name: &[u8]) -> Result<NsSpec, NsError> {
        let spec = self.named.drop_ns(name)?;
        let id = spec.id;
        // Its retained versions are unlinked before its arenas go (ADR-0224 D2).
        self.stores.drop_named(&mut self.holds, id);
        self.tiered_stores.retain(|(nid, _)| *nid != id);
        // A namespace drop takes its index declarations and trees
        // with it (M4.5-S03) — their ids stay retired.
        self.indexes.remove_ns(id);
        // The name resolves to nothing now, whether or not an index went.
        self.ns_epoch = self.ns_epoch.wrapping_add(1);
        self.refresh_pressure();
        Ok(spec)
    }

    /// The catalog's epoch, the one a compile's validity reads (ADR-0238
    /// D5.3): the index registry's epoch plus, wrapping, the namespace
    /// epoch. Each half moves by at least 1 at every event that changes a
    /// fact compilation reads (an index created, dropped, flipped or
    /// rebuilt; a namespace created or dropped; a seed) and never down, so
    /// the sum moves at every one and repeats only after 2^64 events.
    pub fn catalog_epoch(&self) -> u64 {
        self.indexes.epoch().wrapping_add(self.ns_epoch)
    }

    /// True when the boot catalog tombstoned `ns` (ADR-0100 D6): residue
    /// naming it is the leftover of an acked `DROP`, not corruption.
    pub fn ns_tombstoned(&self, ns: NsId) -> bool {
        self.dropped_ns.contains(&ns)
    }

    /// The boot catalog's tombstones (recovery sweeps each one's
    /// directory whether or not a `MANIFEST` section still names it).
    pub fn ns_tombstones(&self) -> &[NsId] {
        &self.dropped_ns
    }

    /// Hot-reloads a tiered namespace's spec (M4-S19, ADR-0062 D3): the
    /// registry entry and the materialized table update together, or
    /// neither does. CreateOnly keys are the command layer's refusal;
    /// this applies what it is given after re-running the range gauntlet
    /// and the ring bound.
    pub fn ns_set_tier(&mut self, name: &[u8], tier: crate::ns::TierSpec) -> Result<(), NsError> {
        tier.validate().map_err(NsError::InvalidTierConfig)?;
        let spec = self.named.get(name).ok_or(NsError::Unknown)?;
        if spec.tier.is_none() {
            return Err(NsError::NotTiered);
        }
        let id = spec.id;
        // Apply to the table first (it can refuse on the ring bound);
        // the registry write follows only on success.
        if let Some(table) = self.tiered_store_mut(id) {
            table.set_demotion(tier.demotion_config()).map_err(NsError::InvalidTierConfig)?;
            table.set_compaction_config(tier.compaction_config());
            table.set_blob_config(tier.blob_config());
            table.set_disk_budget(tier.disk_budget_bytes);
        }
        self.named.set_tier(name, tier)
    }

    pub fn ns_get(&self, name: &[u8]) -> Option<&NsSpec> {
        self.named.get(name)
    }

    pub fn ns_get_by_id(&self, id: NsId) -> Option<&NsSpec> {
        self.named.get_by_id(id)
    }

    pub fn ns_iter(&self) -> impl Iterator<Item = &NsSpec> {
        self.named.iter()
    }

    /// The store behind named namespace `id`, materializing it on first
    /// touch; `None` when the id isn't registered (unknown or dropped).
    ///
    /// Materialization applies the spec's pressure semantics (M4-S27,
    /// ADR-0068): a **memory** store carries its own `EVICTION` (or
    /// inherits the node policy) and its `MAXMEMORY` share; durable stores
    /// — including tiered shells — stay pinned `NoEviction` (ADR-0015 D5:
    /// eviction without `Delete` records resurrects keys on replay). Only
    /// memory-mode stores can ever carry an evicting policy — the global
    /// hand's eligibility test stands on that invariant.
    pub fn ns_store_mut(&mut self, id: NsId) -> Option<StoreMut<'_>> {
        let at = match self.stores.named_position(id) {
            // A store is built for a registered namespace and leaves with its
            // entry (`drop_named`, the seed), so one found needs no second look.
            Ok(at) => {
                debug_assert!(self.named.get_by_id(id).is_some(), "a store outlived its entry");
                return self.stores.lend_named(&mut self.holds, at);
            }
            Err(at) => at,
        };
        let spec = self.named.get_by_id(id)?;
        let (policy, budget_share) = match spec.mode {
            NsMode::Memory => (
                spec.policy.unwrap_or(self.pressure.policy),
                ns_budget_share(spec.maxmemory, self.budget_shares),
            ),
            NsMode::Durable | NsMode::Topic => (EvictionPolicy::NoEviction, 0),
        };
        let mut cfg = self.cfg;
        cfg.evict_seed = self.cfg.evict_seed ^ u64::from(id.0).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        // The store meters at the one limit its `CREATE` set, for its life
        // (ADR-0244 D1, D4): nothing changes a spec's limit, so this copy
        // is never stale.
        cfg.doc_max_path_entries = spec.path_entries_max.unwrap_or(PathEntriesMax::CEILING);
        let store = Box::new(CellStore::new(cfg, &mut self.issuer));
        // Id order, so a lend finds a store by binary search (ADR-0224 D1).
        self.stores.insert_named(at, NamedStore::new(id, store, budget_share));
        let mut store =
            self.stores.lend(&mut self.holds, Lent::Named(id)).expect("materialized above");
        store.set_eviction_policy(policy);
        // Attach-block sync point (ADR-0139 D1): declarations that
        // predate materialization install their trees now.
        #[cfg(feature = "doc")]
        install_ns_attaches(&self.indexes, id, &mut store, &mut self.issuer, &self.trees);
        Some(store)
    }

    /// Read-only view of named namespace `id` when materialized.
    pub fn ns_store(&self, id: NsId) -> Option<&CellStore> {
        self.stores.named().iter().find(|e| e.id == id).map(NamedStore::store)
    }

    /// The `JSON.*` reply account of named namespace `id` (ADR-0173 D1), read
    /// without materializing a store: the store's own when it exists, else
    /// the budget every store of this keyspace is built with. `None` when
    /// `id` isn't registered (unknown or dropped). A tiered namespace's
    /// records live in its table, so a cross-cell read of its account must
    /// leave no `CellStore` beside it, as [`Self::ns_store_mut`] would.
    #[cfg(feature = "doc")]
    #[must_use]
    pub fn ns_doc_reply_limit(&self, id: NsId) -> Option<ReplyLimit> {
        self.named.get_by_id(id)?;
        Some(match self.ns_store(id) {
            Some(store) => store.doc_reply_limit(),
            None => ReplyLimit::configured(&self.cfg),
        })
    }

    /// The durability class of namespace `id`: `None` for memory (default
    /// dbs and memory-mode named), `Some` for durable — the one branch the
    /// mutation path pays (L2's degenerate case stays free, M2-S09).
    pub fn ns_fsync_class(&self, id: NsId) -> Option<FsyncClass> {
        if id.0 < FIRST_NAMED_NS_ID {
            return None;
        }
        self.named.get_by_id(id)?.log_class()
    }

    /// True when any durable namespace runs `FSYNC always` — the only
    /// consumer of write-through frames, and therefore of segment
    /// pre-zeroing (M4.5-S36, ADR-0088 D5 amended: an `everysec`-only
    /// cell never pays the zero-fill's second write).
    #[must_use]
    pub fn has_always_namespace(&self) -> bool {
        self.ns_iter().any(|s| s.mode == NsMode::Durable && s.fsync == Some(FsyncClass::Always))
    }

    /// Ascending ids of durable namespaces — the checkpoint walk order
    /// (M2-S10, ADR-0221 D8; memory namespaces have a null log and null
    /// checkpoint coverage).
    #[must_use]
    pub fn durable_ns_ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> =
            self.ns_iter().filter(|s| s.mode == NsMode::Durable).map(|s| s.id.0).collect();
        ids.sort_unstable();
        ids
    }

    /// Boot-time catalog seed (ADR-0015 D3): replaces the registry with the
    /// persisted entries. Runs before the cell replays or serves; any
    /// existing named stores are dropped with their data. Tiered entries
    /// (M4-S19) re-materialize their tables — fresh life at origin zero;
    /// the tiered recovery path (tier files, checkpoint restore) is the
    /// standing wiring obligation, and no live-node write can predate it
    /// (the D8 `USE` refusal keeps the data plane unreachable).
    ///
    /// Index declarations seed per ADR-0216 D8: `dropping` entries resume
    /// their drop (not seeded — removal persists with the next swap);
    /// every other entry survives with id/generation/program/type intact
    /// and regresses to `backfilling` (contents are projections and must
    /// rebuild before planning resumes), with the pre-crash-`ready` hint
    /// retained for S06's sidecar path. Generations never bump at boot
    /// (a bump would permanently stale every sidecar — ADR-0073 D5.1).
    ///
    /// # Errors
    /// The first registry-rule violation or ring the OS refuses — a failing
    /// catalog is a fail-stop at boot, never a partial seed; [`NsError::Cataloged`]
    /// on the node's keyspace, which [`cataloged`](Self::cataloged) seeded
    /// once, from its boot catalog.
    pub fn seed_catalog(&mut self, cat: &NsCatalog, census: &Rc<CapCensus>) -> Result<(), NsError> {
        if self.cataloging == Cataloging::Cataloged {
            return Err(NsError::Cataloged);
        }
        self.seed_from_catalog(cat, census)
    }

    /// The one seeding body of [`seed_catalog`](Self::seed_catalog) and
    /// [`cataloged`](Self::cataloged): every tiered table it builds
    /// registers on `census`.
    fn seed_from_catalog(
        &mut self,
        cat: &NsCatalog,
        census: &Rc<CapCensus>,
    ) -> Result<(), NsError> {
        // The registry's epoch restarts at 0 below, so the namespace half
        // takes the whole epoch it replaces plus 1: the sum passes every
        // value it held, and no compile from before the seed is served.
        self.ns_epoch = self.catalog_epoch().wrapping_add(1);
        self.named = NsRegistry::default();
        self.stores.drop_all_named(&mut self.holds);
        self.tiered_stores.clear();
        self.indexes = IndexRegistry::empty();
        self.dropped_ns = cat.dropped.iter().map(|&id| NsId(id)).collect();
        self.seed_normalized_thresholds = 0;
        // Boot restarts every build (ADR-0216 D15): jobs re-derive from
        // the seeded registry at the first MAINTAIN tick.
        self.backfill.clear();
        for spec in &cat.entries {
            // ADR-0102 D4: a catalog written before the ring's inline
            // bound was a gauntlet rule may carry a small budget with
            // the old 16 MiB default threshold. Clamp it to the bound
            // (the value the store would enforce anyway), count it, and
            // let the next persist re-export the normalized spec — a
            // refused boot would strand the directory over a default
            // the operator never chose.
            let mut spec = spec.clone();
            if let Some(tier) = spec.tier.as_mut()
                && let Some(ring) = tier.ring_bytes()
            {
                let cap = crate::ns::TierSpec::blob_threshold_max(ring);
                if tier.blob_threshold_bytes > cap {
                    tier.blob_threshold_bytes = cap;
                    self.seed_normalized_thresholds += 1;
                }
            }
            // Seeding and DDL share one install, so they cannot drift. The
            // reserved-VA limit is the DDL's alone: no operator can raise it
            // before the node serves (ADR-0062 D4).
            self.ns_install(spec, census)?;
        }
        for spec in &cat.index.entries {
            if spec.state == IndexState::Dropping {
                continue;
            }
            let was_ready = spec.state == IndexState::Ready;
            let seeded = IndexSpec { state: IndexState::Backfilling, ..spec.clone() };
            // Decode already ran every record rule (ADR-0216 D11.4), so a
            // refusal here is a violated invariant, not an operating error.
            self.indexes.create(seeded, was_ready).expect("catalog decode validated the record");
        }
        // Attach-block resync (ADR-0139 D1): default dbs survive a
        // re-seed materialized, so any stale attach is rebuilt from the
        // fresh registry (named stores were just cleared and rebuild
        // their attaches at materialization).
        #[cfg(feature = "doc")]
        {
            let Keyspace { stores, holds, indexes, issuer, trees, .. } = self;
            for db in 0..DEFAULT_DBS {
                if let Some(mut store) = stores.lend(holds, Lent::Db(db)) {
                    // Rebuilt under the limits the store was built with.
                    let cfg = store.cfg;
                    *store.idx_mut() = crate::index_maint::CellIndexes::new(&cfg);
                    install_ns_attaches(indexes, NsId(db as u32), &mut store, issuer, trees);
                }
            }
        }
        self.refresh_pressure();
        Ok(())
    }

    /// Snapshot the namespace registry as a catalog's namespace section
    /// (the namespace DDL path; the caller owns the id counter, which
    /// lives on the node). The index section and the tombstones are the
    /// catalog writer's own (ADR-0215 D3, ADR-0100 D2).
    #[cfg(not(inf_canary_idx_snapshot_wins))]
    pub fn export_catalog(&self, next_id: u32) -> NsExport {
        NsExport::new(next_id, self.ns_iter().cloned().collect())
    }

    /// Canary: the export claims the registry's index records, its
    /// counters past them, as the export the writer once shaped its payload
    /// from did: a writer that reads it brings back what the registry has
    /// not dropped yet.
    #[cfg(inf_canary_idx_snapshot_wins)]
    pub fn export_catalog(&self, next_id: u32) -> NsExport {
        let entries = self.indexes.specs();
        let next_index_id = entries.iter().map(|r| r.id.0 + 1).max().unwrap_or(1);
        let next_generation = entries.iter().map(|r| r.generation + 1).max().unwrap_or(1);
        let index = crate::IndexCatalog { next_id: next_index_id, next_generation, entries };
        NsExport { index: Some(index), ..NsExport::new(next_id, self.ns_iter().cloned().collect()) }
    }

    // ---- replay (M2-S08, ADR-0015 D7) ----

    /// Applies one decoded log record — the blind idempotent upsert of
    /// ADR-0011 D4. Records naming an unregistered id (dropped namespace)
    /// or a reserved one are skipped and counted, never an error: the
    /// catalog is authoritative and foreign logs must not wedge recovery.
    /// `spill` lends a tiered namespace's boot replay machine (ADR-0174
    /// D1, D2); the machine keeps the I/O it did for the seam's owner.
    ///
    /// `ExpireAt` deadlines convert from record Unix-ms through `anchor`;
    /// a deadline too far in the future for the internal clock clamps to
    /// the maximum representable (never to `now` — clamping forward-lost
    /// deadlines to the past would expire keys that should live).
    ///
    /// The answer is one of three (ADR-0174 A1.5): consumed; consumed
    /// after priced boot work — a tiered `DEL` that read the cold slots
    /// this boot demoted; or `NeedsRoom(ns)`: the record needs room in the
    /// namespace's window and changed nothing — no marker drained, no slot
    /// moved, the register as it found it — so its driver runs the
    /// machine's [`demote_step`](crate::TierReplay::demote_step) under its
    /// budget and presents it again. Only the two consumed answers carry
    /// the advance token a walker moves its cursor with.
    ///
    /// # Errors
    /// Arena/bounds failures from the store and the typed replay refusals of a
    /// tiered namespace (recovery fail-stop).
    pub fn apply_record(
        &mut self,
        rec: &LogRecordView<'_>,
        now: Nanos,
        anchor: WallAnchor,
        spill: &mut impl ReplaySpill,
    ) -> Result<Replayed, ReplayError> {
        // Tiered namespaces own their records' replay (ADR-0057 D4,
        // routed by M4-S26) — intercepted before the CellStore arms
        // because a tiered namespace also materializes a named CellStore
        // shell, and applying a tiered record there would build state the
        // tiered index never serves (invisible until the first restart).
        let answer = match self.apply_record_tiered(rec, spill)? {
            Some(answer) => answer,
            None => ApplyAnswer::Consumed(self.apply_record_memory(rec, now, anchor)?),
        };
        Ok(advance::answer(answer))
    }

    /// The memory namespaces' replay arms: every record the tiered arms do
    /// not route.
    fn apply_record_memory(
        &mut self,
        rec: &LogRecordView<'_>,
        now: Nanos,
        anchor: WallAnchor,
    ) -> Result<ReplayOutcome, ReplayError> {
        #[cfg(feature = "doc")]
        let life = self.replay_life;
        match *rec {
            LogRecordView::StringPostImage { ns, key, value } => {
                let Some(mut store) = self.replay_store(ns) else {
                    return Ok(ReplayOutcome::SkippedUnknownNs(ns));
                };
                // Replay maintenance (ADR-0072 D4): a string image over a
                // document key is an overwrite death — the same bracket,
                // the same code path, where the store's boot phase brackets.
                #[cfg(feature = "doc")]
                let maint = store.idx_replay_begin(key);
                let outcome = store.replay_set(key, value, now);
                #[cfg(feature = "doc")]
                if let Some(open) = maint {
                    store.idx_replay_end(open);
                }
                outcome.map_err(ReplayError::Store)?;
                Ok(ReplayOutcome::Applied)
            }
            LogRecordView::Delete { ns, key } => {
                let Some(mut store) = self.replay_store(ns) else {
                    return Ok(ReplayOutcome::SkippedUnknownNs(ns));
                };
                #[cfg(feature = "doc")]
                let maint = store.idx_replay_begin(key);
                store.replay_del(key, now);
                #[cfg(feature = "doc")]
                if let Some(open) = maint {
                    store.idx_replay_end(open);
                }
                Ok(ReplayOutcome::Applied)
            }
            LogRecordView::ExpireAt { ns, at_unix_ms, key } => {
                let Some(mut store) = self.replay_store(ns) else {
                    return Ok(ReplayOutcome::SkippedUnknownNs(ns));
                };
                let never = InternalDeadline::At(crate::record::saturating_deadline(u64::MAX));
                let at = anchor.internal_from_unix(at_unix_ms).unwrap_or(never);
                store.replay_expire_at(key, at, now).map_err(ReplayError::Store)?;
                Ok(ReplayOutcome::Applied)
            }
            // Reserved in M2: the catalog is META-owned; no NsOp records
            // are emitted (ADR-0015 D7).
            LogRecordView::NsOp { .. } => Ok(ReplayOutcome::SkippedReserved),
            // Every ColdDisplace record resolves in the tiered
            // pre-dispatch above; this arm exists for exhaustiveness.
            LogRecordView::ColdDisplace { .. } => {
                debug_assert!(false, "ColdDisplace is intercepted by apply_record_tiered");
                Ok(ReplayOutcome::SkippedReserved)
            }
            // Out-of-line reference (M4-S17, ADR-0061 D2) naming a
            // namespace that is not tiered here (dropped, or a foreign
            // log) — memory-mode namespaces have no extents, so nothing
            // in a CellStore can apply it.
            LogRecordView::StringExtentRef { .. } => Ok(ReplayOutcome::SkippedReserved),
            // Checkpoint marker (M2-S10, ADR-0221 D9): carries no state —
            // S13's recovery orchestration consumes its LSN, not replay.
            LogRecordView::CkptBegin { .. } => Ok(ReplayOutcome::SkippedMarker),
            LogRecordView::DocFull { ns, key, lineage, version, idoc } => {
                #[cfg_attr(not(feature = "doc"), allow(unused_mut, reason = "doc-only arm"))]
                let Some(mut store) = self.replay_store(ns) else {
                    return Ok(ReplayOutcome::SkippedUnknownNs(ns));
                };
                #[cfg(feature = "doc")]
                {
                    let maint = store.idx_replay_begin(key);
                    let outcome = store.replay_json_full(key, lineage, version, idoc, life, now);
                    if let Some(open) = maint {
                        store.idx_replay_end(open);
                    }
                    outcome?;
                    Ok(ReplayOutcome::Applied)
                }
                #[cfg(not(feature = "doc"))]
                {
                    let _ = (store, key, lineage, version, idoc, now);
                    Err(ReplayError::DocumentUnsupported)
                }
            }
            LogRecordView::DocDelta {
                ns,
                key,
                lineage,
                base_version,
                match_count,
                post_len,
                opcode,
                program,
                operand,
            } => {
                #[cfg_attr(not(feature = "doc"), allow(unused_mut, reason = "doc-only arm"))]
                let Some(mut store) = self.replay_store(ns) else {
                    return Ok(ReplayOutcome::SkippedUnknownNs(ns));
                };
                #[cfg(feature = "doc")]
                {
                    let program = inf_doc::PathProgram::from_bytes(program)
                        .map_err(ReplayError::InvalidPathProgram)?;
                    let op = inf_doc::decode_apply_op(opcode, operand)
                        .map_err(ReplayError::InvalidDelta)?;
                    let maint = store.idx_replay_begin(key);
                    let outcome = store.replay_json_delta(
                        key,
                        crate::doc::DocDeltaWitness {
                            lineage,
                            base_version,
                            match_count,
                            post_len,
                        },
                        &program,
                        &op,
                        life,
                        now,
                    );
                    if let Some(open) = maint {
                        store.idx_replay_end(open);
                    }
                    let outcome = outcome?;
                    self.note_finding(outcome, key);
                    match outcome {
                        crate::doc::DocReplayOutcome::Applied
                        | crate::doc::DocReplayOutcome::Rebased
                        | crate::doc::DocReplayOutcome::Merged { .. } => Ok(ReplayOutcome::Applied),
                        crate::doc::DocReplayOutcome::SkippedStale => {
                            Ok(ReplayOutcome::SkippedDocDeltaStale)
                        }
                        crate::doc::DocReplayOutcome::Dropped => Ok(ReplayOutcome::DroppedDocDelta),
                        crate::doc::DocReplayOutcome::SkippedMissing => {
                            Ok(ReplayOutcome::SkippedDocDeltaMissing)
                        }
                    }
                }
                #[cfg(not(feature = "doc"))]
                {
                    let _ = (
                        store,
                        key,
                        lineage,
                        base_version,
                        match_count,
                        post_len,
                        opcode,
                        program,
                        operand,
                        now,
                    );
                    Err(ReplayError::DocumentUnsupported)
                }
            }
        }
    }

    /// The tiered replay arms (ADR-0174 D3; register bound by ADR-0059
    /// D9): each record enters the table's replay entry with its parked
    /// markers, so the room question and a `DEL`'s reads precede the
    /// marker drain (ADR-0174 D1, R6). Returns `None` when the
    /// record is not tiered-routed — the caller's CellStore arms own it. A
    /// record that needs room leaves the register armed, as a refused one
    /// does, so it finds the keyspace as it left it when presented again.
    ///
    /// # Errors
    /// Register overflow, marker adjacency violations, and the replay
    /// entry's typed refusals — all recovery fail-stop at the caller.
    fn apply_record_tiered(
        &mut self,
        rec: &LogRecordView<'_>,
        spill: &mut impl ReplaySpill,
    ) -> Result<Option<ApplyAnswer>, ReplayError> {
        // Strict marker adjacency (ADR-0057 D4: markers stage in the same
        // frame immediately before their mutation): while the register is
        // armed, only further markers or the paired mutation — all in the
        // marker's namespace — are legal.
        if let Some(&(pending_ns, _)) = self.pending_displace.first()
            && !follows_displace_marker(rec, pending_ns)
        {
            return Err(ReplayError::Displacement(
                "displacement marker not followed by its paired mutation",
            ));
        }
        match *rec {
            LogRecordView::ColdDisplace { ns, old_addr } => {
                if !self.is_tiered(ns) {
                    // Dropped namespace or a foreign log: the paired
                    // mutation skips the same way — no register entry.
                    return Ok(Some(ApplyAnswer::Consumed(ReplayOutcome::SkippedUnknownNs(ns))));
                }
                if self.pending_displace.len() >= DISPLACE_REGISTER_CAP {
                    return Err(ReplayError::Displacement(
                        "displacement register overflow (ADR-0059 D9 bounds markers at 4)",
                    ));
                }
                self.pending_displace.push((ns, old_addr));
                Ok(Some(ApplyAnswer::Consumed(ReplayOutcome::Applied)))
            }
            LogRecordView::StringPostImage { ns, key, value } => {
                let Some(entry) = self.tiered_entry(ns, key)? else { return Ok(None) };
                let machine = spill.replay_mut(ns);
                let placed = entry
                    .table
                    .replay_upsert_lent(machine, entry.markers, key, value, entry.hash)
                    .map_err(|refusal| ReplayError::Replay { ns, refusal })?;
                Ok(Some(self.placed(ns, placed)))
            }
            LogRecordView::Delete { ns, key } => {
                let Some(entry) = self.tiered_entry(ns, key)? else { return Ok(None) };
                let machine = spill.replay_mut(ns);
                let (_removed, io) = entry
                    .table
                    .replay_delete_lent(machine, entry.markers, key, entry.hash)
                    .map_err(|refusal| ReplayError::Replay { ns, refusal })?;
                self.pending_displace.clear();
                // The planted canary answers a `DEL` that read as one that
                // did not, so its walk asks nothing after the reads.
                let io = if cfg!(inf_canary_recover_del_unasked) { BootIo::None } else { io };
                Ok(Some(applied(io)))
            }
            LogRecordView::StringExtentRef { ns, key, extent_id, offset, len } => {
                let Some(entry) = self.tiered_entry(ns, key)? else { return Ok(None) };
                let ext = ExtentRef { extent_id, offset, len };
                let machine = spill.replay_mut(ns);
                let placed = entry
                    .table
                    .replay_upsert_extent_lent(machine, entry.markers, key, entry.hash, ext)
                    .map_err(|refusal| ReplayError::Replay { ns, refusal })?;
                Ok(Some(self.placed(ns, placed)))
            }
            // Tiered namespaces carry no expiry and no documents in M4
            // (commands refuse; only a foreign log can contain these) —
            // skipped so they never build CellStore-shell state.
            LogRecordView::ExpireAt { ns, .. }
            | LogRecordView::DocFull { ns, .. }
            | LogRecordView::DocDelta { ns, .. }
                if self.is_tiered(ns) =>
            {
                Ok(Some(ApplyAnswer::Consumed(ReplayOutcome::SkippedReserved)))
            }
            LogRecordView::ExpireAt { .. }
            | LogRecordView::NsOp { .. }
            | LogRecordView::CkptBegin { .. }
            | LogRecordView::DocDelta { .. }
            | LogRecordView::DocFull { .. } => Ok(None),
        }
    }

    /// An upsert's answer: placed — its markers drained, so the register
    /// empties — or waiting for room with the register armed.
    fn placed(&mut self, ns: NsId, placement: Placement) -> ApplyAnswer {
        match placement {
            Placement::Placed(_addr, io) => {
                self.pending_displace.clear();
                applied(io)
            }
            Placement::NeedsRoom => ApplyAnswer::NeedsRoom(ns),
        }
    }

    /// The tiered replay entry of a record of `ns` keyed `key`, from one
    /// lookup: `None` when `ns` names no tiered table here — the caller's
    /// CellStore arms own the record. Otherwise the table, its parked
    /// markers as addresses (D4 rule 1) and the key's hash: the entry
    /// drains the markers exactly — by `(hash, old_addr)` — after its room
    /// question and a `DEL`'s reads (ADR-0174 R3, R4, R6). The register
    /// stays armed until the entry succeeds, so a refused record leaves the
    /// keyspace as it found it. An empty register — every record but a
    /// displacing one's mutation — copies nothing.
    fn tiered_entry(
        &mut self,
        ns: NsId,
        key: &[u8],
    ) -> Result<Option<TieredEntry<'_>>, ReplayError> {
        let Keyspace { tiered_stores, pending_displace, displace_scratch, cfg, .. } = self;
        let Some((_, table)) = tiered_stores.iter_mut().find(|(id, _)| *id == ns) else {
            return Ok(None);
        };
        displace_scratch.clear();
        for &(marker_ns, old_addr) in pending_displace.iter() {
            debug_assert_eq!(marker_ns, ns, "adjacency check pinned the namespace");
            let Some(addr) = LogicalAddr::from_raw(old_addr) else {
                return Err(ReplayError::Displacement(
                    "displacement address exceeds the 48-bit logical space",
                ));
            };
            displace_scratch.push(addr);
        }
        Ok(Some(TieredEntry {
            table: table.as_mut(),
            markers: displace_scratch.as_slice(),
            hash: cfg.hasher.hash(key),
        }))
    }

    /// Parked displacement markers awaiting their paired mutation — the
    /// end-of-log check (ADR-0057 D4): recovery fail-stops when this is
    /// non-zero after the last replayed record.
    #[must_use]
    pub fn displace_register_len(&self) -> usize {
        self.pending_displace.len()
    }

    /// Replay enters a tail frame of log life `epoch` (ADR-0031 D3); every
    /// record before the first is the checkpoint's. A stale delta is one the
    /// image holds only in the checkpoint's own life (ADR-0043 D6).
    pub fn replay_frame(&mut self, epoch: u32) {
        #[cfg(feature = "doc")]
        self.replay_life.enter_frame(epoch);
        #[cfg(not(feature = "doc"))]
        let _ = epoch;
    }

    /// What replay met so far that no log of this build holds.
    #[must_use]
    pub fn replay_findings(&self) -> &ReplayFindings {
        &self.replay_findings
    }

    #[cfg(feature = "doc")]
    fn note_finding(&mut self, outcome: crate::doc::DocReplayOutcome, key: &[u8]) {
        use crate::doc::DocReplayOutcome;

        let findings = &mut self.replay_findings;
        match outcome {
            DocReplayOutcome::Applied
            | DocReplayOutcome::SkippedStale
            | DocReplayOutcome::SkippedMissing => {}
            DocReplayOutcome::Rebased => {
                findings.rebased_docs += 1;
                findings.name_read(key);
            }
            DocReplayOutcome::Merged { fits, first } => {
                findings.merged_docs += u64::from(first);
                findings.unfit_deltas += u64::from(!fits);
                findings.name_read(key);
            }
            DocReplayOutcome::Dropped => {
                findings.dropped_deltas += 1;
                findings.name_dropped(key);
            }
        }
    }

    /// Whether `ns` names a materialized tiered table on this cell.
    #[must_use]
    pub fn is_tiered(&self, ns: NsId) -> bool {
        self.tiered_stores.iter().any(|(id, _)| *id == ns)
    }

    /// The node's key hasher (ADR-0232): every store of this keyspace
    /// hashes with it, and the plane copies it for its stage-time
    /// prefetch so the hash it computes is the one the store probes.
    #[inline]
    #[must_use]
    pub fn hasher(&self) -> KeyHasher {
        self.cfg.hasher
    }

    /// Shared view of a tiered table (the command layer's lookup path —
    /// M4-S26; mutation goes through [`tiered_store_mut`](Self::tiered_store_mut)).
    #[must_use]
    pub fn tiered_store(&self, ns: NsId) -> Option<&TieredTable> {
        self.tiered_stores.iter().find(|(id, _)| *id == ns).map(|(_, t)| t.as_ref())
    }

    fn replay_store(&mut self, ns: NsId) -> Option<StoreMut<'_>> {
        // Defaults never log (memory namespaces have a null log — L2);
        // an id below the named floor in a real log is foreign data.
        if ns.0 < FIRST_NAMED_NS_ID {
            return None;
        }
        self.ns_store_mut(ns)
    }

    /// M2-S13: presize a namespace's store from the `.ick` footer's entry
    /// count before recovery streams the checkpoint (see
    /// [`StoreMut::reserve_keys`]). Unknown ids are ignored — a foreign
    /// count must not materialize state the catalog doesn't know.
    pub fn reserve_ns(&mut self, ns: NsId, entries: u64) {
        if ns.0 < FIRST_NAMED_NS_ID {
            return;
        }
        // A tiered namespace's entries live in its table, not the named
        // CellStore shell — presizing the shell would allocate a dataset-
        // sized index nothing ever touches (M4-S26).
        if self.is_tiered(ns) {
            return;
        }
        if let Some((mut store, issuer)) = self.store_and_issuer(ns) {
            store.reserve_keys(usize::try_from(entries).unwrap_or(usize::MAX), issuer);
        }
    }

    // ---- state digest (M2-S13, ADR-0018) ----

    /// Order-independent digest of the cell's live logical state: every
    /// non-expired entry's `(store identity, key, value, expire_at)`
    /// hashed and folded commutatively, so physically different layouts
    /// (arena order, index geometry, materialization order) of the same
    /// logical state digest identically. The recovery determinism oracle:
    /// recovering the same files twice — or recovery vs a reference
    /// full-log replay — must produce equal digests **under the same
    /// injected `now` and wall anchor** (expiry deadlines and cutoffs are
    /// part of the state; L7 injects the clock that interprets them).
    ///
    /// Empty stores contribute nothing: a materialized-but-empty db
    /// digests the same as one never touched. **Tiered namespaces are not
    /// folded** — their records live in the `TieredTable`s, whose
    /// determinism oracle is the m4-tiered/m4-recovery DST's own
    /// reconciliation (never-none + content audits), not this digest
    /// (review 2026-08-30, lane L05).
    pub fn state_digest(&self, now: Nanos) -> StateDigest {
        let mut acc = StateDigest::default();
        for (db, store) in self.dbs() {
            fold_store(&mut acc, store, db as u64, now);
        }
        for entry in self.stores.named() {
            fold_store(&mut acc, entry.store(), NAMED_TAG | u64::from(entry.id.0), now);
        }
        acc
    }

    /// Every materialized `CellStore`: default dbs, then named (aggregation
    /// order is stable but unspecified). Tiered namespaces' tables are not
    /// `CellStore`s and are not here — their footprint is
    /// `tiering_committed_bytes` (ADR-0062), their content the tiered DST's.
    fn all_stores(&self) -> impl Iterator<Item = &CellStore> {
        self.stores.dbs().map(|(_, s)| s).chain(self.stores.named().iter().map(|e| e.store()))
    }
}

/// The target a MAINTAIN eviction slice frees toward under `limit` bytes,
/// `limit − limit/16`: below the limit a write's gate checks.
fn low_watermark(limit: u64) -> u64 {
    limit - limit / 16
}

/// Adds one store's slice to the keyspace total: counts sum, the sweep
/// state folds to the least-settled store, and the stop to the most
/// constrained one.
fn fold_expiry(total: &mut ExpiryStats, s: &ExpiryStats) {
    total.fired += s.fired;
    total.reaped += s.reaped;
    total.stale += s.stale;
    total.steps += s.steps;
    total.armed += s.armed;
    total.refiled += s.refiled;
    total.swept += s.swept;
    total.sweep_slots += s.sweep_slots;
    total.tombstones += s.tombstones;
    total.sweep = total.sweep.fold(s.sweep);
    total.sweep_stop = match (total.sweep_stop, s.sweep_stop) {
        (SweepStop::Budget, _) | (_, SweepStop::Budget) => SweepStop::Budget,
        (SweepStop::PassEnd, _) | (_, SweepStop::PassEnd) => SweepStop::PassEnd,
        (SweepStop::NotOwed, SweepStop::NotOwed) => SweepStop::NotOwed,
    };
}

/// Install every declaration of `ns` into a store's attach block — the
/// ADR-0139 D1 sync helper shared by materialization, DDL, and the seed
/// resync. Each program was validated before it reached the registry: by
/// `Keyspace::idx_create` at DDL and by the catalog decoder at boot.
#[cfg(feature = "doc")]
fn install_ns_attaches(
    indexes: &IndexRegistry,
    ns: NsId,
    store: &mut StoreMut<'_>,
    issuer: &mut InstanceIssuer,
    trees: &crate::index_trim::CellTrees,
) {
    store.idx_mut().join_cell(trees);
    for spec in indexes.iter().filter(|s| s.ns == ns) {
        let kept = indexes.was_ready(spec.id).unwrap_or(false);
        let attach = (spec.id, spec.generation, spec.key_type);
        store.idx_mut().install(attach, &spec.program, kept, issuer, trees);
    }
}

/// The DDL-side program gauntlet (ADR-0216 D11.4) — byte-valid M3
/// bytecode inside the indexable-path fence. A doc-less build refuses:
/// it could not maintain the projection it would be declaring (L8).
#[cfg(feature = "doc")]
fn validate_program_gate(bytes: &[u8]) -> Result<(), IndexError> {
    crate::index_registry::validate_index_program(bytes).map_err(IndexError::InvalidProgram)
}

#[cfg(not(feature = "doc"))]
fn validate_program_gate(_bytes: &[u8]) -> Result<(), IndexError> {
    Err(IndexError::InvalidProgram("indexes require the document engine (doc feature)"))
}

/// This cell's share of a per-namespace `MAXMEMORY` (ADR-0068 D2): the
/// node-wide budget divides by the symmetric cell count exactly like the
/// node `maxmemory`. `0` means "no budget" (the inheritance leg), so a
/// budget smaller than the cell count floors at 1 byte per cell — a
/// nonsense-tiny budget stays a budget, never accidentally unlimited.
fn ns_budget_share(maxmemory: Option<u64>, shares: u64) -> u64 {
    maxmemory.map_or(0, |bytes| (bytes / shares.max(1)).max(1))
}

/// Whether a named store belongs to the global eviction hand (ADR-0068 D2
/// inheritance leg): no budget of its own and an effective policy that
/// evicts. Durable and tiered-shell stores are excluded by construction —
/// their policy is pinned `NoEviction` at materialization.
fn named_in_hand(entry: &NamedStore) -> bool {
    entry.budget_share == 0 && entry.store().eviction_policy() != EvictionPolicy::NoEviction
}

/// Whether `store` holds a victim its own policy may take: none under
/// `noeviction`, a key with a deadline under a `volatile-*` policy, any key
/// under the others. A run spent with none left stopped nothing early
/// (ADR-0223 D15).
fn holds_victim(store: &CellStore) -> bool {
    let policy = store.eviction_policy();
    if policy == EvictionPolicy::NoEviction {
        false
    } else if policy.volatile_only() {
        store.stats().ttl_live > 0
    } else {
        !store.is_empty()
    }
}

/// Aggregated tiered-table memory attribution (M4-S07, L5). Rendered in
/// `INFO tiering`; every field is identically zero on memory-mode nodes
/// and joins the S03 zero-assert set.
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct TieredUsage {
    /// Reserved ring virtual bytes (sum of `R` across tables).
    pub reserved_bytes: u64,
    /// Committed ring bytes — the RAM-residency figure `MEM-BUDGET`
    /// bounds (ADR-0053 D1).
    pub committed_bytes: u64,
    /// Bytes allocated this life (`tail − life_origin`, summed).
    pub allocated_bytes: u64,
    /// Dead bytes (relocations, deletes, seal holes — S14's input).
    pub dead_bytes: u64,
    /// Live record bytes.
    pub live_bytes: u64,
    /// Index bytes (incl. the tiered hash sidecar).
    pub index_bytes: u64,
}

/// Aggregated disk-admission observables (M4-S21, ADR-0063 D5).
/// Rendered in `INFO tiering`; identically zero on memory-mode nodes
/// (no table exists) and joins the S03 zero-assert set.
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct DiskAdmissionTotals {
    /// Namespaces currently refusing (budget or device leg).
    pub full_namespaces: u64,
    /// Typed `DISKFULL` refusals issued (sum).
    pub refusals: u64,
    /// `nothing_compactable`-under-pressure rounds (sum) — the "full of
    /// live data" operator alarm.
    pub compact_idle_pressure: u64,
    /// `disk_used` at each table's last admission recompute (sum) — the
    /// enforced snapshots, not a live `statvfs`.
    pub used_bytes: u64,
    /// Bytes of emptied tier files that a landing, and then their unlink,
    /// gives back (sum).
    pub waiting_bytes: u64,
}

/// A deterministic, layout-independent summary of live logical state
/// (M2-S13). Two keyspaces holding the same entries under the same
/// injected clock compare equal, however they were built.
#[derive(Copy, Clone, Default, PartialEq, Eq, Debug)]
pub struct StateDigest {
    /// Live (non-expired) entries covered.
    pub entries: u64,
    /// Commutative fold of per-entry hashes.
    pub digest: u64,
}

/// Distinguishes named-namespace store tags from default-db indices in
/// the digest (named ids and db indices share small integers).
const NAMED_TAG: u64 = 1 << 32;

const DIGEST_SEED: u64 = 0xD16E_57A7_E5EE_D001;

/// Fold one store's live entries into the digest. Per entry the fields
/// chain (each hash seeds the next, binding key↔value↔expiry↔store), and
/// entries combine by wrapping addition — a multiset hash, insensitive to
/// walk order.
fn fold_store(acc: &mut StateDigest, store: &CellStore, tag: u64, now: Nanos) {
    let mut cursor = 0u64;
    loop {
        cursor = store.digest_checkpoint_images(cursor, 1024, now, |key, image, expire_at_ms| {
            let hk = hash64(key, DIGEST_SEED ^ tag);
            let hv = match image {
                CheckpointImage::String(value) => hash64(value, hk),
                #[cfg(feature = "doc")]
                CheckpointImage::JsonDoc { lineage, version, idoc } => {
                    let version = version.to_le_bytes();
                    let lineage = lineage.get().to_le_bytes();
                    hash64(&version, hash64(&lineage, hash64(idoc, hk ^ 0xD0C0_F011_D0C0_F011)))
                }
            };
            let mut exp = [0u8; 9];
            if let Some(ms) = expire_at_ms {
                exp[0] = 1;
                exp[1..].copy_from_slice(&ms.to_le_bytes());
            }
            acc.digest = acc.digest.wrapping_add(hash64(&exp, hv));
            acc.entries += 1;
        });
        if cursor == 0 {
            break;
        }
    }
}

/// What [`Keyspace::apply_record`] answers for one record (ADR-0174
/// A1.5): three outcomes, one enum. A walker over a frame or a section
/// moves past the record only on a consumed answer, with its
/// [`ConsumedRecord`] token; `NeedsRoom` carries none.
#[must_use = "a record that needs room was not applied"]
#[derive(Debug)]
pub enum Replayed {
    /// The record was applied or skipped.
    Consumed(ConsumedRecord),
    /// As `Consumed`, after priced boot work: a tiered `DEL` that read the
    /// cold slots this boot demoted, which its walker charges and asks its
    /// budget after.
    ConsumedPriced(ConsumedRecord),
    /// The record needs room in this namespace's window and changed
    /// nothing; its machine's demote step makes the room.
    NeedsRoom(NsId),
}

pub use advance::ConsumedRecord;

/// What the replay arms answer before the token is made.
enum ApplyAnswer {
    Consumed(ReplayOutcome),
    ConsumedPriced(ReplayOutcome),
    NeedsRoom(NsId),
}

/// The answer of a tiered record the table took, priced where it did boot
/// I/O of its own: its walk asks its budget before the next.
fn applied(io: BootIo) -> ApplyAnswer {
    match io {
        BootIo::None => ApplyAnswer::Consumed(ReplayOutcome::Applied),
        BootIo::Done => ApplyAnswer::ConsumedPriced(ReplayOutcome::Applied),
    }
}

/// The advance token, made in one place: [`answer`](advance::answer), which
/// [`Keyspace::apply_record`] alone calls on its arms' answer, so a token
/// exists only for a record `apply_record` consumed.
mod advance {
    use super::{ApplyAnswer, ReplayOutcome, Replayed};

    /// The proof that `apply_record` consumed a record: what a walker
    /// spends to move its cursor past it. Not `Clone`; its field is
    /// private to this module, whose one maker is [`answer`].
    #[must_use = "a consumed record's token moves the walker past it"]
    #[derive(Debug, PartialEq, Eq)]
    pub struct ConsumedRecord {
        outcome: ReplayOutcome,
    }

    impl ConsumedRecord {
        /// What the record did, for the walker's counters.
        #[must_use]
        pub fn outcome(&self) -> ReplayOutcome {
            self.outcome
        }
    }

    /// The answer of `apply_record`, the token's one maker.
    pub(super) fn answer(answer: ApplyAnswer) -> Replayed {
        match answer {
            ApplyAnswer::Consumed(outcome) => Replayed::Consumed(ConsumedRecord { outcome }),
            ApplyAnswer::ConsumedPriced(outcome) => {
                Replayed::ConsumedPriced(ConsumedRecord { outcome })
            }
            ApplyAnswer::NeedsRoom(ns) => Replayed::NeedsRoom(ns),
        }
    }
}

/// The store tier's driver of one record (ADR-0174 A1): presents `rec`
/// and, while it answers `NeedsRoom`, runs its namespace's demote step at
/// `budget_bytes` a call until the step answers `Room`, then presents it
/// again; it returns what the consumed answer says. Store-tier tests,
/// benches and the simulator replay through it and keep no loop of their
/// own; the recovery driver of `inf-server` is the other loop, which adds
/// the step budget, the cursor and the yield. Every decision is below
/// both: `apply_record`, the demote step, the room-ask count.
///
/// # Errors
/// `apply_record`'s and the demote step's, the namespace named; a record
/// waiting for room with no machine to make it is `RoomMoved`.
pub fn drive_record<S: ReplaySpill>(
    ks: &mut Keyspace,
    rec: &LogRecordView<'_>,
    now: Nanos,
    anchor: WallAnchor,
    spill: &mut S,
    budget_bytes: u64,
) -> Result<ReplayOutcome, ReplayError> {
    // A record that does not wait for room, nearly every one, is presented
    // once with no loop around it: the loop form hoisted the presentation's
    // invariants into every call (more instructions a record on the image
    // replay bench), and the loop is the cold rest.
    match ks.apply_record(rec, now, anchor, spill)? {
        Replayed::Consumed(token) | Replayed::ConsumedPriced(token) => Ok(token.outcome()),
        Replayed::NeedsRoom(ns) => drive_room(ks, rec, now, anchor, spill, budget_bytes, ns),
    }
}

/// [`drive_record`] once its record answered `NeedsRoom` in `ns`: the
/// demote step until it answers `Room`, then the record again.
#[cold]
#[inline(never)]
fn drive_room<S: ReplaySpill>(
    ks: &mut Keyspace,
    rec: &LogRecordView<'_>,
    now: Nanos,
    anchor: WallAnchor,
    spill: &mut S,
    budget_bytes: u64,
    mut ns: NsId,
) -> Result<ReplayOutcome, ReplayError> {
    // Bound: a presentation that needs room makes one room ask more, and a
    // record makes at most four (ADR-0174 D2 rule 1); each demote step call
    // walks a record at least, or completes.
    loop {
        let (Some(machine), Some(table)) = (spill.replay_mut(ns), ks.tiered_store_mut(ns)) else {
            let refusal =
                ReplayRefusal::RoomMoved { why: "a record waits for room with no machine" };
            return Err(ReplayError::Replay { ns, refusal });
        };
        let refused = |refusal| ReplayError::Replay { ns, refusal };
        while machine.demote_step(table, budget_bytes).map_err(refused)? == DemoteProgress::More {}
        ns = match ks.apply_record(rec, now, anchor, spill)? {
            Replayed::Consumed(token) | Replayed::ConsumedPriced(token) => {
                return Ok(token.outcome());
            }
            Replayed::NeedsRoom(ns) => ns,
        };
    }
}

/// What [`Keyspace::apply_record`] did with one record.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ReplayOutcome {
    Applied,
    /// The record names an id the catalog doesn't know — a dropped
    /// namespace (its tombstone explains it — ADR-0100 D6) or, after
    /// ADR-0103, a foreign log: a namespace is never servable before its
    /// definition is durable, so the created-but-unpersisted case is
    /// unreachable. Skipped and counted by the caller, which tells the
    /// two apart by the id.
    SkippedUnknownNs(NsId),
    /// A record type M2 never emits (`NsOp`) — reserved, skipped.
    SkippedReserved,
    /// A checkpoint-begin marker (M2-S10): expected in every log with
    /// checkpoints, counted separately from foreign skips.
    SkippedMarker,
    /// The checkpoint's image already includes this delta (R1).
    SkippedDocDeltaStale,
    /// The delta names a version behind a document that a tail record wrote,
    /// or that a later life wrote behind its checkpoint: no image holds it,
    /// so an acknowledged write is lost here (ADR-0043 A1.4). The keyspace's
    /// [`ReplayFindings`] counts it and names its key.
    DroppedDocDelta,
    /// The fuzzy walker captured the later delete/expiry (R2).
    SkippedDocDeltaMissing,
}

/// Replay failures are durability-input failures, never client command
/// errors. Recovery maps every variant to fail-stop `InvalidData`.
#[derive(Debug)]
pub enum ReplayError {
    Store(OpError),
    /// A tiered namespace's typed boot refusal (ADR-0174 D1), naming the
    /// namespace: the window's refusal is never one — it is a `Room` the
    /// entry answers with a demote step.
    Replay {
        ns: NsId,
        refusal: ReplayRefusal,
    },
    /// Displacement-marker stream violation (ADR-0057 D4 pairing /
    /// ADR-0059 D9 bound) — corrupt or truncated tiered replay input.
    Displacement(&'static str),
    DocumentUnsupported,
    #[cfg(feature = "doc")]
    InvalidDocument(inf_doc::DocError),
    #[cfg(feature = "doc")]
    InvalidPathProgram(inf_doc::PathError),
    #[cfg(feature = "doc")]
    InvalidDelta(inf_doc::DeltaDecodeError),
    #[cfg(feature = "doc")]
    InvalidMutation(inf_doc::ApplyError),
    CorruptDocument(&'static str),
}

/// The lend of namespace `ns`: a numbered database below the first named id.
fn lent_of(ns: NsId) -> Lent {
    if ns.0 < FIRST_NAMED_NS_ID { Lent::Db(ns.0 as usize) } else { Lent::Named(ns) }
}

/// The retained account's harness forwarders:
/// the cell's hold table with the keyspace's fold of its death counters.
#[cfg(feature = "test-support")]
impl Keyspace {
    /// `evicted_keys`, and `expired_lazy` + `expired_active` (which counts
    /// the sweep's reaps): the counters the cause register moves with.
    fn retained_counts(&self) -> (u64, u64) {
        let stats = self.stats();
        (stats.evicted_keys, stats.expired_lazy + stats.expired_active)
    }

    /// Arms the cell's effect log at `bound` effects a step.
    pub fn arm_retained(&mut self, bound: usize) {
        self.holds.arm_retained(bound);
    }

    /// The step's drain: `seen` hears the batch and the read when the
    /// batch holds an effect, or `always`.
    pub fn drain_retained(
        &mut self,
        now_ms: u64,
        always: bool,
        seen: impl FnOnce(&[crate::RetainedEffect], &crate::RetainedRead),
    ) {
        let counts = self.retained_counts();
        self.holds.drain_retained(now_ms, counts, always, seen);
    }

    /// The account read between iterations.
    pub fn retained_read(&mut self, now_ms: u64) -> crate::RetainedRead {
        let counts = self.retained_counts();
        self.holds.retained_read(now_ms, counts).clone()
    }

    /// Whether the account has a Queued version: a release turn's drain
    /// is handed even empty then (ADR-0229 A2 rule 4).
    #[must_use]
    pub fn retained_queued(&self) -> bool {
        self.holds.retained_queued()
    }

    /// The test's retained cap, on an empty account.
    pub fn set_retained_cap_for_sim(&mut self, bytes: u64) {
        self.holds.set_retained_cap_for_sim(bytes);
    }

    /// The test's MAINTAIN turn count, on an empty account.
    pub fn set_reply_turn_for_sim(&mut self, versions: u64) {
        self.holds.set_reply_turn_for_sim(versions);
    }

    /// The keyed hash a death entry's `Retired` carries for `key` of
    /// database `db`: `None` where the store is not materialized.
    #[must_use]
    pub fn key_hash_for_sim(&self, db: usize, key: &[u8]) -> Option<u64> {
        self.db(db).map(|store| store.hash_key(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::IndexCatalog;
    use crate::store::{SetExpire, SetOptions, StoreConfig};
    use crate::tiered::replay::NoSpill;

    fn now() -> Nanos {
        Nanos(1_000_000)
    }

    #[test]
    fn dbs_materialize_lazily_and_isolate() {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(ks.dbs().count(), 1, "db0 eager, others lazy");
        ks.db_mut(3).set(b"k", b"three", SetOptions::default(), now()).expect("set");
        ks.db_mut(0).set(b"k", b"zero", SetOptions::default(), now()).expect("set");
        assert_eq!(ks.db_mut(3).get(b"k", now()), Some(&b"three"[..]));
        assert_eq!(ks.db_mut(0).get(b"k", now()), Some(&b"zero"[..]));
        assert_eq!(ks.db_mut(5).get(b"k", now()), None, "fresh db is empty");
        assert_eq!(ks.dbs().count(), 3);
    }

    /// A store hashes a key under its own secret on every way in (ADR-0232): what a write placed is
    /// found by a caller's hash of that secret, replaced by one, and ended by the name alone.
    #[test]
    fn a_store_of_another_secret_finds_what_it_wrote() {
        let hasher = inf_foundation::KeyHasher::from_keys(1, 2);
        let mut ks = Keyspace::new(
            StoreConfig { hasher, ..StoreConfig::default() },
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut db = ks.db_mut(0);
        db.set(b"k", b"v", SetOptions::default(), now()).expect("set");
        assert_eq!(db.get_str_hashed(hasher.hashed(b"k"), now()), Ok(Some(&b"v"[..])));
        db.set_hashed(hasher.hashed(b"k"), b"w", SetOptions::default(), now()).expect("set");
        assert_eq!(db.len(), 1, "one key, one record");
        assert_eq!(db.get(b"k", now()), Some(&b"w"[..]));
        assert!(db.del(b"k", now()));
        assert_eq!(db.len(), 0);
    }

    #[cfg(debug_assertions)]
    fn keyspace_of_the_default_secret() -> Keyspace {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        Keyspace::new(StoreConfig::default(), &census)
    }

    /// Each entry that takes a key with its hash stops a debug build at a hash
    /// of another secret (ADR-0232): in a release one the key would be missed,
    /// and written a second time.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "a pair of another key or secret")]
    fn a_read_by_a_hash_of_another_secret_stops_a_debug_build() {
        let pair = inf_foundation::KeyHasher::from_keys(1, 2).hashed(b"k");
        let _ = keyspace_of_the_default_secret().db_mut(0).get_str_hashed(pair, now());
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "a pair of another key or secret")]
    fn a_write_by_a_hash_of_another_secret_stops_a_debug_build() {
        let pair = inf_foundation::KeyHasher::from_keys(1, 2).hashed(b"k");
        let mut ks = keyspace_of_the_default_secret();
        let _ = ks.db_mut(0).set_hashed(pair, b"v", SetOptions::default(), now());
    }

    #[test]
    fn flush_scopes_per_db_and_flush_all_clears() {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        ks.db_mut(0).set(b"a", b"1", SetOptions::default(), now()).expect("set");
        ks.db_mut(1).set(b"a", b"2", SetOptions::default(), now()).expect("set");
        ks.flush_ns(NsId(1), now());
        assert_eq!(ks.db_mut(0).len(), 1, "FLUSHDB on db1 must not touch db0");
        assert_eq!(ks.db_mut(1).len(), 0);
        ks.flush_all(now());
        assert_eq!(ks.db_mut(0).len(), 0);
    }

    #[test]
    fn report_reconciles_with_per_db_sums() {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        for db in [0usize, 2, 7] {
            for i in 0..50 {
                let key = format!("k:{i}");
                ks.db_mut(db).set(key.as_bytes(), b"v", SetOptions::default(), now()).expect("set");
            }
        }
        let total = ks.report();
        let by_hand: u64 = ks.dbs().map(|(_, s)| s.report().records_live_bytes).sum();
        assert_eq!(total.records_live_bytes, by_hand);
        assert_eq!(total.live_records, 150);
        let used_by_hand: u64 = ks.dbs().map(|(_, s)| s.used_bytes()).sum();
        assert_eq!(ks.used_bytes(), used_by_hand);
    }

    #[test]
    fn noeviction_returns_oom_and_del_recovers() {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        for i in 0..100 {
            let key = format!("fill:{i}");
            ks.db_mut(0)
                .set(key.as_bytes(), &[0u8; 256], SetOptions::default(), now())
                .expect("set");
        }
        let used = ks.used_bytes();
        ks.set_pressure(PressureConfig {
            limit_bytes: used - 1,
            policy: EvictionPolicy::NoEviction,
            samples: 5,
        });
        assert!(ks.over_limit());
        assert_eq!(ks.free_for_write(now()), Err(OpError::OutOfMemory));
        // Freeing memory clears pressure without eviction.
        for i in 0..100 {
            let key = format!("fill:{i}");
            ks.db_mut(0).del(key.as_bytes(), now());
        }
        ks.refresh_pressure();
        assert!(!ks.over_limit());
        assert_eq!(ks.free_for_write(now()), Ok(()));
    }

    #[test]
    fn allkeys_eviction_frees_below_limit() {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        for i in 0..500 {
            let key = format!("fill:{i}");
            ks.db_mut(0)
                .set(key.as_bytes(), &[0u8; 200], SetOptions::default(), now())
                .expect("set");
        }
        let limit = ks.used_bytes() * 3 / 4;
        ks.set_pressure(PressureConfig {
            limit_bytes: limit,
            policy: EvictionPolicy::AllKeysRandom,
            samples: 5,
        });
        assert!(ks.over_limit());
        assert_eq!(ks.free_for_write(now()), Ok(()), "eviction must clear pressure");
        assert!(ks.used_bytes() <= limit, "used {} > limit {limit}", ks.used_bytes());
        assert!(ks.stats().evicted_keys > 0);
    }

    #[test]
    fn volatile_policy_with_no_ttl_keys_is_an_honest_oom() {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        for i in 0..200 {
            let key = format!("fill:{i}");
            ks.db_mut(0)
                .set(key.as_bytes(), &[0u8; 200], SetOptions::default(), now())
                .expect("set");
        }
        ks.set_pressure(PressureConfig {
            limit_bytes: ks.used_bytes() / 2,
            policy: EvictionPolicy::VolatileLru,
            samples: 5,
        });
        assert_eq!(
            ks.free_for_write(now()),
            Err(OpError::OutOfMemory),
            "nothing volatile ⇒ OOM, never an allkeys fallback"
        );
        assert_eq!(ks.stats().evicted_keys, 0, "non-volatile records must survive");
    }

    #[test]
    fn maintain_tick_drives_to_low_watermark_after_config_shrink() {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        for i in 0..500 {
            let key = format!("fill:{i}");
            ks.db_mut(0)
                .set(key.as_bytes(), &[0u8; 200], SetOptions::default(), now())
                .expect("set");
        }
        let limit = ks.used_bytes() / 2;
        ks.set_pressure(PressureConfig {
            limit_bytes: limit,
            policy: EvictionPolicy::AllKeysLru,
            samples: 5,
        });
        // No writes arrive; MAINTAIN alone must surface the new budget.
        let mut slices = 0;
        while ks.over_limit() && slices < 1_000 {
            ks.evict_tick(
                now(),
                EvictBudget::default(),
                &mut TrimAllowance::tick(),
                &mut DeathRun::new(),
            );
            slices += 1;
        }
        assert!(ks.used_bytes() <= limit, "maintain must reach the budget");
        assert!(
            ks.used_bytes() <= limit - limit / 16 + 256,
            "and settle near the low watermark (hysteresis)"
        );
    }

    // ---- M2-S08: named stores, catalog, replay ----

    fn durable_spec(id: u32, name: &[u8]) -> NsSpec {
        NsSpec {
            id: NsId(id),
            name: name.to_vec(),
            mode: NsMode::Durable,
            fsync: Some(FsyncClass::Always),
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: None,
        }
    }

    #[test]
    fn named_stores_are_isolated_and_dropped_with_their_namespace() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let now = Nanos(1);
        ks.ns_create(durable_spec(16, b"ledger"), &census).expect("create");
        ks.db_mut(0).set(b"k", b"db0", SetOptions::default(), now).expect("set db0");
        ks.ns_store_mut(NsId(16))
            .expect("registered")
            .set(b"k", b"ledger", SetOptions::default(), now)
            .expect("set named");
        assert_eq!(ks.db_mut(0).get(b"k", now), Some(&b"db0"[..]));
        assert_eq!(ks.ns_store_mut(NsId(16)).expect("live").get(b"k", now), Some(&b"ledger"[..]));
        assert_eq!(ks.ns_fsync_class(NsId(16)), Some(FsyncClass::Always));
        assert_eq!(ks.ns_fsync_class(NsId(0)), None, "defaults are memory");
        ks.ns_drop_uncataloged(b"ledger").expect("drop");
        assert!(ks.ns_store_mut(NsId(16)).is_none(), "dropped ids resolve to no store");
    }

    /// A namespace's reply account is read without materializing its store:
    /// a tiered namespace keeps none, a plain one gets none from the read,
    /// a materialized store's account is its own, and an unregistered id has
    /// none.
    #[cfg(feature = "doc")]
    #[test]
    fn a_namespaces_reply_limit_is_read_without_making_its_store() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let cfg = StoreConfig { doc_max_reply_bytes: 64, ..StoreConfig::default() };
        let mut ks = Keyspace::new(
            cfg,
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        ks.ns_create(durable_spec(16, b"ledger"), &census).expect("create");
        ks.ns_create(
            NsSpec {
                fsync: Some(FsyncClass::Everysec),
                tier: Some(crate::ns::TierSpec::for_budget(64 << 20)),
                ..durable_spec(17, b"cold")
            },
            &census,
        )
        .expect("tiered create");
        let configured = CellStore::new(cfg, &mut InstanceIssuer::new()).doc_reply_limit();
        assert!(configured.admits(64).is_ok(), "the configured budget");
        assert!(configured.admits(65).is_err(), "the configured budget");
        assert_eq!(ks.ns_doc_reply_limit(NsId(17)), Some(configured), "tiered");
        assert!(ks.ns_store(NsId(17)).is_none(), "a tiered namespace keeps no store");
        assert_eq!(ks.ns_doc_reply_limit(NsId(16)), Some(configured), "plain, unmaterialized");
        assert!(ks.ns_store(NsId(16)).is_none(), "the read makes no store");
        ks.ns_store_mut(NsId(16)).expect("registered");
        assert_eq!(ks.ns_doc_reply_limit(NsId(16)), Some(configured), "the store's own");
        assert_eq!(ks.ns_doc_reply_limit(NsId(99)), None, "an unregistered id");
    }

    #[test]
    fn catalog_seed_and_export_round_trip() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        ks.ns_create(durable_spec(16, b"ledger"), &census).expect("create");
        let cat = ks.export_catalog(17).with_index(IndexCatalog::default());
        let mut fresh = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        fresh.seed_catalog(&cat, &census).expect("seed");
        assert_eq!(fresh.export_catalog(17).entries, cat.entries);
        assert!(fresh.ns_store_mut(NsId(16)).is_some());
    }

    /// ADR-0238 D5.3: the catalog epoch moves at a namespace's create and
    /// drop with no index on it, and a seed lifts it past every value it
    /// held though the registry's half restarts at 0. Oracle: the epoch
    /// read before each event, never equal after it.
    #[test]
    fn catalog_epoch_moves_at_namespace_ddl_and_past_a_seed() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(StoreConfig::default(), &census);
        let start = ks.catalog_epoch();
        ks.ns_create(durable_spec(16, b"ledger"), &census).expect("create");
        let created = ks.catalog_epoch();
        assert_ne!(created, start, "a create moves the epoch");
        ks.ns_drop_uncataloged(b"ledger").expect("drop");
        let dropped = ks.catalog_epoch();
        assert_ne!(dropped, created, "a drop with no index moves the epoch");
        ks.ns_create(durable_spec(17, b"ledger"), &census).expect("recreate");
        let held = ks.catalog_epoch();
        assert!(held > dropped, "the epoch only moves up");
        assert_eq!(ks.ns_create(durable_spec(17, b"ledger"), &census), Err(NsError::Exists));
        assert_eq!(ks.catalog_epoch(), held, "a refused create moves nothing");
        let cat = ks.export_catalog(18).with_index(IndexCatalog::default());
        ks.seed_catalog(&cat, &census).expect("seed");
        assert!(ks.catalog_epoch() > held, "a seed passes every value the epoch held");
    }

    /// ADR-0189 D4: the node's keyspace answers the uncataloged family
    /// with `Cataloged` and drops only with a receipt, which removes the
    /// namespace and then finds it absent; a model's keyspace answers the
    /// receipt mutator with `Uncataloged`. Every refusal changes nothing.
    #[test]
    fn a_cataloged_keyspace_drops_only_with_a_receipt() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut model = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        model.ns_create(durable_spec(16, b"ledger"), &census).expect("create");
        let cat = model.export_catalog(17).with_index(IndexCatalog::default());
        let mut node = Keyspace::cataloged(StoreConfig::default(), &cat, None, &census)
            .expect("the boot seed");
        assert_eq!(node.export_catalog(17).entries, cat.entries, "seeded from the boot catalog");
        assert_eq!(node.seed_catalog(&cat, &census), Err(NsError::Cataloged));
        assert_eq!(node.ns_drop_uncataloged(b"ledger"), Err(NsError::Cataloged));
        assert!(node.ns_get(b"ledger").is_some(), "a refused mutator changed nothing");
        let (mut epochs, word) = crate::ns::ddl::CatalogEpochs::new();
        let taken = epochs.take();
        let published = inf_foundation::grants::GrantDirectory::new(
            inf_foundation::grants::DirectoryPayload::try_new().expect("a directory"),
        )
        .1
        .publish();
        epochs.answer(taken, None, crate::ns::ddl::DdlVerdict::Accepted, published);
        let receipt = DropPersisted::from_leg(NsId(16), 1, &word).expect("the word covers it");
        assert_eq!(model.ns_drop(&receipt), Err(NsError::Uncataloged));
        assert!(model.ns_get(b"ledger").is_some(), "a refused mutator changed nothing");
        match node.ns_drop(&receipt) {
            Ok(DropApplied::Removed(spec)) => assert_eq!(spec.name, b"ledger".to_vec()),
            other => panic!("the receipt's namespace is removed: {other:?}"),
        }
        assert!(node.ns_store_mut(NsId(16)).is_none(), "its store went with it");
        assert_eq!(node.ns_drop(&receipt), Ok(DropApplied::Absent), "a second apply finds none");
    }

    // ---- M4.5-S03 (ADR-0216 D10–D12): index registry + catalog + accounting ----

    #[cfg(feature = "doc")]
    fn idx_spec(id: u32, generation: u64, ns: u32, name: &[u8], state: IndexState) -> IndexSpec {
        IndexSpec {
            id: IndexId(id),
            generation,
            ns: NsId(ns),
            name: name.to_vec(),
            program: inf_doc::path::compile(b"$.price").expect("valid path").as_bytes().to_vec(),
            key_type: crate::IndexKeyType::F64,
            state,
        }
    }

    /// The DDL gates: tiered namespaces refuse (ADR-0072 D8a), unknown
    /// named targets refuse, default dbs and plain namespaces accept,
    /// and a fenced-out path refuses through the shared gauntlet.
    #[cfg(feature = "doc")]
    #[test]
    fn idx_create_gates_by_namespace_mode() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        ks.ns_create(durable_spec(16, b"ledger"), &census).expect("create");
        ks.ns_create(
            NsSpec {
                fsync: Some(FsyncClass::Everysec),
                tier: Some(crate::ns::TierSpec::for_budget(64 << 20)),
                ..durable_spec(17, b"cold")
            },
            &census,
        )
        .expect("tiered create");
        ks.idx_create(idx_spec(1, 1, 0, b"on-db0", IndexState::Declared)).expect("default db");
        ks.idx_create(idx_spec(2, 2, 16, b"on-ledger", IndexState::Declared)).expect("named ns");
        assert_eq!(
            ks.idx_create(idx_spec(3, 3, 17, b"on-cold", IndexState::Declared)),
            Err(IndexError::TierRefusesIndexes)
        );
        assert_eq!(
            ks.idx_create(idx_spec(3, 3, 99, b"nowhere", IndexState::Declared)),
            Err(IndexError::UnknownNamespace(99))
        );
        let fenced = IndexSpec {
            program: inf_doc::path::compile(b"$..a").expect("valid path").as_bytes().to_vec(),
            ..idx_spec(3, 3, 16, b"fenced", IndexState::Declared)
        };
        assert!(matches!(ks.idx_create(fenced), Err(IndexError::InvalidProgram(_))));
        assert!(ks.ns_has_indexes(NsId(0)));
        assert!(ks.ns_has_indexes(NsId(16)));
        assert!(!ks.ns_has_indexes(NsId(17)));
    }

    /// The ADR-0216 D8 restart semantics: `dropping` resumes its drop
    /// (gone after seed, gone from the next export); every other state
    /// survives with id/generation intact and regresses to
    /// `backfilling`, with the pre-crash-`ready` hint retained for S06.
    /// Driving the rebuild to completion returns the pre-crash-ready
    /// index to `ready` — the AC's end state.
    #[cfg(feature = "doc")]
    #[test]
    fn catalog_restart_maps_index_states_per_d4() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        ks.ns_create(durable_spec(16, b"ledger"), &census).expect("create");
        ks.idx_create(idx_spec(1, 10, 16, b"was-ready", IndexState::Declared)).expect("create");
        ks.idx_create(idx_spec(2, 11, 16, b"mid-backfill", IndexState::Declared)).expect("create");
        ks.idx_create(idx_spec(3, 12, 16, b"mid-drop", IndexState::Declared)).expect("create");
        let reg = ks.idx_registry_mut();
        reg.set_catalog_state(IndexId(1), IndexState::Backfilling).expect("edge");
        reg.set_catalog_state(IndexId(1), IndexState::Ready).expect("edge");
        reg.set_catalog_state(IndexId(2), IndexState::Backfilling).expect("edge");
        reg.set_catalog_state(IndexId(3), IndexState::Dropping).expect("edge");
        let entries = ks.idx_registry().iter().cloned().collect();
        let index = IndexCatalog { next_id: 4, next_generation: 13, entries };
        let cat = ks.export_catalog(17).with_index(index);

        let mut fresh = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        fresh.seed_catalog(&cat, &census).expect("seed");
        let reg = fresh.idx_registry();
        // The dropping entry resumed its drop: not seeded.
        assert!(reg.get_by_id(IndexId(3)).is_none());
        // Survivors regress to backfilling, generations un-bumped
        // (ADR-0073 D5.1 — a boot bump would stale every sidecar).
        let ready = reg.get_by_id(IndexId(1)).expect("survives");
        assert_eq!(ready.state, IndexState::Backfilling);
        assert_eq!(ready.generation, 10);
        assert_eq!(reg.was_ready(IndexId(1)), Some(true), "the S06 sidecar hint");
        let mid = reg.get_by_id(IndexId(2)).expect("survives");
        assert_eq!(mid.state, IndexState::Backfilling);
        assert_eq!(reg.was_ready(IndexId(2)), Some(false));
        // Planning refuses both until rebuild completes...
        assert!(fresh.idx_registry().validate_binding(NsId(16), IndexId(1), 10).is_err());
        // ...and no cell seeds the dropped entry.
        assert!(reg.get_by_id(IndexId(3)).is_none());
        // Rebuild completion returns the pre-crash-ready index to ready.
        fresh.idx_registry_mut().set_catalog_state(IndexId(1), IndexState::Ready).expect("edge");
        fresh.idx_registry().validate_binding(NsId(16), IndexId(1), 10).expect("ready again");
    }

    /// ADR-0216 D12 (the ADR-0072 D8c decision): `idx_tree_bytes` counts
    /// toward the namespace's `MAXMEMORY` used bytes — index growth
    /// tightens the document budget, and the OOM verdict is honest when
    /// nothing evictable remains below `share − idx`.
    #[cfg(feature = "doc")]
    #[test]
    fn idx_tree_bytes_count_toward_the_namespace_budget() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        ks.ns_create(
            NsSpec {
                id: NsId(16),
                name: b"cache".to_vec(),
                mode: NsMode::Memory,
                fsync: None,
                policy: Some(EvictionPolicy::AllKeysRandom),
                maxmemory: None,
                tier: None,
                path_entries_max: None,
            },
            &census,
        )
        .expect("create");
        ks.idx_create(idx_spec(1, 1, 16, b"by-price", IndexState::Declared)).expect("create");
        // Fill documents-side bytes, then set the budget just above the
        // store's own usage — without index bytes the flag stays clear.
        for i in 0..64u64 {
            let key = format!("k{i}");
            ks.ns_store_mut(NsId(16))
                .expect("store")
                .set(key.as_bytes(), &[0u8; 128], SetOptions::default(), now())
                .expect("set");
        }
        let store_used = ks.ns_store(NsId(16)).expect("store").used_bytes();
        ks.ns_set_memory(b"cache", Some(EvictionPolicy::AllKeysRandom), Some(store_used + 4096))
            .expect("budget");
        assert!(!ks.ns_over_limit(NsId(16)), "no index bytes yet — under budget");
        // Grow the tree past the headroom; the flag must flip on the
        // combined comparison and the report must attribute the bytes.
        for i in 0..4096u64 {
            let pk_ref = crate::ordered::PkRef::from_key_hash(i);
            let inserted = ks.idx_tree_insert(NsId(16), IndexId(1), &i.to_be_bytes(), pk_ref);
            assert_eq!(inserted, Some(Ok(true)));
        }
        ks.refresh_pressure();
        assert!(ks.ns_over_limit(NsId(16)), "index growth tightens the namespace budget");
        let report = ks.report();
        assert!(report.idx_tree_bytes > 4096, "trees attribute (L5)");
        assert!(report.idx_slack_bytes < report.idx_tree_bytes);
        assert!(ks.used_bytes() >= store_used + report.idx_tree_bytes);
        // Dropping the index returns the namespace under budget.
        ks.idx_drop_finish(IndexId(1)).expect("drop");
        assert!(!ks.ns_over_limit(NsId(16)), "drop returns the budget");
        assert_eq!(ks.report().idx_tree_bytes, 0);
    }

    /// A namespace drop takes its declarations with it; the ids stay
    /// retired and the flags recompute.
    #[cfg(feature = "doc")]
    #[test]
    fn ns_drop_removes_its_index_declarations() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        ks.ns_create(durable_spec(16, b"ledger"), &census).expect("create");
        ks.idx_create(idx_spec(1, 1, 16, b"by-price", IndexState::Declared)).expect("create");
        assert!(ks.ns_has_indexes(NsId(16)));
        ks.ns_drop_uncataloged(b"ledger").expect("drop");
        assert!(!ks.ns_has_indexes(NsId(16)));
        assert!(ks.idx_registry().get_by_id(IndexId(1)).is_none());
    }

    /// M4-S27 (ADR-0068): a memory namespace's persisted pressure knobs
    /// survive the catalog round trip **as enforcement**, not display —
    /// the reseeded store materializes with the explicit policy and its
    /// own budget gate armed.
    #[test]
    fn catalog_round_trip_preserves_memory_pressure_enforcement() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let spec = NsSpec {
            id: NsId(16),
            name: b"cache".to_vec(),
            mode: NsMode::Memory,
            fsync: None,
            policy: Some(crate::EvictionPolicy::AllKeysRandom),
            maxmemory: Some(1 << 20),
            tier: None,
            path_entries_max: None,
        };
        ks.ns_create(spec, &census).expect("create");
        let cat = ks.export_catalog(17).with_index(IndexCatalog::default());
        let mut fresh = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        fresh.seed_catalog(&cat, &census).expect("seed");
        let store = fresh.ns_store_mut(NsId(16)).expect("live");
        assert_eq!(store.eviction_policy(), crate::EvictionPolicy::AllKeysRandom);
        assert!(
            fresh.ns_free_for_write(NsId(16), now()).is_some(),
            "the per-namespace budget gate must be armed from the catalog"
        );
        // An inheriting store without a budget answers through the global
        // gate instead.
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        ks.ns_create(
            NsSpec {
                id: NsId(16),
                name: b"plain".to_vec(),
                mode: NsMode::Memory,
                fsync: None,
                policy: None,
                maxmemory: None,
                tier: None,
                path_entries_max: None,
            },
            &census,
        )
        .expect("create");
        assert!(ks.ns_free_for_write(NsId(16), now()).is_none());
    }

    /// ADR-0068 D1: `MAXMEMORY` on a tiered spec refuses typed — one
    /// budget authority per namespace (`MEM-BUDGET` owns tiered memory).
    #[test]
    fn tiered_spec_with_maxmemory_is_refused() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let spec = NsSpec {
            maxmemory: Some(1 << 20),
            tier: Some(crate::TierSpec::for_budget(64 << 20)),
            ..durable_spec(16, b"hot")
        };
        assert_eq!(ks.ns_create(spec, &census), Err(NsError::MaxmemoryNotAllowedTiered));
        assert_eq!(ks.ns_iter().count(), 0, "refusal mutates nothing");
    }

    /// ADR-0068 D3 scope pins: the memory hot-reload path refuses durable
    /// and tiered namespaces typed and applies to memory namespaces —
    /// including the already-materialized store's policy and budget.
    #[test]
    fn ns_set_memory_scopes_and_applies_hot() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        ks.ns_create(durable_spec(16, b"ledger"), &census).expect("create");
        ks.ns_create(
            NsSpec {
                id: NsId(17),
                name: b"cache".to_vec(),
                mode: NsMode::Memory,
                fsync: None,
                policy: None,
                maxmemory: None,
                tier: None,
                path_entries_max: None,
            },
            &census,
        )
        .expect("create");
        assert_eq!(
            ks.ns_set_memory(b"ledger", None, Some(1 << 20)),
            Err(NsError::PressureKeysNotHotDurable)
        );
        assert_eq!(ks.ns_set_memory(b"missing", None, None), Err(NsError::Unknown));
        // Materialize first, then hot-reload: the live store follows.
        let _ = ks.ns_store_mut(NsId(17)).expect("live");
        ks.ns_set_memory(b"cache", Some(crate::EvictionPolicy::AllKeysLru), Some(1 << 20))
            .expect("hot");
        assert_eq!(
            ks.ns_store(NsId(17)).expect("live").eviction_policy(),
            crate::EvictionPolicy::AllKeysLru
        );
        assert!(ks.ns_free_for_write(NsId(17), now()).is_some(), "budget gate armed");
        ks.ns_set_memory(b"cache", None, None).expect("hot");
        assert!(ks.ns_free_for_write(NsId(17), now()).is_none(), "budget gate disarmed");
        assert_eq!(
            ks.ns_store(NsId(17)).expect("live").eviction_policy(),
            EvictionPolicy::NoEviction,
            "policy returns to inheriting the (default noeviction) node policy"
        );
    }

    #[test]
    fn apply_record_is_a_blind_idempotent_upsert() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let now = Nanos::from_millis(10);
        let anchor = WallAnchor { internal_ms: 0, unix_ms: 1_750_000_000_000 };
        ks.ns_create(durable_spec(16, b"ledger"), &census).expect("create");

        let set = LogRecordView::StringPostImage { ns: NsId(16), key: b"k", value: b"v1" };
        for _ in 0..2 {
            // Double apply: replay from an older checkpoint re-covers records.
            assert_eq!(
                drive_record(&mut ks, &set, now, anchor, &mut NoSpill, u64::MAX).expect("apply"),
                ReplayOutcome::Applied
            );
        }
        assert_eq!(ks.ns_store_mut(NsId(16)).expect("live").get(b"k", now), Some(&b"v1"[..]));

        // ExpireAt in the future keeps the key; a past deadline kills it.
        let future_unix = anchor.unix_from_internal(Nanos::from_millis(60_000));
        let exp = LogRecordView::ExpireAt { ns: NsId(16), at_unix_ms: future_unix, key: b"k" };
        assert_eq!(
            drive_record(&mut ks, &exp, now, anchor, &mut NoSpill, u64::MAX).expect("apply"),
            ReplayOutcome::Applied
        );
        assert_eq!(ks.ns_store_mut(NsId(16)).expect("live").get(b"k", now), Some(&b"v1"[..]));
        assert_eq!(
            ks.ns_store_mut(NsId(16)).expect("live").get(b"k", Nanos::from_millis(61_000)),
            None,
            "replayed deadline fires"
        );

        let del = LogRecordView::Delete { ns: NsId(16), key: b"gone" };
        assert_eq!(
            drive_record(&mut ks, &del, now, anchor, &mut NoSpill, u64::MAX).expect("apply"),
            ReplayOutcome::Applied
        );

        // Unknown / reserved ids skip, never error (dropped-ns tolerance).
        let foreign = LogRecordView::StringPostImage { ns: NsId(99), key: b"x", value: b"y" };
        assert_eq!(
            drive_record(&mut ks, &foreign, now, anchor, &mut NoSpill, u64::MAX).expect("apply"),
            ReplayOutcome::SkippedUnknownNs(NsId(99))
        );
        let reserved = LogRecordView::StringPostImage { ns: NsId(3), key: b"x", value: b"y" };
        assert_eq!(
            drive_record(&mut ks, &reserved, now, anchor, &mut NoSpill, u64::MAX).expect("apply"),
            ReplayOutcome::SkippedUnknownNs(NsId(3))
        );
        let nsop = LogRecordView::NsOp { ns: NsId(16), payload: b"reserved" };
        assert_eq!(
            drive_record(&mut ks, &nsop, now, anchor, &mut NoSpill, u64::MAX).expect("apply"),
            ReplayOutcome::SkippedReserved
        );
    }

    #[test]
    fn post_image_reads_without_touching_stats() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let now = Nanos(1);
        ks.ns_create(durable_spec(16, b"ledger"), &census).expect("create");
        let mut store = ks.ns_store_mut(NsId(16)).expect("live");
        store
            .set(
                b"k",
                b"v",
                SetOptions {
                    expire: SetExpire::At(Nanos::from_millis(5_000)),
                    ..SetOptions::default()
                },
                now,
            )
            .expect("set");
        let hits_before = store.stats().keyspace_hits;
        let img = store.post_image(b"k", now).expect("live key");
        assert_eq!(img.value, b"v");
        assert_eq!(img.expire_at_ms, Some(5_000));
        assert_eq!(store.stats().keyspace_hits, hits_before, "no read-stat side effect");
        assert!(
            store.post_image(b"k", Nanos::from_millis(6_000)).is_none(),
            "expired reads absent"
        );
        assert!(store.post_image(b"missing", now).is_none());
    }

    // ---- state digest (M2-S13) ----

    #[test]
    fn digest_is_insertion_order_independent() {
        let now = Nanos(1);
        let mut a = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut b = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        for i in 0..500 {
            let key = format!("k:{i}");
            let val = format!("v:{i}");
            a.db_mut(0).set(key.as_bytes(), val.as_bytes(), SetOptions::default(), now).unwrap();
            let j = 499 - i;
            let key = format!("k:{j}");
            let val = format!("v:{j}");
            b.db_mut(0).set(key.as_bytes(), val.as_bytes(), SetOptions::default(), now).unwrap();
        }
        assert_eq!(a.state_digest(now), b.state_digest(now));
        assert_eq!(a.state_digest(now).entries, 500);
    }

    #[test]
    fn digest_is_layout_independent() {
        // Same final logical state via different histories: overwrites,
        // deletes, and a different db-materialization order.
        let now = Nanos(1);
        let mut a = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        a.db_mut(2).set(b"x", b"seen", SetOptions::default(), now).unwrap();
        a.db_mut(0).set(b"k", b"old", SetOptions::default(), now).unwrap();
        a.db_mut(0).set(b"k", b"final", SetOptions::default(), now).unwrap();
        a.db_mut(0).set(b"dead", b"gone", SetOptions::default(), now).unwrap();
        a.db_mut(0).del(b"dead", now);

        let mut b = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        b.db_mut(0).set(b"k", b"final", SetOptions::default(), now).unwrap();
        b.db_mut(2).set(b"x", b"seen", SetOptions::default(), now).unwrap();
        // A materialized-but-empty db must not perturb the digest.
        let _ = b.db_mut(7);

        assert_eq!(a.state_digest(now), b.state_digest(now));
    }

    #[test]
    fn digest_distinguishes_value_ttl_db_and_namespace() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let now = Nanos(1);
        let base = |value: &[u8], expire: SetExpire, db: usize| {
            let mut ks = Keyspace::new(
                StoreConfig::default(),
                &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
            );
            ks.db_mut(db)
                .set(b"k", value, SetOptions { expire, ..SetOptions::default() }, now)
                .unwrap();
            ks.state_digest(now)
        };
        let reference = base(b"v", SetExpire::Clear, 0);
        assert_ne!(reference, base(b"w", SetExpire::Clear, 0), "value must bind");
        assert_ne!(
            reference,
            base(b"v", SetExpire::At(Nanos::from_millis(5_000)), 0),
            "expiry must bind"
        );
        assert_ne!(reference, base(b"v", SetExpire::Clear, 1), "db identity must bind");

        let mut named = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        named.ns_create(durable_spec(16, b"ledger"), &census).expect("create");
        named.ns_store_mut(NsId(16)).unwrap().set(b"k", b"v", SetOptions::default(), now).unwrap();
        assert_ne!(reference, named.state_digest(now), "namespace identity must bind");
        assert_eq!(named.state_digest(now).entries, 1);
    }

    #[test]
    fn digest_excludes_expired_entries_without_reaping() {
        let now = Nanos(1);
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        ks.db_mut(0).set(b"live", b"v", SetOptions::default(), now).unwrap();
        ks.db_mut(0)
            .set(
                b"dying",
                b"v",
                SetOptions { expire: SetExpire::At(Nanos::from_millis(5)), ..Default::default() },
                now,
            )
            .unwrap();

        let mut only_live = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        only_live.db_mut(0).set(b"live", b"v", SetOptions::default(), now).unwrap();

        let after = Nanos::from_millis(10);
        assert_eq!(ks.state_digest(after), only_live.state_digest(after));
        // Read-only: the digest walk reaped nothing (the record is still
        // physically resident, just logically dead).
        assert_eq!(ks.db_mut(0).len(), 2, "digest must not reap");
        // Before the deadline both entries count.
        assert_eq!(ks.state_digest(now).entries, 2);
    }
}
