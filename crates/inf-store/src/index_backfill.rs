//! Backfill state machine (M4.5-S05, ADR-0216 D7, D14–D19): `INF.IDX CREATE` on a
//! populated namespace builds its tree in budgeted MAINTAIN slices —
//! resumable across slices, crash-restartable, never blocking foreground.
//!
//! The walk is the store's own resize-stable reverse-binary enumeration
//! (the `SCAN`/checkpoint-walker guarantee: at-least-once emission across
//! doubling growth and tombstone rehashes), and the S04 maintenance hook
//! is **always on** for the whole build — so the walk inserts what it
//! sees, the hook fixes what changes, and idempotent entry ops
//! (insert-if-absent / remove-if-present, ADR-0072 D5) make every
//! interleaving converge without membership decisions (ADR-0216 D14; the
//! case analysis is written out in `tests/index_backfill_storm.rs`).
//!
//! The watermark (the position on a [`BackfillJob`]: the group cursor and the
//! last hash passed in its group, ADR-0223 A1 rule 2) exists **only** for
//! resuming the next slice: it names no slot (a rehash moves table positions
//! mid-walk — the M1 SCAN lesson), it is never persisted, and a crash
//! restarts the build from zero (ADR-0216 D15 — correct because ops are
//! idempotent and `ready` only follows a completed walk; the S06 sidecar, not
//! a watermark, answers expensive re-walks). A tick spends a budget of walk
//! units as well as documents and groups (ADR-0223 A1 rule 1).

#[cfg(feature = "doc")]
mod position;

use inf_foundation::time::Nanos;
use inf_log::NsId;

use crate::catalog::IndexPair;
#[cfg(feature = "doc")]
use crate::index_maint::{AttachState, StoreTurn, WalkBegin, WalkEnd, WalkToken};
use crate::index_registry::{INDEXES_PER_NODE_MAX, IndexId, IndexRegistry, IndexState};
use crate::keyspace::Keyspace;
#[cfg(feature = "doc")]
use crate::limits::WALK_TICK_CHARGES_MAX;
#[cfg(feature = "doc")]
use crate::ns::FIRST_NAMED_NS_ID;
#[cfg(feature = "doc")]
use crate::record::TypeTag;
#[cfg(feature = "doc")]
use crate::store::{CellStore, StoreMut, record_at, retained_cause};
#[cfg(feature = "doc")]
use position::{MemberEnd, SliceEnd, UnitEnd, WalkPosition, walk_unit};

/// Budget for one backfill MAINTAIN tick (ADR-0216 D16). Both axes bound
/// the tick: `max_docs` caps evaluated documents (the cost driver — the
/// foreground-p99.9 co-gate is won by this bound riding the Maintenance
/// deficit class), `max_steps` caps home-group visits (bounded even when
/// the table is large and sparse). A third is fixed: the walk units of
/// `WALK_TICK_CHARGES_MAX` (ADR-0223 A1 rule 1).
#[derive(Copy, Clone, Debug)]
pub struct BackfillBudget {
    pub max_docs: u32,
    pub max_steps: u32,
}

/// One MAINTAIN tick's board ranks (ADR-0216 D17): the live catalog ids
/// ascending, at most [`INDEXES_PER_NODE_MAX`], on the stack. A slot is an
/// id's position here, found by binary search.
pub struct IdxSlotRanks {
    ids: [u32; INDEXES_PER_NODE_MAX],
    count: usize,
}

impl IdxSlotRanks {
    /// The slot of `id`, or `None` for an id this cell does not hold.
    #[must_use]
    pub fn slot(&self, id: IndexId) -> Option<usize> {
        self.ids.get(..self.count)?.binary_search(&id.0).ok()
    }
}

impl Default for BackfillBudget {
    fn default() -> BackfillBudget {
        BackfillBudget { max_docs: 256, max_steps: 4096 }
    }
}

/// What one [`Keyspace::idx_backfill_tick`] did (feeds the plane's
/// Maintenance charge-back and the INFO progress lines).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct BackfillTickStats {
    /// Documents evaluated (re-emissions included — harmless no-ops).
    pub docs_scanned: u64,
    /// Fresh tree inserts (idempotent re-inserts are not counted).
    pub entries_inserted: u64,
    /// Expired records reaped on encounter (the `SCAN` reap semantics).
    pub reaped: u64,
    /// Home groups visited.
    pub steps: u32,
    /// Jobs whose walk completed this tick (cell state now `Ready`).
    pub completed: u32,
    /// Walks parked this tick, by a stop's cause or a stop mark (ADR-0223
    /// table 2).
    pub parked: u32,
    /// Jobs still owed a walk after the tick: walking, or queued for their
    /// store's turn (ADR-0223 D16).
    pub active: u32,
    /// Walk units spent: the charges of the documents measured, the entries
    /// offered to a tree and the records reaped, weighed (ADR-0223 A1 rule 1).
    pub charges: u64,
    /// The units ended the tick (`idx_walk_ticks_cut`).
    pub cut: bool,
    /// Picks that found a job to slice: one a slice, since a tick works out
    /// each store's turn once a slice (ADR-0223 D16).
    pub picks: u32,
    /// Walks a loss parked that the tick queued again (ADR-0216 D5).
    pub restarts: u32,
}

