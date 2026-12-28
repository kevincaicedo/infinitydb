//! `CellStore` record lifecycle: the store's construction, the record
//! choke points every mutation funnels through, the expiry schedule they
//! drive (ADR-0008 A1), and the eviction policy hooks.
//!
//! The record table and its expiry schedule are one value, a
//! [`RecordIndex`] (I2, I9). Outside this module it derefs to [`Index`]
//! for reads and lends the schedule only as `&ExpirySchedule`; its
//! constructor, both fields and every insert, replace, remove, grow and
//! reset are private here. So a record enters or leaves the table, and a
//! TTL fact moves, only through a function of this module, and no reset
//! replaces the table without its schedule. Each function runs its
//! schedule transition:
//!
//! - [`write_record_carrying`](StoreMut::write_record_carrying) — every
//!   record write; after the write succeeds it compares the replaced
//!   record's deadline with the written one;
//! - `release_record` — every record death, behind `free_record` and
//!   `free_record_uncovered`; it reads the dying record's deadline;
//! - three bypasses, each with its own node half: RENAME's source removal
//!   ([`remove_renamed_source`](StoreMut::remove_renamed_source), which
//!   runs the death transition), the wheel's reap (its node half is the
//!   fire's answer), and the table reset of `FLUSH*` and `reserve_keys`
//!   ([`reset_records`](StoreMut::reset_records), which resets the
//!   schedule with the table).
//!
//! A rewrite that keeps its deadline changes nothing and pays nothing.

use super::StoreMut;
use super::{retained_cause, retained_key};
use core::ops::Deref;

use inf_alloc::Arena;

use super::*;
use crate::death::{DeathCharges, DeathRun};
use crate::index_alias::{AliasWalk, Candidate, alias_view};
#[cfg(feature = "doc")]
use crate::index_maint::{AliasCtx, DeathHook, IdxAdmit};
use crate::instance::{InstanceIssuer, InstanceStamp};
use crate::limits::{EXPIRY_SWEEP_CHUNK_SLOTS, IDX_ALIAS_GROUP_MAX};
use crate::schedule::{ExpirySchedule, Fire, PassEnd, Removal, Survivors, Transition};
use crate::str_read::StrRead;
use crate::wheel::{FireNext, Placement};

/// The record table behind the choke points and the expiry schedule it
/// drives (ADR-0008 A1 I2, I9). It derefs to [`Index`] for reads and has
/// no `DerefMut`; the schedule is lent out only shared. Its constructor
/// and fields are private to this module, so the rest of the `store`
/// tree can neither mutate a record slot or a TTL fact nor replace one
/// half without the other.
pub(crate) struct RecordIndex {
    table: Index,
    schedule: ExpirySchedule,
}

/// A record write's kind as the writer takes it: a value, or a document
/// with the admit its funnel made (ADR-0223 D5). No document is published
/// without one, and the writer marks the admit's keys published once the
/// record is written.
#[derive(Debug)]
pub(crate) enum WriteKind {
    /// A plain string; `raw` as [`RecordKind::String`].
    String { raw: bool },
    /// A string stored out of line.
    StringExtent,
    #[cfg(feature = "doc")]
    JsonDoc(IdxAdmit),
}

impl WriteKind {
    fn record_kind(&self) -> RecordKind {
        match self {
            WriteKind::String { raw } => RecordKind::String { raw: *raw },
            WriteKind::StringExtent => RecordKind::StringExtent,
            #[cfg(feature = "doc")]
            WriteKind::JsonDoc(_) => RecordKind::JsonDoc,
        }
    }
}

/// One record write: the value's bytes, its version and deadline, its kind.
#[derive(Debug)]
pub(crate) struct RecordWrite<'a> {
    pub(crate) value: &'a [u8],
    pub(crate) version: u32,
    /// Absolute deadline on the injected clock, milliseconds.
    pub(crate) expire_at_ms: Option<u64>,
    pub(crate) kind: WriteKind,
}

impl Deref for RecordIndex {
    type Target = Index;

    #[inline]
    fn deref(&self) -> &Index {
        &self.table
    }
}

impl RecordIndex {
    fn new(
        keys: usize,
        start_ms: u64,
        nodes_max: WheelNodesMax,
        stamp: InstanceStamp,
    ) -> RecordIndex {
        RecordIndex {
            table: Index::with_capacity(keys, stamp),
            schedule: ExpirySchedule::new(start_ms, nodes_max),
        }
    }

    /// The expiry schedule, read-only: its census, gauges and cursor.
    #[inline]
    pub(super) fn schedule(&self) -> &ExpirySchedule {
        &self.schedule
    }
}

/// What the wheel's reap borrows from the store while the schedule ticks
/// (the schedule itself is the one field it cannot reach — I3).
struct ReapCtx<'a, 'cell> {
    arena: &'a mut HeldArena,
    /// The cell's half of the lend: a reap retires through it.
    lend: &'a mut CellLend<'cell>,
    store: StoreKey,
    index: &'a mut Index,
    docs: &'a mut DocStore,
    #[cfg(feature = "doc")]
    idx: &'a mut crate::index_maint::CellIndexes,
    hasher: KeyHasher,
    #[cfg(feature = "doc")]
    max_matches: u32,
}

/// One fire's view of its key hash's group.
enum GroupFire {
    /// ADR-0139 D9 `Over`: nothing is decided on an unanswered question.
    Over,
    Complete {
        members: u32,
        reaped: u32,
        next_deadline_ms: Option<u64>,
        least_deadline_ms: Option<u64>,
        /// Its reaps' hooks, summed: what the run of deaths reads after it.
        death: DeathCharges,
    },
}

/// How a sweep chunk ended (ADR-0223 D15).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ChunkEnd {
    /// Walked whole: the slot after it.
    Walked(usize),
    /// The run of deaths was spent inside it: it is not walked, lest its
    /// pass end clean over a record with no wheel node (ADR-0008 A1's I7),
    /// and the next slice walks it again.
    Cut,
}

/// A slice's fire tallies, added to `StoreStats` once the tick returns.
#[derive(Default)]
struct FireTally {
    reaped: u64,
    stale: u64,
    over: u64,
}