/// One build's observable phase (ADR-0216 D19), derived from its attach
/// entry's state (ADR-0223 table 2): the job keeps no phase of its own.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BackfillPhase {
    /// Waiting for its store's turn (ADR-0223 D16), or for its store.
    Queued,
    /// Slices are consuming the walk.
    Walking,
    /// Its walk parked by a stop's cause or a stop mark, or its converged
    /// or loaded copy vetoed (ADR-0223 table 2): no slices, no convergence,
    /// nothing served, until a rebuild or a restart queues it again.
    Parked,
    /// This cell completed and reported ready; the row retires when the
    /// catalog flips `ready` (the fleet caught up).
    Published,
}

/// The phase of a job whose attach entry reads `state` (ADR-0223 table 2):
/// a job of a store not yet materialized is queued.
#[cfg(feature = "doc")]
fn phase_of(state: Option<AttachState>) -> BackfillPhase {
    match state {
        // A loaded tree exists only in a replay, which ticks no walk.
        None | Some(AttachState::Queued | AttachState::Loaded) => BackfillPhase::Queued,
        Some(AttachState::Building(_)) => BackfillPhase::Walking,
        Some(AttachState::Parked(_) | AttachState::Vetoed(_)) => BackfillPhase::Parked,
        Some(AttachState::Converged) => BackfillPhase::Published,
    }
}

impl BackfillPhase {
    pub fn name(self) -> &'static str {
        match self {
            BackfillPhase::Queued => "queued",
            BackfillPhase::Walking => "walking",
            BackfillPhase::Parked => "parked",
            BackfillPhase::Published => "published",
        }
    }
}

/// One build's progress row (`INF.IDX LIST` renders these at S10; INFO
/// renders the fold now).
#[derive(Clone, Debug)]
pub struct BackfillProgress {
    pub ns: NsId,
    pub id: IndexId,
    pub generation: u64,
    pub phase: BackfillPhase,
    pub docs_scanned: u64,
    pub entries_inserted: u64,
}

/// The INFO-facing fold of the machine (cumulative per boot, like the
/// S04 `idx_*` counter lines — the recorded RESETSTAT deviation).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct BackfillInfo {
    pub queued: u32,
    pub walking: u32,
    pub parked: u32,
    pub published: u32,
    pub docs_scanned_total: u64,
    pub entries_inserted_total: u64,
    /// Ticks the walk units ended (ADR-0223 A1 rule 1).
    pub walk_ticks_cut: u64,
}

/// One per-index build on this cell (ADR-0216 D16: one job per
/// `(ns, id, generation)` — two concurrent builds are two cursors).
/// Volatile by design: boot re-derives jobs from the seeded registry.
#[derive(Debug)]
pub(crate) struct BackfillJob {
    ns: NsId,
    id: IndexId,
    generation: u64,
    /// The resume-only watermark (module docs; ADR-0223 A1 rule 2). Slices
    /// are doc-gated, so the slim build has none.
    #[cfg(feature = "doc")]
    position: WalkPosition,
    docs_scanned: u64,
    entries_inserted: u64,
}

/// What one store slice did (internal to the tick).
#[cfg(feature = "doc")]
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct BackfillSliceOutcome {
    docs: u32,
    inserted: u32,
    reaped: u32,
    steps: u32,
    units: u64,
}

/// What a tick has left to spend (ADR-0216 D16; ADR-0223 A1 rule 1): one
/// spent ends it.
#[cfg(feature = "doc")]
#[derive(Copy, Clone, Debug)]
pub(crate) struct TickLeft {
    docs: u32,
    steps: u32,
    units: u64,
}

#[cfg(feature = "doc")]
impl TickLeft {
    pub(crate) fn new(budget: BackfillBudget) -> TickLeft {
        TickLeft { docs: budget.max_docs, steps: budget.max_steps, units: WALK_TICK_CHARGES_MAX }
    }

    fn spent(&self) -> bool {
        // The plant: the units are never read.
        let units = self.units == 0 && !cfg!(inf_canary_walk_tick_uncharged);
        self.docs == 0 || self.steps == 0 || units
    }

    fn spend(&mut self, units: u64, out: &mut BackfillSliceOutcome) {
        self.units = self.units.saturating_sub(units);
        out.units += units;
    }
}

/// The registry's declarations after a sync, by id (ADR-0216 D7): each with
/// its position in the registry, and which positions have a job. The sync
/// finds a job's declaration by one binary search and a declaration's job by
/// one bit, so it is one pass of the jobs and one of the registry, not a scan
/// of one for each member of the other; the pick's turn asks which queued
/// indexes have a job here. A tick moves no declaration between its sync and
/// its last pick, so the positions hold for the tick.
struct JobDeclarations {
    /// `id << 32 | position`, ascending: the registry's own order when its
    /// indexes were declared in id order, which the sort then finds sorted.
    keys: [u64; INDEXES_PER_NODE_MAX],
    count: usize,
    /// Bit `position` set: that declaration has a job.
    with_job: u64,
}