impl CellStore {
    /// A store with an empty record table and an empty expiry schedule —
    /// built here, because only this module constructs a [`RecordIndex`].
    /// `issuer` is its cell's (ADR-0213 D1).
    pub fn new(cfg: StoreConfig, issuer: &mut InstanceIssuer) -> CellStore {
        let evict = EvictState { rng: cfg.evict_seed, ..EvictState::default() };
        // Cursor 0: the first tick fast-forwards to `now` (empty wheel).
        let index =
            RecordIndex::new(cfg.initial_keys.max(64), 0, cfg.wheel_nodes_max, issuer.mint());
        CellStore::assemble(cfg, index, evict)
    }

    /// The instance of this store's record table: what a version's key
    /// carries, re-minted at each flush and reserve (ADR-0213).
    pub(crate) fn instance(&self) -> crate::instance::InstanceId {
        self.index.table.instance()
    }

    /// The drain predicate (ADR-0008 A1 O3): the wheel has caught up to
    /// `now` and the sweep owes nothing a drain frozen at `now` must wait
    /// for. A pure read — the drain ticks until it holds.
    #[must_use]
    pub fn expiry_settled(&self, now: Nanos) -> bool {
        let now_ms = now.0 / 1_000_000;
        self.index.schedule.cursor_ms() > now_ms
            && self.index.schedule.sweep_state().settled_since(now_ms)
    }

    /// Whether this store's expiry is behind `now`: its wheel trails `now`
    /// with a node armed, or its sweep owes or walks a pass. A pure read: a
    /// run of deaths spent with it true left work (ADR-0223 D15).
    #[must_use]
    pub(crate) fn expiry_owed(&self, now: Nanos) -> bool {
        let sweeping = matches!(self.index.schedule.sweep_state(), SweepState::Walking { .. });
        self.expiry_lag_ms(now) > 0 || sweeping
    }

    /// The wheel's standing debt in ms at `now` (0 with nothing scheduled
    /// — an idle wheel snaps to `now` on its next tick, so a stale cursor
    /// there is not backlog). Pure read, no tick: the per-store term of
    /// the keyspace-wide `expiry_debt` fold (F-L05-03).
    #[must_use]
    pub fn expiry_lag_ms(&self, now: Nanos) -> u64 {
        if self.index.schedule.armed() == 0 {
            return 0;
        }
        (now.0 / 1_000_000).saturating_sub(self.index.schedule.cursor_ms())
    }

    // ---- test-support reads (ADR-0008 A1's oracles) ----

    /// Live wheel nodes, tombstones excluded (the per-op `armed ≤
    /// ttl_live` check of O1/O2).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn wheel_armed(&self) -> u64 {
        self.index.schedule.armed()
    }

    /// O(N) schedule audit: the wheel's links walked independently of its
    /// counters (O1's orphans, the tombstones actually linked), and, while
    /// the sweep is idle, every record with a deadline checked against its
    /// hash's node (I7 records with no node; I4 late nodes). Both are
    /// idle-scoped: a walking sweep owes its records a visit.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn expiry_audit(&self) -> ExpiryAudit {
        let schedule = &self.index.schedule;
        let (orphans, tombstones) = schedule.audit_links();
        let sweep_idle = schedule.sweep_state() == SweepState::Idle;
        let mut audit = ExpiryAudit {
            armed: schedule.armed(),
            tombstones,
            list_tombstones_max: schedule.list_tombstones_max(),
            ttl_live: schedule.ttl_live(),
            orphans,
            sweep_idle,
            unscheduled: 0,
            late: 0,
        };
        if !sweep_idle {
            return audit;
        }
        let arena = &self.arena;
        self.index.live_walk(0, self.index.capacity(), |addr| {
            let record = record_at(arena, addr);
            let Some(deadline_ms) = record.expire_at_ms() else { return };
            match schedule.node_deadline(self.hash_key(record.key())) {
                None => audit.unscheduled += 1,
                Some(filed) => audit.late += u64::from(filed > deadline_ms),
            }
        });
        audit
    }

    /// The sweep pass under way as `(begin slot, cursor slot)` (the
    /// mid-pass leg of ADR-0008 A1 rule 6).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn sweep_pass_slots(&self) -> Option<(usize, usize)> {
        self.index.schedule.sweep_pass_slots()
    }

    /// The index slot holding `key`.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn key_index_slot(&self, key: &[u8]) -> Option<usize> {
        let hash = self.hash_key(key);
        let arena = &self.arena;
        let addr = self.index.find(hash, |addr| record_at(arena, addr).key() == key)?;
        self.index.slot_of(hash, addr)
    }

    /// Index slot capacity.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn index_capacity(&self) -> usize {
        self.index.capacity()
    }

    #[inline]
    pub fn eviction_policy(&self) -> EvictionPolicy {
        self.evict.policy
    }

    /// Logical bytes this store costs (live records + index + wheel + CMS)
    /// — what `maxmemory` pressure compares against (M1-S07), the Redis
    /// `used_memory` shape. Live (not resident) bytes are the comparable:
    /// slab chunks stay mapped and recycle, so resident is monotone while
    /// eviction must be able to bring pressure *down*. The wheel term is
    /// its nodes in use, not its pool capacity (ADR-0008 A1 rule 7). The
    /// RSS story is the slack bound: resident ≤ live-at-peak + class
    /// slack, asserted by the M1-S07 pressure test and gated on the
    /// reference box.
    pub fn used_bytes(&self) -> u64 {
        let r = self.report();
        r.records_live_bytes
            + r.index_bytes
            + r.wheel_live_bytes
            + r.evict_bytes
            + r.doc_tape_bytes
            + r.doc_arena_bytes
    }
}

impl StoreMut<'_> {
    // ---- active expiry (M1-E2, ADR-0008 A1) ----

    /// One budgeted expiry MAINTAIN slice (M1-S05): advance the wheel
    /// toward `now`, each fire reaping its group's expired members (rule
    /// 5), then walk the sweep while it is owed (rule 6). Bounded by
    /// `budget` on fires, cursor steps and sweep slots, so a 1M-same-second
    /// storm cannot cliff the loop; a slice's sweep stops at a pass
    /// boundary. Every death spends `run` (ADR-0223 D15): spent, the wheel
    /// cuts after its fire and the sweep after its chunk's death.
    pub fn expire_tick(
        &mut self,
        now: Nanos,
        budget: ExpiryBudget,
        run: &mut DeathRun,
    ) -> ExpiryStats {
        debug_assert!(!run.is_spent(), "a spent run reaps nothing more: its caller stops");
        let now_ms = now.0 / 1_000_000;
        let mut out = ExpiryStats::default();
        let tick = self.wheel_tick(now, budget, &mut out, run);
        let fires_left = budget.max_fires.saturating_sub(tick.fired);
        run.begin_loop();
        self.sweep_slice(now, fires_left, budget.max_sweep_slots, &mut out, run);
        out.steps = tick.steps;
        out.lag_ms = if tick.caught_up {
            0
        } else {
            now_ms.saturating_sub(self.store.index.schedule.cursor_ms())
        };
        out.armed = self.store.index.schedule.armed();
        out.tombstones = self.store.index.schedule.tombstones();
        out.sweep = self.store.index.schedule.sweep_state();
        out
    }

    /// The wheel half of a slice: every fire enumerates its hash's group
    /// once (ADR-0139 D9, nothing excluded) and reaps its expired members.
    fn wheel_tick(
        &mut self,
        now: Nanos,
        budget: ExpiryBudget,
        out: &mut ExpiryStats,
        run: &mut DeathRun,
    ) -> crate::wheel::TickStats {
        let mut tally = FireTally::default();
        #[cfg(feature = "doc")]
        let max_matches = self.store.cfg.doc_max_path_matches;
        let hasher = self.store.cfg.hasher;
        let store = self.store_key();
        let CellStore { arena, index, docs, idx, .. } = &mut *self.store;
        let RecordIndex { table, schedule } = index;
        #[cfg(not(feature = "doc"))]
        let _ = &idx;
        let mut ctx = ReapCtx {
            arena,
            lend: &mut self.lend,
            store,
            index: table,
            docs,
            #[cfg(feature = "doc")]
            idx,
            hasher,
            #[cfg(feature = "doc")]
            max_matches,
        };
        let tick = schedule.tick(now.0 / 1_000_000, budget, |hash| {
            fire_answer(fire_group(&mut ctx, hash, now), &mut tally, run)
        });
        self.store.stats.expired_active += tally.reaped;
        self.store.stats.wheel_stale += tally.stale;
        self.store.stats.expiry_alias_over += tally.over;
        self.store.stats.wheel_refiled += u64::from(tick.refiled);
        out.fired = u64::from(tick.fired);
        out.reaped = tally.reaped;
        out.stale = tally.stale;
        out.refiled = u64::from(tick.refiled);
        tick
    }

    /// The sweep half of a slice (rule 6): walks index slots in chunks of
    /// `EXPIRY_SWEEP_CHUNK_SLOTS` while a pass is owed, within `slots_max`
    /// slots and `fires_max` reaps (checked between chunks), and stops at
    /// the pass's end, or a chunk the run of deaths cut.
    fn sweep_slice(
        &mut self,
        now: Nanos,
        fires_max: u32,
        slots_max: u32,
        out: &mut ExpiryStats,
        run: &mut DeathRun,
    ) {
        let (capacity, rebuilds) = (self.store.index.capacity(), self.store.index.rebuilds());
        let Some(mut at) =
            self.store.index.schedule.sweep_begin(now.0 / 1_000_000, capacity, rebuilds)
        else {
            out.sweep_stop = SweepStop::NotOwed;
            return;
        };
        let mut slots_left = slots_max as usize;
        loop {
            if at.slots_left == 0 {
                let end = self
                    .store
                    .index
                    .schedule
                    .sweep_end(self.store.index.capacity(), self.store.index.rebuilds());
                if end == PassEnd::Voided {
                    self.store.stats.sweep_passes_voided += 1;
                }
                out.sweep_stop = SweepStop::PassEnd;
                return;
            }
            let span = EXPIRY_SWEEP_CHUNK_SLOTS.min(at.slots_left).min(slots_left);
            if span == 0 || out.swept >= u64::from(fires_max) || run.is_spent() {
                out.sweep_stop = SweepStop::Budget;
                return;
            }
            let ChunkEnd::Walked(next) = self.sweep_chunk(now, at.cursor, span, out, run) else {
                out.sweep_stop = SweepStop::Budget;
                return;
            };
            slots_left -= span;
            out.sweep_slots += span as u32;
            at = self.store.index.schedule.sweep_walked(next, span);
        }
    }

    /// One chunk: an expired record is reaped through the eviction-class
    /// death path (never bracket-covered, ADR-0139 D4); a live record with
    /// a deadline is placed. Each death spends `run`; spent, the chunk ends
    /// [`ChunkEnd::Cut`], its records placed so far placed again by its next
    /// walk (`Placement::Held`).
    fn sweep_chunk(
        &mut self,
        now: Nanos,
        cursor: usize,
        span: usize,
        out: &mut ExpiryStats,
        run: &mut DeathRun,
    ) -> ChunkEnd {
        let mut found = [None; EXPIRY_SWEEP_CHUNK_SLOTS];
        let mut count = 0;
        let next = self.store.index.live_walk(cursor, span, |addr| {
            found[count] = Some(addr);
            count += 1;
        });
        for addr in found.into_iter().flatten() {
            let record = record_at(&self.store.arena, addr);
            let Some(deadline_ms) = record.expire_at_ms() else { continue };
            let hash = self.hash_key(record.key());
            if record.is_expired(now) {
                let len = record.encoded_len();
                run.spend(retained_cause!(
                    self.lend,
                    Expiry,
                    self.free_record_uncovered(hash, addr, len)
                ));
                self.store.stats.expired_active += 1;
                self.store.stats.expired_swept += 1;
                out.swept += 1;
                if run.is_spent() {
                    return ChunkEnd::Cut;
                }
            } else if self.store.index.schedule.sweep_place(hash, deadline_ms) == Placement::Refused
            {
                self.store.stats.wheel_fallback += 1;
            }
        }
        ChunkEnd::Walked(next)
    }

    // ---- eviction mechanism (M1-S06; policy logic lives in `evict.rs`) ----

    /// Applies an eviction policy: flips the access-tracking mode and
    /// allocates/frees the CMS (8 KiB only while LFU is selected).
    pub fn set_eviction_policy(&mut self, policy: EvictionPolicy) {
        self.store.evict.set_policy(policy);
    }

    /// Evicts at most one victim under the active policy (bounded candidate
    /// window, `samples` per selection). The pressure driver loops this.
    /// Each death spends `run` (ADR-0223 D15).
    pub fn evict_step(&mut self, samples: u32, now: Nanos, run: &mut DeathRun) -> EvictStats {
        evict::evict_one(self, samples, now, run)
    }

    /// Periodic eviction maintenance: CMS Morris-counter decay on the
    /// injected clock (MAINTAIN slice).
    pub fn evict_maintain(&mut self, now: Nanos) {
        evict::maybe_decay(&mut self.store.evict, now);
    }

    /// `OBJECT FREQ` under an LFU policy: the CMS estimate (Morris-scaled —
    /// recorded deviation: Redis reports its own log-counter scale).
    pub fn object_freq(&mut self, key: &[u8], now: Nanos) -> Option<u8> {
        self.resolve(key, now)?;
        let hash = self.hash_key(key);
        Some(self.store.evict.cms.as_ref().map_or(0, |cms| cms.estimate(hash)))
    }

    /// CLOCK aging: drop one reference generation (eviction sweep).
    pub(crate) fn age_record(&mut self, addr: ArenaAddr) {
        let head = self.store.arena.head_mut(addr);
        *head = flags_ref_decrement(*head);
    }

    /// Reaps a record the eviction sweep found already expired. An
    /// eviction entry point: never bracket-covered (ADR-0139 D4).
    pub(crate) fn reap_expired_at(
        &mut self,
        hash: u64,
        addr: ArenaAddr,
        len: usize,
    ) -> DeathCharges {
        let death = retained_cause!(self.lend, Expiry, self.free_record_uncovered(hash, addr, len));
        self.note_reap_lazy();
        death
    }

    /// Reaps the expired records an index read listed (ADR-0215 D5's read,
    /// `Keyspace::with_index`), each as a read's lookup reaps one: a record
    /// listed twice (a member of two entries) or no longer the index's is
    /// passed over, and one not expired at `now` is kept.
    #[cfg(feature = "doc")]
    pub(crate) fn reap_expired_listed(&mut self, mut listed: Vec<ArenaAddr>, now: Nanos) {
        // Distinct before any is freed: a freed record's bytes are no
        // record to read a second time.
        listed.sort_unstable_by_key(|addr| addr.to_raw());
        listed.dedup();
        for addr in listed {
            let view = record_at(&self.store.arena, addr);
            let (hash, len) = (self.hash_key(view.key()), view.encoded_len());
            let indexed = self.store.index.find(hash, |at| at == addr).is_some();
            if !indexed || !view.is_expired(now) {
                continue;
            }
            // A read's reap has no run of deaths, as a lookup's (ADR-0223
            // D15's third deviation).
            let _ = retained_cause!(self.lend, Expiry, self.free_record(hash, addr, len));
            self.note_reap_lazy();
        }
    }

    /// Removes an eviction victim (counted separately from expirations).
    /// An eviction entry point: never bracket-covered (ADR-0139 D4).
    pub(crate) fn evict_record(&mut self, hash: u64, addr: ArenaAddr, len: usize) -> DeathCharges {
        let death =
            retained_cause!(self.lend, Eviction, self.free_record_uncovered(hash, addr, len));
        self.store.stats.evicted_keys += 1;
        death
    }

    // ---- the death choke point ----

    /// Free one record completely: index entry, record bytes, and any
    /// document payload behind it (the ADR-0037 D3 choke point). Every
    /// delete and lazy reap funnels here; eviction funnels through
    /// [`free_record_uncovered`](StoreMut::free_record_uncovered).
    ///
    /// Record-death hook (ADR-0072 D6): a dying document's index entries
    /// are removed here — the last moment its values are readable —
    /// unless this death is bracket-covered: a write-set key, by **full
    /// key**, dying inside its own command with no index pruned
    /// (ADR-0139 D4). Zero-index stores pay one cached branch. Returns what
    /// the hook spent (ADR-0223 D15), 0 under no index.
    pub(crate) fn free_record(&mut self, hash: u64, addr: ArenaAddr, len: usize) -> DeathCharges {
        #[cfg(feature = "doc")]
        let death = if self.store.idx.is_active() {
            let CellStore { arena, idx, .. } = &mut *self.store;
            let hook = idx.death_hook_wanted(hash, record_at(arena, addr).key());
            self.run_death_hook(hook, hash, addr)
        } else {
            DeathCharges::default()
        };
        #[cfg(not(feature = "doc"))]
        let death = DeathCharges::default();
        self.release_record(hash, addr, len);
        death
    }

    /// [`free_record`](StoreMut::free_record) for the eviction entry points
    /// (`evict_record`, `reap_expired_at`, the expiry sweep). Eviction is
    /// reachable only from the OOM gate and the MAINTAIN pass — never
    /// from a command body — so a death here precedes the mutation: the
    /// hook always runs, and an open bracket forgets what `old` claimed
    /// for the victim (ADR-0139 D4). There is no coverage question to
    /// ask, so this path never consults the prune mask for it.
    pub(crate) fn free_record_uncovered(
        &mut self,
        hash: u64,
        addr: ArenaAddr,
        len: usize,
    ) -> DeathCharges {
        #[cfg(feature = "doc")]
        let death = if self.store.idx.is_active() {
            let CellStore { arena, idx, .. } = &mut *self.store;
            let hook = idx.note_uncovered_death(hash, record_at(arena, addr).key());
            self.run_death_hook(hook, hash, addr)
        } else {
            DeathCharges::default()
        };
        #[cfg(not(feature = "doc"))]
        let death = DeathCharges::default();
        self.release_record(hash, addr, len);
        death
    }

    #[cfg(feature = "doc")]
    fn run_death_hook(&mut self, hook: DeathHook, hash: u64, addr: ArenaAddr) -> DeathCharges {
        if hook == DeathHook::Covered {
            return DeathCharges::default();
        }
        let max_matches = self.store.cfg.doc_max_path_matches;
        let hasher = self.store.cfg.hasher;
        let CellStore { arena, index, docs, idx, .. } = &mut *self.store;
        let ctx = AliasCtx { arena, index, docs, hasher };
        if cfg!(inf_canary_reconcile_wheel_unnoted) && ctx.doc_root(addr).is_some() {
            idx.note_dead(hash);
        }
        idx.remove_doc_entries(&ctx, hash, addr, hook, max_matches)
    }

    /// One taken ref asked of the documents that stand (ADR-0250 D9).
    #[cfg(feature = "doc")]
    pub(crate) fn idx_put_back(
        &mut self,
        entry_ref: crate::ordered::PkRef,
        put: &mut crate::index_reconcile::PutBack,
    ) -> Result<(), crate::index_reconcile::Unreconciled> {
        let max_matches = self.store.cfg.doc_max_path_matches;
        let hasher = self.store.cfg.hasher;
        let CellStore { arena, index, docs, idx, .. } = &mut *self.store;
        let ctx = AliasCtx { arena, index, docs, hasher };
        idx.put_back(&ctx, entry_ref, max_matches, put)
    }

    /// The death transition (ADR-0008 A1 rule 2): the record leaves the
    /// index first, so the group enumeration no longer sees it.
    fn release_record(&mut self, hash: u64, addr: ArenaAddr, len: usize) {
        let payload = doc::payload_of(&self.store.arena, addr, len);
        self.store.index.table.remove(hash, addr);
        let deadline = record_at(&self.store.arena, addr).expire_at_ms();
        // A blob's or a tree's record is a shell no hold names; a string's
        // or an inline document's is its body.
        let answer = self.answer_record(addr);
        retained_key!(self.lend, hash);
        self.retire_record((addr, len), answer);
        self.retire_payload(addr, payload);
        // The plant: a death path that skips the transition, as one that
        // bypassed this choke point would (the canary of O1's stale fire).
        if !cfg!(inf_canary_wheel_death_skips_transition) {
            self.record_died(hash, deadline);
        }
    }

    /// RENAME's source removal: the value's handle moved to the target,
    /// so no payload is released (ADR-0037 D3) — the one `free_record`
    /// bypass besides the wheel's reap. It runs the death transition.
    pub(crate) fn remove_renamed_source(&mut self, hash: u64, addr: ArenaAddr, len: usize) {
        self.store.index.table.remove(hash, addr);
        let deadline = record_at(&self.store.arena, addr).expire_at_ms();
        let answer = self.answer_record(addr);
        retained_key!(self.lend, hash);
        self.retire_record((addr, len), answer);
        self.record_died(hash, deadline);
    }

    fn record_died(&mut self, hash: u64, deadline: Option<u64>) {
        let hasher = self.store.cfg.hasher;
        let arena: &Arena = &self.store.arena;
        let RecordIndex { table, schedule } = &mut self.store.index;
        let table: &Index = table;
        let removal =
            schedule.on_death(hash, deadline, || survivors(arena, table, hasher, hash, None));
        if removal == Removal::Over {
            self.store.stats.expiry_alias_over += 1;
        }
    }

    /// Replaces the record table with an empty one of `keys` capacity and
    /// resets the schedule with it (`FLUSH*`, and `reserve_keys` on an
    /// empty store): no record remains, so nothing is scheduled or owed,
    /// and no sweep pass outlives the table it read, so a pass carries no
    /// instance stamp (ADR-0213).
    pub(super) fn reset_records(&mut self, keys: usize, start_ms: u64, stamp: InstanceStamp) {
        self.store.index.table = Index::with_capacity(keys, stamp);
        self.store.index.schedule.reset(start_ms);
    }

    /// An expire-on-read reap (the death transition already ran).
    #[inline]
    pub(crate) fn note_reap_lazy(&mut self) {
        self.store.stats.expired_lazy += 1;
    }

    // ---- reads ----

    /// Index lookup + expire-on-read: returns the live record's address and
    /// encoded length, reaping it if its deadline passed.
    pub(crate) fn resolve(&mut self, key: &[u8], now: Nanos) -> Option<(ArenaAddr, usize)> {
        self.resolve_hashed(key, self.hash_key(key), now)
    }

    #[inline]
    pub(super) fn resolve_hashed(
        &mut self,
        key: &[u8],
        hash: u64,
        now: Nanos,
    ) -> Option<(ArenaAddr, usize)> {
        match self.lookup_hashed(key, hash, now) {
            Lookup::Live(addr, len) => Some((addr, len)),
            Lookup::Reaped(_) | Lookup::Absent => None,
        }
    }

    /// [`resolve_hashed`](StoreMut::resolve_hashed) of a key that came with its
    /// hash. A store probes with hashes of its own secret alone (ADR-0232): a
    /// debug build hashes the key again here, whoever made the pair, by the
    /// hasher itself, so the tests' count of a write's hashes is a release
    /// build's.
    #[inline]
    pub(crate) fn resolve_pair(
        &mut self,
        key: HashedKey<'_>,
        now: Nanos,
    ) -> Option<(ArenaAddr, usize)> {
        let hash = key.hash().get();
        debug_assert_eq!(
            hash,
            self.store.cfg.hasher.hash(key.key()),
            "a pair of another key or secret"
        );
        self.resolve_hashed(key.key(), hash, now)
    }

    /// [`resolve_hashed`](StoreMut::resolve_hashed) that also names the address
    /// it freed: a batched caller holding unverified candidate addresses
    /// must invalidate the one that was reaped, not the one it probed to
    /// (F-L05-04).
    #[inline]
    pub(super) fn lookup_hashed(&mut self, key: &[u8], hash: u64, now: Nanos) -> Lookup {
        self.lookup::<true>(key, hash, now)
    }

    /// A string read under a bound (ADR-0249 D1): the text of one of at most
    /// `most` bytes, or the length of a longer one, which counts no hit,
    /// marks no access and draws nothing from the eviction's stream. A miss,
    /// expire-on-read, the type check and a served read are
    /// [`get_str`](StoreMut::get_str)'s.
    ///
    /// # Errors
    /// `WrongType` for a document of any length, counted a hit.
    pub fn read_str(
        &mut self,
        key: &[u8],
        now: Nanos,
        most: usize,
    ) -> Result<StrRead<'_>, OpError> {
        let hash = self.hash_key(key);
        let Lookup::Live(addr, len) = self.lookup::<false>(key, hash, now) else {
            self.store.stats.keyspace_misses += 1;
            return Ok(StrRead::Miss);
        };
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        let text = view.type_tag() == TypeTag::String;
        let length = view.value().len();
        if text && length > most {
            return Ok(StrRead::Over(length));
        }
        self.count_served_read(hash, addr);
        if !text {
            return Err(OpError::WrongType);
        }
        Ok(StrRead::Text(RecordView::new(self.store.arena.bytes(addr, len)).value()))
    }

    /// The live record of `key`, its expiry reaped, its access not marked:
    /// for an open, which counts what it serves (`count_served_read`).
    pub(super) fn find_unmarked(
        &mut self,
        key: &[u8],
        hash: u64,
        now: Nanos,
    ) -> Option<(ArenaAddr, usize)> {
        match self.lookup::<false>(key, hash, now) {
            Lookup::Live(addr, len) => Some((addr, len)),
            Lookup::Reaped(_) | Lookup::Absent => None,
        }
    }

    /// What a read that looked its key up unmarked owes once it is served:
    /// one mark of the key's access and one hit.
    #[inline]
    pub(super) fn count_served_read(&mut self, hash: u64, addr: ArenaAddr) {
        self.touch_access(hash, addr);
        self.store.stats.keyspace_hits += 1;
    }

    /// The one lookup. Without `MARK` it marks no access, and its caller
    /// marks the read it serves. A parameter of the build, so a lookup that
    /// marks pays for no test of it.
    fn lookup<const MARK: bool>(&mut self, key: &[u8], hash: u64, now: Nanos) -> Lookup {
        let arena = &self.store.arena;
        let Some(addr) = self.store.index.find(hash, |addr| record_at(arena, addr).key() == key)
        else {
            return Lookup::Absent;
        };
        let view = record_at(arena, addr);
        let len = view.encoded_len();
        if view.is_expired(now) {
            // A lookup's reap has no run of deaths (ADR-0223 D15's third deviation).
            let _ = retained_cause!(self.lend, Expiry, self.free_record(hash, addr, len));
            self.note_reap_lazy();
            return Lookup::Reaped(addr);
        }
        if MARK {
            self.touch_access(hash, addr);
        }
        Lookup::Live(addr, len)
    }

    /// Eviction access tracking (M1-S06): one cached branch when no LRU/LFU
    /// policy is active (the M1-S07 hot-path rule). CLOCK saturates the
    /// in-record reference bits (one OR on a line the access already
    /// pulled); LFU Morris-bumps the CMS with one injected-stream roll.
    #[inline]
    pub(super) fn touch_access(&mut self, hash: u64, addr: ArenaAddr) {
        match self.store.evict.tracking {
            Tracking::None => {}
            Tracking::Clock => {
                let head = self.store.arena.head_mut(addr);
                *head = flags_ref_saturate(*head);
            }
            Tracking::Lfu => {
                let roll = self.store.evict.next_roll();
                if let Some(cms) = self.store.evict.cms.as_mut() {
                    cms.touch(hash, roll);
                }
            }
        }
    }

    // ---- the write choke point ----

    pub(super) fn write_record(
        &mut self,
        key: &[u8],
        existing: Option<(ArenaAddr, usize)>,
        write: RecordWrite<'_>,
    ) -> Result<(), OpError> {
        self.write_record_releasing(self.hashed(key), existing, write)
    }

    /// [`write_record_carrying`](StoreMut::write_record_carrying) plus the
    /// ADR-0037 D3 overwrite rule: any document payload behind `existing`
    /// is captured first and released only after the write succeeds — a
    /// failed write leaves the old record and its payload untouched.
    pub(crate) fn write_record_releasing(
        &mut self,
        key: HashedKey<'_>,
        existing: Option<(ArenaAddr, usize)>,
        write: RecordWrite<'_>,
    ) -> Result<(), OpError> {
        let old_payload =
            existing.map(|(addr, len)| (addr, doc::payload_of(&self.store.arena, addr, len)));
        self.write_record_carrying(key, existing, write)?;
        if let Some((record, payload)) = old_payload {
            retained_key!(self.lend, key.hash().get());
            self.retire_payload(record, payload);
        }
        Ok(())
    }

    /// Writes `spec`, reusing `existing`'s slot when the size class allows,
    /// else alloc-copy-free with an index address swap. **Carries** any
    /// document payload referenced by both old and new value bytes: no
    /// release happens here — TTL rewrites move handle bytes verbatim
    /// (ADR-0037 D3's RENAME/EXPIRE transfer rule; the in-place blob
    /// overwrite in `doc::json_write_value` relies on the same contract).
    ///
    /// The write transition (ADR-0008 A1 rule 2) runs after the write
    /// succeeds and only when the deadline changed: an `Err` leaves the
    /// record, the census and the schedule unchanged. A document's admit is
    /// published once its record is written (ADR-0223 D5, step 5); refused,
    /// the admit's key stays staged.
    pub(crate) fn write_record_carrying(
        &mut self,
        key: HashedKey<'_>,
        existing: Option<(ArenaAddr, usize)>,
        write: RecordWrite<'_>,
    ) -> Result<(), OpError> {
        let RecordWrite { value, version, expire_at_ms, kind } = write;
        #[cfg(feature = "doc")]
        if cfg!(debug_assertions)
            && let (WriteKind::JsonDoc(admit), Some((addr, len))) = (&kind, existing)
            && admit.is_unchanged()
        {
            let carried = RecordView::new(self.store.arena.bytes(addr, len)).value() == value;
            debug_assert!(carried, "an unchanged admit carries the document's bytes verbatim");
        }
        let (key, hash) = (key.key(), key.hash().get());
        let spec = RecordSpec { key, value, version, expire_at_ms, kind: kind.record_kind() };
        let old = existing.and_then(|(addr, len)| {
            RecordView::new(self.store.arena.bytes(addr, len)).expire_at_ms()
        });
        let new = spec.expire_at_ms;
        let written = self.write_record_at(hash, existing, spec)?;
        match kind {
            WriteKind::String { .. } | WriteKind::StringExtent => {}
            #[cfg(feature = "doc")]
            WriteKind::JsonDoc(admit) => self.store.idx.publish(admit),
        }
        if old != new {
            self.deadline_changed(hash, old, new, written);
        }
        Ok(())
    }

    /// The physical write; returns the record's address. The slot is
    /// secured before the old record's bytes change, and an overwrite's
    /// hook runs between the two (`overwrite_hook`).
    fn write_record_at(
        &mut self,
        hash: u64,
        existing: Option<(ArenaAddr, usize)>,
        spec: RecordSpec<'_>,
    ) -> Result<ArenaAddr, OpError> {
        let new_len = spec.encoded_len();
        // Writes count as accesses (Redis updates LRU/LFU on write), at
        // write strength: one CLOCK generation / one CMS baseline bump —
        // repeated reads are what saturate recency, so churn cannot
        // impersonate a hot set.
        let written = match existing {
            // A record a reader holds is never rewritten in place: its
            // replacement is a fresh allocation and it is retired Held.
            Some((addr, old_len)) => match self.answer_record(addr) {
                Answer::Unheld(unheld) if self.store.arena.resize(&unheld, old_len, new_len) => {
                    self.overwrite_hook(hash, addr, spec.kind);
                    spec.write(self.store.arena.bytes_mut(&unheld, new_len));
                    let log_key = self.log_key(spec.key);
                    self.lend.edited(&unheld, log_key, || new_len as u64);
                    addr
                }
                // Unheld without room in place, or Held: a fresh copy.
                answer @ (Answer::Unheld(_) | Answer::Held(_)) => {
                    let new_addr = self
                        .store
                        .arena
                        .build_fresh(|arena| {
                            let new_addr = arena.alloc(new_len)?;
                            spec.write(arena.bytes_mut(new_addr, new_len));
                            Some(new_addr)
                        })
                        .ok_or(OpError::OutOfMemory)?;
                    self.overwrite_hook(hash, addr, spec.kind);
                    self.store.index.table.replace(hash, addr, new_addr);
                    retained_key!(self.lend, hash);
                    self.retire_record((addr, old_len), answer);
                    new_addr
                }
            },
            None => {
                if self.store.index.needs_grow() {
                    let hasher = self.store.cfg.hasher;
                    let arena = &self.store.arena;
                    self.store.index.table.grow_ahead(
                        |addr| ask_record_head(arena, addr),
                        |addr, _| hasher.hash(record_at(arena, addr).key()),
                    );
                    self.store.stats.index_grows += 1;
                }
                let new_addr = self
                    .store
                    .arena
                    .build_fresh(|arena| {
                        let new_addr = arena.alloc(new_len)?;
                        spec.write(arena.bytes_mut(new_addr, new_len));
                        Some(new_addr)
                    })
                    .ok_or(OpError::OutOfMemory)?;
                self.store.index.table.insert(hash, new_addr);
                new_addr
            }
        };
        self.touch_write(hash, written);
        Ok(written)
    }

    /// D4's overwrite row (ADR-0139 A1): a document replaced by a value
    /// that is not a document leaves its index entries through its hook,
    /// as at a death, unless an open bracket covers the key and its diff
    /// owns the change, which the same decision marks for the bracket's end
    /// (ADR-0223 D17). Called once the write can no longer fail and
    /// before the old record's bytes change: a refused write keeps both
    /// the document and its entries, marks nothing, and the hook still
    /// reads the old one (an inline document lives in the record itself).
    #[cfg(feature = "doc")]
    #[inline]
    fn overwrite_hook(&mut self, hash: u64, old: ArenaAddr, kind: RecordKind) {
        if self.store.idx.is_active() && kind != RecordKind::JsonDoc {
            self.overwrite_hook_indexed(hash, old);
        }
    }

    /// `overwrite_hook` on a store with a live index. Cold and out of line,
    /// the trade `idx_prospect` states: a write where no index is carries
    /// none of its code, and in an indexed store every overwrite by a value
    /// that is not a document takes this call, which no bench times.
    #[cfg(feature = "doc")]
    #[cold]
    #[inline(never)]
    fn overwrite_hook_indexed(&mut self, hash: u64, old: ArenaAddr) {
        let CellStore { arena, idx, .. } = &mut *self.store;
        let view = record_at(arena, old);
        // A document overwritten outside a covering bracket runs its hook
        // before its bytes change. The plant: it runs none, and the old
        // document's entries stay behind.
        if view.type_tag() != TypeTag::JsonDoc || cfg!(inf_canary_overwrite_runs_no_hook) {
            return;
        }
        let hook = idx.overwrite_hook_wanted(hash, view.key());
        // A command's own overwrite: its key's bound is D15's, no run's.
        let _ = self.run_death_hook(hook, hash, old);
    }

    #[cfg(not(feature = "doc"))]
    #[inline]
    fn overwrite_hook(&mut self, _hash: u64, _old: ArenaAddr, _kind: RecordKind) {}

    /// The write transition. A cleared deadline asks the group without
    /// the rewritten record (it no longer carries a deadline).
    fn deadline_changed(
        &mut self,
        hash: u64,
        old: Option<u64>,
        new: Option<u64>,
        written: ArenaAddr,
    ) {
        let hasher = self.store.cfg.hasher;
        let arena: &Arena = &self.store.arena;
        let RecordIndex { table, schedule } = &mut self.store.index;
        let table: &Index = table;
        let transition = schedule
            .on_write(hash, old, new, || survivors(arena, table, hasher, hash, Some(written)));
        match transition {
            Transition::Placed(Placement::Refused) => self.store.stats.wheel_fallback += 1,
            Transition::Cleared(Removal::Over) => self.store.stats.expiry_alias_over += 1,
            Transition::Unchanged
            | Transition::Placed(Placement::Filed | Placement::Held | Placement::Moved)
            | Transition::Cleared(Removal::NoNode | Removal::Kept | Removal::Removed) => {}
        }
    }

    /// Write-strength access mark (see `write_record_at`).
    #[inline]
    fn touch_write(&mut self, hash: u64, addr: ArenaAddr) {
        match self.store.evict.tracking {
            Tracking::None => {}
            Tracking::Clock => {
                let head = self.store.arena.head_mut(addr);
                *head = flags_ref_write(*head);
            }
            Tracking::Lfu => {
                let roll = self.store.evict.next_roll();
                if let Some(cms) = self.store.evict.cms.as_mut() {
                    cms.touch(hash, roll);
                }
            }
        }
    }
}