impl JobDeclarations {
    fn new(registry: &IndexRegistry) -> JobDeclarations {
        let mut found = JobDeclarations { keys: [0; INDEXES_PER_NODE_MAX], count: 0, with_job: 0 };
        for (at, (spec, _)) in registry.iter_with_cell_state().enumerate() {
            // The registry refuses a 65th declaration, so a position is a bit.
            debug_assert!(at < INDEXES_PER_NODE_MAX, "a registry past its cap");
            if let Some(key) = found.keys.get_mut(at) {
                *key = u64::from(spec.id.0) << 32 | at as u64;
                found.count += 1;
            }
        }
        found.keys[..found.count].sort_unstable();
        found
    }

    /// The registry position of `id`'s declaration.
    fn position(&self, id: IndexId) -> Option<usize> {
        let keys = &self.keys[..self.count];
        let at = keys.binary_search_by(|key| ((key >> 32) as u32).cmp(&id.0)).ok()?;
        Some((keys[at] & u64::from(u32::MAX)) as usize)
    }

    /// The declaration at `position` has a job.
    fn note_job(&mut self, position: usize) {
        self.with_job |= 1u64.checked_shl(position as u32).unwrap_or(0);
    }

    fn position_has_job(&self, position: usize) -> bool {
        self.with_job.checked_shr(position as u32).is_some_and(|bits| bits & 1 == 1)
    }

    /// Whether the index `id` has a job.
    #[cfg(feature = "doc")]
    fn has_job(&self, id: IndexId) -> bool {
        self.position(id).is_some_and(|at| self.position_has_job(at))
    }
}

/// One tick's turns by store (ADR-0223 D16), on the stack. A store's turn is
/// worked out from its entries once, at the first pick that meets one of its
/// jobs, and again only after its own slice, since a walk that begins, ends
/// or parks there moves its store's turn alone. A pick reads each job's turn
/// here, so a tick costs one pass of a store's entries a slice, not one a job
/// the pick scans. A store takes its slot when a pick first meets one of its
/// jobs, given to all of them in one pass of the jobs: a tick pays that pass
/// for each store its picks meet, not a search for each job it holds.
#[cfg(feature = "doc")]
struct TurnMemo {
    /// Each job's store, by the job's position.
    ns_of: [NsId; INDEXES_PER_NODE_MAX],
    /// Each job's slot in `turns`, by the job's position; `NO_SLOT` until a
    /// pick meets a job of its store.
    slot_of: [u8; INDEXES_PER_NODE_MAX],
    len: usize,
    /// The stores' turns by slot, once worked out: each written by `set`
    /// alone, and every job of a store reads its store's one slot.
    turns: [Option<StoreTurn>; INDEXES_PER_NODE_MAX],
    slots: usize,
}

#[cfg(feature = "doc")]
const NO_SLOT: u8 = u8::MAX;

#[cfg(feature = "doc")]
impl TurnMemo {
    fn new(jobs: &[BackfillJob]) -> TurnMemo {
        // A job is one an index, and the registry refuses a 65th declaration.
        debug_assert!(jobs.len() <= INDEXES_PER_NODE_MAX, "a job list past the registry's cap");
        let mut memo = TurnMemo {
            ns_of: [NsId(0); INDEXES_PER_NODE_MAX],
            slot_of: [NO_SLOT; INDEXES_PER_NODE_MAX],
            len: 0,
            turns: [None; INDEXES_PER_NODE_MAX],
            slots: 0,
        };
        for (ns, job) in memo.ns_of.iter_mut().zip(jobs) {
            *ns = job.ns;
            memo.len += 1;
        }
        memo
    }

    /// The turn of the store of the job at `pos`, once worked out.
    fn turn(&self, pos: usize) -> Option<StoreTurn> {
        let slot = *self.slot_of.get(pos)?;
        *self.turns.get(usize::from(slot))?
    }

    /// Writes the turn of the store of the job at `pos`. Its store's first
    /// write takes a slot for every job of that store, so a slice's reset
    /// reaches each of them.
    fn set(&mut self, pos: usize, turn: Option<StoreTurn>) {
        let Some(&slot) = self.slot_of.get(pos) else { return };
        let slot = if slot == NO_SLOT { self.take_slot(pos) } else { slot };
        if let Some(memo) = self.turns.get_mut(usize::from(slot)) {
            *memo = turn;
        }
    }