/// The removal question (ADR-0008 A1 rule 4): does another record with a
/// deadline share `hash`? ADR-0139 D9's one bounded enumeration, `skip`
/// excluding a rewritten record by address.
fn survivors(
    arena: &Arena,
    index: &Index,
    hasher: KeyHasher,
    hash: u64,
    skip: Option<ArenaAddr>,
) -> Survivors {
    let (walk, _) =
        alias_view(index, hash, |addr| Some(addr) == skip, |addr| alias(arena, hasher, hash, addr));
    match walk {
        AliasWalk::Complete(view)
            if view.members().any(|addr| record_at(arena, addr).expire_at_ms().is_some()) =>
        {
            Survivors::WithDeadline
        }
        AliasWalk::Complete(_) => Survivors::WithoutDeadline,
        AliasWalk::Over(_) => Survivors::Over,
    }
}

/// One fragment match's fetch: an alias when its full keyed hash matches.
fn alias(arena: &Arena, hasher: KeyHasher, hash: u64, addr: ArenaAddr) -> Candidate {
    if hasher.hash(record_at(arena, addr).key()) == hash {
        Candidate::Alias
    } else {
        Candidate::Neighbour
    }
}

/// A fire (rule 5): enumerate the group once and reap **every** expired
/// member. The remaining members all have deadlines ≥ `now` (`is_expired`
/// is `now > deadline`), so the least of them + 1 is later than `now`.
/// `least_deadline_ms` is taken over every member with a deadline, reaped
/// or not — what the schedule's I4 check at fire compares the node with.
fn fire_group(ctx: &mut ReapCtx<'_, '_>, hash: u64, now: Nanos) -> GroupFire {
    let (walk, _) = {
        let arena: &Arena = ctx.arena;
        alias_view(ctx.index, hash, |_| false, |addr| alias(arena, ctx.hasher, hash, addr))
    };
    let AliasWalk::Complete(view) = walk else { return GroupFire::Over };
    let mut expired: [Option<(ArenaAddr, usize)>; IDX_ALIAS_GROUP_MAX] =
        [None; IDX_ALIAS_GROUP_MAX];
    let (mut members, mut reaped) = (0u32, 0u32);
    let (mut next_deadline_ms, mut least_deadline_ms) = (None::<u64>, None::<u64>);
    for addr in view.members() {
        members += 1;
        let record = record_at(ctx.arena, addr);
        let Some(deadline_ms) = record.expire_at_ms() else { continue };
        least_deadline_ms = Some(least_deadline_ms.map_or(deadline_ms, |d| d.min(deadline_ms)));
        // The plant: a fire reaps only its first expired member and
        // re-files at a remaining one's past deadline, which files at or
        // before `now` (the I10 canary).
        let first_only = cfg!(inf_canary_wheel_refile_at_or_before_now) && reaped > 0;
        if record.is_expired(now) && !first_only {
            expired[reaped as usize] = Some((addr, record.encoded_len()));
            reaped += 1;
        } else {
            next_deadline_ms = Some(next_deadline_ms.map_or(deadline_ms, |d| d.min(deadline_ms)));
        }
    }
    let mut death = DeathCharges::default();
    for (addr, len) in expired.into_iter().flatten() {
        death = death.plus(wheel_reap(ctx, hash, addr, len));
    }
    GroupFire::Complete { members, reaped, next_deadline_ms, least_deadline_ms, death }
}

/// The wheel's reap: the ADR-0072 D6 death hook and the record's release,
/// without the death transition — the node's fate is the fire's answer.
/// MAINTAIN slices never run inside a command, so no bracket can cover it.
fn wheel_reap(ctx: &mut ReapCtx<'_, '_>, hash: u64, addr: ArenaAddr, len: usize) -> DeathCharges {
    #[cfg(feature = "doc")]
    let death = if ctx.idx.is_active() {
        debug_assert!(!ctx.idx.bracket_open(), "the wheel never ticks inside a bracket");
        let alias =
            AliasCtx { arena: ctx.arena, index: ctx.index, docs: ctx.docs, hasher: ctx.hasher };
        ctx.idx.remove_doc_entries(&alias, hash, addr, DeathHook::All, ctx.max_matches)
    } else {
        DeathCharges::default()
    };
    #[cfg(not(feature = "doc"))]
    let death = DeathCharges::default();
    let payload = doc::payload_of(ctx.arena, addr, len);
    ctx.index.remove(hash, addr);
    let answer = ctx.lend.holds().answer(ctx.store.version(ArenaKind::Record, addr.to_raw()));
    let mut own = Own { records: &mut *ctx.arena, docs: &mut *ctx.docs, key: ctx.store };
    retained_key!(ctx.lend, hash);
    retained_cause!(ctx.lend, Expiry, {
        ctx.lend.retire_record(&mut own, (addr, len), answer);
        ctx.lend.retire_payload(&mut own, addr, payload);
    });
    death
}