    /// A slot for the store of the job at `pos`, given to each of its jobs.
    fn take_slot(&mut self, pos: usize) -> u8 {
        // At most one slot a job, so `slots` < 64.
        debug_assert!(self.slots < INDEXES_PER_NODE_MAX, "a slot past the job list's cap");
        let slot = self.slots as u8;
        self.slots += 1;
        let ns = self.ns_of[pos];
        for (job_ns, job_slot) in self.ns_of[..self.len].iter().zip(&mut self.slot_of) {
            // The plant: the slot is the met job's alone, so a slice's reset
            // misses its store's other jobs.
            let planted = cfg!(inf_canary_turn_slot_per_job);
            if *job_ns == ns && !planted {
                *job_slot = slot;
            }
        }
        self.slot_of[pos] = slot;
        slot
    }

    /// The job at `pos` left the list: those after it move down.
    fn remove(&mut self, pos: usize) {
        if pos < self.len {
            self.ns_of.copy_within(pos + 1..self.len, pos);
            self.slot_of.copy_within(pos + 1..self.len, pos);
            self.len -= 1;
        }
    }
}

#[cfg(feature = "doc")]
impl StoreMut<'_> {
    /// One budgeted walk slice for the walk `token` (ADR-0216 D14; ADR-0223
    /// A1): from `position`, a home group at a time, its documents in hash
    /// order, ahead of the last hash passed, one unit a hash. Each live
    /// document is measured (ADR-0223 D15), each expired one reaped (the
    /// `SCAN` semantics — keeps the ADR-0139 D2 physical-view invariant so
    /// post-convergence death removals always find their entries), a string
    /// passed over. After each unit and each group's end the slice reads, in
    /// this order: the walking index stopped (its own stop or a reap's hook),
    /// a kept index struck (the unit not passed), the cursor wrapped, a
    /// budget of `left` spent.
    pub(crate) fn idx_backfill_slice(
        &mut self,
        token: WalkToken,
        position: &mut WalkPosition,
        left: &mut TickLeft,
        now: Nanos,
    ) -> (SliceEnd, BackfillSliceOutcome) {
        debug_assert!(!self.idx.bracket_open(), "backfill slices never run inside a bracket");
        // A test's store spends fewer units a tick; the shipped one its row.
        left.units = left.units.min(self.idx.limits().walk_tick_units);
        let mut out = BackfillSliceOutcome::default();
        let mut units: Vec<(u64, inf_alloc::ArenaAddr)> = Vec::new();
        loop {
            let mask = self.index.group_count() as u64 - 1;
            let group = position.group(mask);
            debug_assert!(group <= mask, "a walk's position: index past the table");
            self.walk_gather(group, position, &mut units);
            let mut at = 0;
            while at < units.len() {
                let hash = units[at].0;
                let run = units[at..].iter().take_while(|&&(h, _)| h == hash).count();
                // The plant: one unit a document, so two of one hash split.
                let run = if cfg!(inf_canary_walk_unit_split) { 1 } else { run };
                let members = units[at..at + run].iter().map(|&(_, addr)| addr);
                let unit = walk_unit(hash, members, |addr| {
                    self.walk_member(token, addr, now, left, &mut out)
                });
                at += run;
                // The reap's check: a hook that parked the walking index
                // leaves its unit passed. The plant: it is not read.
                if !self.idx.walking(token) && !cfg!(inf_canary_reaped_walk_ends) {
                    return (SliceEnd::Stopped, out);
                }
                match unit {
                    UnitEnd::Stopped => return (SliceEnd::Stopped, out),
                    UnitEnd::Struck => return (SliceEnd::Struck, out),
                    UnitEnd::Passed(passed) => position.advance(passed),
                }
                if at < units.len() && left.spent() {
                    return (SliceEnd::Budget, out);
                }
            }
            out.steps += 1;
            left.steps = left.steps.saturating_sub(1);
            if position.next_group(mask) {
                return (SliceEnd::Wrapped, out);
            }
            if left.spent() {
                return (SliceEnd::Budget, out);
            }
        }
    }

    /// The home group `group`'s records ahead of `position`, as `(hash,
    /// addr)` in hash order (ADR-0223 A1 rule 2).
    fn walk_gather(
        &self,
        group: u64,
        position: &WalkPosition,
        units: &mut Vec<(u64, inf_alloc::ArenaAddr)>,
    ) {
        units.clear();
        let (arena, hasher) = (&self.arena, self.cfg.hasher);
        let hashed = core::cell::Cell::new(0);
        self.index.scan_home_group(
            group as usize,
            |addr| {
                hashed.set(hasher.hash(record_at(arena, addr).key()));
                hashed.get()
            },
            |addr| units.push((hashed.get(), addr)),
        );
        units.retain(|&(hash, _)| !position.behind(hash));
        // The plant: the group is walked in slot order.
        if !cfg!(inf_canary_walk_group_unsorted) {
            units.sort_unstable_by_key(|&(hash, _)| hash);
        }
    }

    /// One member of a unit: an expired record reaped, a string passed over,
    /// a document measured. Each spends its units of `left`.
    fn walk_member(
        &mut self,
        token: WalkToken,
        addr: inf_alloc::ArenaAddr,
        now: Nanos,
        left: &mut TickLeft,
        out: &mut BackfillSliceOutcome,
    ) -> MemberEnd {
        if !self.idx.walking(token) {
            return MemberEnd::Stopped;
        }
        let view = record_at(&self.arena, addr);
        let (hash, len) = (self.hash_key(view.key()), view.encoded_len());
        if view.is_expired(now) {
            let death = retained_cause!(self.lend, Expiry, self.free_record(hash, addr, len));
            self.note_reap_lazy();
            out.reaped += 1;
            // A record reaped weighs its 20 units, its hook's charges and the
            // entries the hook offered its trees (ADR-0223 A1 rule 1).
            left.spend(death.reap_units(), out);
            return MemberEnd::Reaped;
        }
        if view.type_tag() != TypeTag::JsonDoc {
            return MemberEnd::Skipped; // strings never enter an index (sparse).
        }
        let tape_bytes = self.json_canonical_len(view) as usize;
        let max_matches = self.cfg.doc_max_path_matches;
        let CellStore { arena, docs, idx, .. } = &mut *self.store;
        let Some(root) = crate::doc::doc_root_at(arena, docs, addr, len) else {
            debug_assert!(false, "a JsonDoc record always has a root");
            return MemberEnd::Skipped;
        };
        let walked = idx.walk_doc(token, hash, (root, tape_bytes), max_matches);
        out.docs += 1;
        out.inserted += walked.fresh;
        left.docs = left.docs.saturating_sub(1);
        left.spend(walked.charges + walked.entries.units(), out);
        match (self.idx.walking(token), walked.struck) {
            (false, _) => MemberEnd::Stopped,
            (true, true) => MemberEnd::Struck,
            (true, false) => MemberEnd::Measured,
        }
    }
}