/// A group fire as the schedule's answer, tallied for `StoreStats`; its
/// reaps spend `run`, and a spent run makes it the slice's last.
fn fire_answer(group: GroupFire, tally: &mut FireTally, run: &mut DeathRun) -> Fire {
    match group {
        GroupFire::Over => {
            tally.over += 1;
            let last = run.is_spent();
            Fire { reaped: 0, next: FireNext::ReleaseOwe, least_deadline_ms: None, last }
        }
        GroupFire::Complete { members, reaped, next_deadline_ms, least_deadline_ms, death } => {
            run.spend(death);
            tally.reaped += u64::from(reaped);
            tally.stale += u64::from(members == 0);
            let next = match next_deadline_ms {
                Some(deadline_ms) => FireNext::Refile { deadline_ms },
                None => FireNext::Release,
            };
            Fire { reaped, next, least_deadline_ms, last: run.is_spent() }
        }
    }
}

/// Asks for the line `addr`'s header and, but for a long one, its key begin on.
#[inline]
fn ask_record_head(arena: &Arena, addr: ArenaAddr) {
    #[cfg(test)]
    tests::ASKED.with_borrow_mut(|asked| asked.push(addr));
    inf_simd::prefetch_read(arena.bytes(addr, HEADER_LEN).as_ptr());
}