impl Keyspace {
    /// One budgeted backfill MAINTAIN tick (ADR-0216 D16): sync jobs from
    /// the registry (create / rebuild-reset / drop), then spend the
    /// budget on walking jobs, rotating at tick end so no job
    /// starves. **Serving cells only** — callers must not tick while
    /// boot replay runs (replay maintains nothing by default, ADR-0139
    /// D7, so a walk over a half-replayed store would go stale
    /// silently; the plane gates on recovery completion).
    ///
    /// Completion (ADR-0216 D7): store materialized → the walk ends, its
    /// entry `Converged` → cell machine `Ready` — publication to the
    /// `IndexBoard` is the plane's half (it owns the cell id and the board).
    pub fn idx_backfill_tick(&mut self, now: Nanos, budget: BackfillBudget) -> BackfillTickStats {
        let mut stats = BackfillTickStats::default();
        // Step (1)'s restarts, before the sync and the pick (ADR-0227 D16
        // relies on it): a requeued copy is the closed first in its turn.
        // Every declaration's store, not only those with a job: a copy a
        // sidecar seeded, or one whose job ended, owes its restart too
        // (ADR-0216 D5). A store with no loss answers at its `lost` mask.
        #[cfg(feature = "doc")]
        for at in 0..self.idx_registry().len() {
            let Some(ns) = self.idx_registry().spec_at(at).map(|spec| spec.ns) else { break };
            if let Some((mut store, issuer, registry)) = self.store_issuer_registry(ns) {
                // Each copy requeued takes its cell machine back to
                // `Backfilling` in the same step (ADR-0216 D5).
                stats.restarts += store.idx_mut().restart_owed(issuer, &mut |id| {
                    let restarted = registry.restart_cell(id);
                    debug_assert!(restarted.is_ok(), "an attached index is registered");
                });
            }
        }
        let declarations = self.idx_backfill_sync();
        #[cfg(feature = "doc")]
        {
            let mut left = TickLeft::new(budget);
            let mut last = None;
            let mut turns = TurnMemo::new(&self.backfill);
            let staged = self.idx_log.staged;
            // Each slice passes a unit or a group, parks its walk or ends it,
            // or spends a budget: this is what terminates the loop.
            while !left.spent() {
                let Some((pos, token)) = self.idx_backfill_pick(&mut turns, &declarations) else {
                    break;
                };
                stats.picks += 1 + self.idx_backfill_repick(&declarations);
                last = Some(pos);
                let (ns, id) = (self.backfill[pos].ns, self.backfill[pos].id);
                let mut position = core::mem::take(&mut self.backfill[pos].position);
                let Some(mut store) = self.backfill_store(ns) else {
                    debug_assert!(false, "the pick materialized the job's store");
                    break;
                };
                let (end, out) = store.idx_backfill_slice(token, &mut position, &mut left, now);
                // A walk that ends `Ready` is one whose slice wrapped under its
                // token; a stopped one is parked (ADR-0223 A1 rule 3).
                let ended = end == SliceEnd::Wrapped
                    && store.idx_mut().walk_ends(id, token, staged) == WalkEnd::Converged;
                // The slice moved its own store's turn alone.
                turns.set(pos, None);
                stats.docs_scanned += u64::from(out.docs);
                stats.entries_inserted += u64::from(out.inserted);
                stats.reaped += u64::from(out.reaped);
                stats.steps += out.steps;
                stats.charges += out.units;
                let job = &mut self.backfill[pos];
                job.position = position;
                job.docs_scanned += u64::from(out.docs);
                job.entries_inserted += u64::from(out.inserted);
                // A walk that ended Ready alone (ADR-0216 D7); a stopped
                // one is parked, and the next in its store's turn may begin.
                // A copy installed under a cell already `Ready` walks without
                // leaving it: no edge moves at its end. A restart is not one:
                // it took the machine back to `Backfilling` (ADR-0216 D5).
                if ended {
                    if self.idx_registry().cell_state(id) == Some(IndexState::Backfilling) {
                        self.idx_registry_mut()
                            .set_cell_state(id, IndexState::Ready)
                            .expect("Backfilling → Ready is an ADR-0075 D3 edge");
                    }
                    stats.completed += 1;
                }
            }
            stats.cut = left.units == 0;
            // The rotation moves past the last job picked, so the next tick
            // starts from the job after it (ADR-0216 D16).
            if let Some(pos) = last {
                let len = self.backfill.len();
                self.backfill.rotate_left((pos + 1) % len.max(1));
            }
        }
        #[cfg(not(feature = "doc"))]
        let _ = (now, budget, declarations);
        (stats.parked, stats.active) = self.idx_backfill_settle();
        self.idx_backfill_note_totals(&stats);
        stats
    }

    /// The owning store of a job, materialized: an index on an unwritten
    /// namespace still converges (the bracket's own precedent). `None` once
    /// the namespace vanished.
    #[cfg(feature = "doc")]
    fn backfill_store(&mut self, ns: NsId) -> Option<StoreMut<'_>> {
        if ns.0 < FIRST_NAMED_NS_ID {
            Some(self.db_mut(ns.0 as usize))
        } else {
            self.ns_store_mut(ns)
        }
    }

    /// The first job, in rotation, that is walking, or is queued and its
    /// store's turn, whose walk this begins (ADR-0223 D16): its position and
    /// its walk's token. `None` ends the tick, so the pick cannot spin.
    #[cfg(feature = "doc")]
    fn idx_backfill_pick(
        &mut self,
        turns: &mut TurnMemo,
        declarations: &JobDeclarations,
    ) -> Option<(usize, WalkToken)> {
        let mut pos = 0;
        while pos < self.backfill.len() {
            let (ns, id) = (self.backfill[pos].ns, self.backfill[pos].id);
            let turn = match turns.turn(pos) {
                Some(turn) => {
                    // A turn read is its store's turn now: only a walk of that
                    // store, begun, ended or parked, moves it, and its slice
                    // resets the slot.
                    debug_assert_eq!(
                        self.existing_store(ns).map(|s| s.idx.turn(|id| declarations.has_job(id))),
                        Some(turn),
                        "a store's turn read stale from the memo"
                    );
                    turn
                }
                None => {
                    let Some(store) = self.backfill_store(ns) else {
                        // The namespace vanished; the registry sync retires
                        // the entry — drop the job now.
                        self.backfill.remove(pos);
                        turns.remove(pos);
                        continue;
                    };
                    let turn = store.idx.turn(|id| declarations.has_job(id));
                    turns.set(pos, Some(turn));
                    turn
                }
            };
            if let Some(token) = turn.walk_of(id) {
                return Some((pos, token));
            }
            if turn.begins(id) {
                let mut store = self.backfill_store(ns)?;
                let WalkBegin::Began(token) = store.idx_mut().begin_walk(id) else { return None };
                self.backfill[pos].position = WalkPosition::default();
                return Some((pos, token));
            }
            pos += 1;
        }
        None
    }

    /// The picks a slice makes past its first: none, since a tick works out
    /// each store's turn once a slice (ADR-0223 D16). The plant: the pick
    /// runs once a job, each time from turns worked out afresh, and finds the
    /// job it found first again.
    #[cfg(feature = "doc")]
    fn idx_backfill_repick(&mut self, declarations: &JobDeclarations) -> u32 {
        let mut again = 0;
        if cfg!(inf_canary_pick_per_job) {
            for _ in 1..INDEXES_PER_NODE_MAX {
                let mut afresh = TurnMemo::new(&self.backfill);
                again += u32::from(self.idx_backfill_pick(&mut afresh, declarations).is_some());
            }
        }
        again
    }

    /// The walks parked on the jobs' stores since the last tick took them,
    /// and the jobs still owed a walk, walking or queued: one pass of the
    /// jobs after the slices, each job's store found once. A park between
    /// ticks and one in a slice are the same tick's either way.
    fn idx_backfill_settle(&mut self) -> (u32, u32) {
        #[cfg(feature = "doc")]
        {
            let (mut parked, mut active) = (0, 0);
            for at in 0..self.backfill.len() {
                let (ns, id) = (self.backfill[at].ns, self.backfill[at].id);
                let state = self.existing_store_mut(ns).and_then(|mut store| {
                    parked += store.idx_mut().take_parked();
                    store.idx.state(id)
                });
                let phase = phase_of(state);
                active +=
                    u32::from(matches!(phase, BackfillPhase::Walking | BackfillPhase::Queued));
            }
            (parked, active)
        }
        // Slices are doc-gated: no walk parks, and every job is queued.
        #[cfg(not(feature = "doc"))]
        (0, self.backfill.len() as u32)
    }

    /// A job's phase, its attach entry's state read (ADR-0223 table 2): a
    /// job of a store not yet materialized is queued.
    fn job_phase(&self, job: &BackfillJob) -> BackfillPhase {
        #[cfg(feature = "doc")]
        {
            phase_of(self.idx_phase(job.ns, job.id))
        }
        #[cfg(not(feature = "doc"))]
        {
            let _ = job;
            BackfillPhase::Queued
        }
    }

    /// Reconciles the job list against the registry — the one place
    /// jobs are created or retired (ADR-0216 D7, D16):
    ///
    /// - entry gone / catalog `dropping` / generation moved (rebuild) ⇒
    ///   the job is dropped (a rebuild's fresh job restarts at zero —
    ///   old-generation evaluations must never enter a new-generation
    ///   tree, ADR-0216 D15);
    /// - `published` jobs retire once the catalog flips `ready`;
    /// - cell state `declared`/`backfilling`, or a queued attach entry,
    ///   without a job ⇒ a job is created, flipping `declared →
    ///   backfilling` at both scopes (the ADR-0216 D7 local start edge).
    ///   Every way into `Queued` (a `CREATE`'s apply, a boot's seed, a
    ///   store's materialization, a requeue) so has its walk at the pick.
    ///
    /// A park needs no scan: the phase is the entry's, and the stores'
    /// parked counts are taken after the slices. Answers the declarations
    /// by id, each job's noted, for the tick's picks.
    fn idx_backfill_sync(&mut self) -> JobDeclarations {
        let mut declarations = JobDeclarations::new(self.idx_registry());
        let mut jobs = core::mem::take(&mut self.backfill);
        jobs.retain(|job| {
            let Some(at) = declarations.position(job.id) else { return false };
            let keeps = self.job_keeps(job, at);
            if keeps {
                declarations.note_job(at);
            }
            keeps
        });
        self.backfill = jobs;
        let indexes = self.idx_registry();
        let missing: Vec<(usize, NsId, IndexId, u64, bool)> = indexes
            .iter_with_cell_state()
            .enumerate()
            // A declaration with a job is read first: it reads no store.
            .filter(|&(at, _)| !declarations.position_has_job(at))
            .filter(|(_, (spec, _))| spec.state != IndexState::Dropping)
            .filter(|&(_, (spec, cell))| self.walk_owed(spec.ns, spec.id, cell))
            .map(|(at, (spec, cell))| {
                (at, spec.ns, spec.id, spec.generation, cell == IndexState::Declared)
            })
            .collect();
        for (at, ns, id, generation, declared) in missing {
            if declared {
                self.idx_registry_mut()
                    .set_cell_state(id, IndexState::Backfilling)
                    .expect("Declared → Backfilling is an ADR-0075 D3 edge");
                if self
                    .idx_registry()
                    .get_by_id(id)
                    .is_some_and(|s| s.state == IndexState::Declared)
                {
                    self.idx_registry_mut()
                        .set_catalog_state(id, IndexState::Backfilling)
                        .expect("Declared → Backfilling is an ADR-0075 D3 edge");
                }
            }
            self.backfill.push(BackfillJob {
                ns,
                id,
                generation,
                #[cfg(feature = "doc")]
                position: WalkPosition::default(),
                docs_scanned: 0,
                entries_inserted: 0,
            });
            declarations.note_job(at);
        }
        declarations
    }

    /// Whether `job` stays: its declaration, at registry position `at`, is
    /// live and of its generation, and is not one this cell published and
    /// the catalog flipped `ready`. The catalog is read before the phase,
    /// which finds the job's store.
    fn job_keeps(&self, job: &BackfillJob, at: usize) -> bool {
        let Some(spec) = self.idx_registry().spec_at(at) else { return false };
        debug_assert_eq!(spec.id, job.id, "the declaration found is the job's");
        if spec.state == IndexState::Dropping || spec.generation != job.generation {
            return false;
        }
        !(spec.state == IndexState::Ready && self.job_phase(job) == BackfillPhase::Published)
    }

    /// Whether `(ns, id)`, its cell machine at `cell`, owes a walk: its cell
    /// machine is not yet `Ready`, or its copy here is queued (installed or
    /// requeued under a cell already `Ready`: a store materialized after its
    /// index, a restart).
    fn walk_owed(&self, ns: NsId, id: IndexId, cell: IndexState) -> bool {
        if matches!(cell, IndexState::Declared | IndexState::Backfilling) {
            return true;
        }
        #[cfg(feature = "doc")]
        {
            self.idx_phase(ns, id) == Some(AttachState::Queued)
        }
        #[cfg(not(feature = "doc"))]
        {
            let _ = (ns, id);
            false
        }
    }

    /// Progress rows for every live build on this cell (ADR-0216 D19).
    pub fn idx_backfill_progress(&self) -> Vec<BackfillProgress> {
        self.backfill
            .iter()
            .map(|job| BackfillProgress {
                ns: job.ns,
                id: job.id,
                generation: job.generation,
                phase: self.job_phase(job),
                docs_scanned: job.docs_scanned,
                entries_inserted: job.entries_inserted,
            })
            .collect()
    }

    /// The INFO fold (phase counts + cumulative walk totals).
    pub fn idx_backfill_info(&self) -> BackfillInfo {
        let mut info = self.backfill_totals();
        for job in &self.backfill {
            match self.job_phase(job) {
                BackfillPhase::Queued => info.queued += 1,
                BackfillPhase::Walking => info.walking += 1,
                BackfillPhase::Parked => info.parked += 1,
                BackfillPhase::Published => info.published += 1,
            }
        }
        info
    }

    /// The board slot for `id`: its rank among live catalog ids on this
    /// cell (ADR-0216 D17 — derived, never stored; every cell computes
    /// the same rank from the same replicated declaration set, and boot
    /// re-derives it from the seeded catalog). Always < `INDEX_SLOTS`.
    pub fn idx_slot_of(&self, id: IndexId) -> Option<usize> {
        self.idx_slot_ranks().slot(id)
    }

    /// The rank domain, once a MAINTAIN tick for its three reads below:
    /// live catalog ids ascending, on the stack (ADR-0216 D17).
    pub fn idx_slot_ranks(&self) -> IdxSlotRanks {
        let mut ranks = IdxSlotRanks { ids: [0; INDEXES_PER_NODE_MAX], count: 0 };
        for spec in self.idx_registry().iter() {
            // The registry refuses a 65th declaration.
            debug_assert!(ranks.count < INDEXES_PER_NODE_MAX, "a registry past its cap");
            if let Some(id) = ranks.ids.get_mut(ranks.count) {
                *id = spec.id.0;
                ranks.count += 1;
            }
        }
        ranks.ids[..ranks.count].sort_unstable();
        ranks
    }

    /// `(slot, generation)` for every index this cell has completed —
    /// the plane publishes these to the `IndexBoard` **every** MAINTAIN
    /// tick (ADR-0216 D7: republication makes D17's rank drift
    /// self-healing).
    pub fn idx_ready_reports<'a>(
        &'a self,
        ranks: &'a IdxSlotRanks,
    ) -> impl Iterator<Item = (usize, u64)> + 'a {
        self.idx_registry()
            .iter()
            .filter(|spec| spec.state != IndexState::Dropping)
            .filter(|spec| self.idx_registry().cell_state(spec.id) == Some(IndexState::Ready))
            .filter(|spec| self.idx_word_reported(spec.ns, spec.id))
            .filter_map(|spec| ranks.slot(spec.id).map(|slot| (slot, spec.generation)))
    }

    /// The word's filter beyond the cell machine (ADR-0227 D21 rule 5): a
    /// copy that exists reports only converged, open and synced.
    fn idx_word_reported(&self, ns: NsId, id: IndexId) -> bool {
        #[cfg(feature = "doc")]
        {
            self.idx_word_stands(ns, id).unwrap_or(true)
        }
        #[cfg(not(feature = "doc"))]
        {
            let _ = (ns, id);
            true
        }
    }

    /// Every index catalog-`Ready` on this cell whose `hint` — the
    /// generation the catalog writer has made durably `Ready` at that slot —
    /// is not its own: the readiness deltas cell 0 sends, each MAINTAIN tick
    /// until the hint names it (ADR-0216 D20). One compare of a hint word a
    /// record, and nothing allocated.
    pub fn idx_ready_unconfirmed<'a>(
        &'a self,
        ranks: &'a IdxSlotRanks,
        hint: impl Fn(usize) -> u64 + 'a,
    ) -> impl Iterator<Item = IndexPair> + 'a {
        self.idx_registry()
            .iter()
            .filter(|spec| spec.state == IndexState::Ready)
            .filter(move |spec| {
                ranks.slot(spec.id).is_some_and(|slot| hint(slot) != spec.generation)
            })
            .map(|spec| IndexPair { id: spec.id, generation: spec.generation })
    }

    /// `(id, slot, generation)` for every catalog entry still
    /// `backfilling` — the plane's ADR-0216 D7 flip candidates: observe
    /// `fleet_ready(slot, generation)` and transition the local catalog
    /// entry to `ready`. A flip moves no id, so `ranks` stays the tick's.
    pub fn idx_fleet_candidates(&self, ranks: &IdxSlotRanks) -> Vec<(IndexId, usize, u64)> {
        self.idx_registry()
            .iter()
            .filter(|spec| spec.state == IndexState::Backfilling)
            .filter_map(|spec| ranks.slot(spec.id).map(|slot| (spec.id, slot, spec.generation)))
            .collect()
    }
}