#[cfg(test)]
mod tests {
    use core::cell::RefCell;

    use inf_foundation::CellId;
    use inf_foundation::bounded::CapCensus;
    use inf_foundation::time::Nanos;

    use super::*;
    use crate::Keyspace;
    use crate::index::GROW_AHEAD;

    const T0: Nanos = Nanos(0);

    thread_local! {
        /// Every record [`ask_record_head`] asked for on this thread.
        pub(super) static ASKED: RefCell<Vec<ArenaAddr>> = const { RefCell::new(Vec::new()) };
    }

    /// The write that doubles the table asks once for each record its growth
    /// reads, in slot order and but for the first groups'; no other write asks.
    #[test]
    fn the_write_that_grows_the_table_asks_for_its_records_ahead() {
        let mut ks = Keyspace::new(StoreConfig::default(), &CapCensus::new(CellId(0)).0);
        let mut store = ks.db_mut(0);
        for i in 0.. {
            let (grows, mut held) = (store.stats().index_grows, Vec::new());
            store.store.index.live_walk(0, usize::MAX, |addr| held.push(addr));
            store.set(format!("k:{i}").as_bytes(), b"v", SetOptions::default(), T0).expect("set");
            let asked = ASKED.take();
            if store.stats().index_grows == grows {
                assert!(asked.is_empty(), "write {i} grows nothing");
                continue;
            }
            assert!(held.ends_with(&asked) && held.len() - asked.len() <= GROW_AHEAD);
            assert!(asked.len() > GROW_AHEAD, "a table of more than a few groups");
            return;
        }
    }
}
