//! Blob-extent reference counting (M4-S17, ADR-0061 D4–D6) — the
//! cell-local bookkeeping for out-of-line values.
//!
//! `refcount(E)` ≡ the number of live records whose extent reference
//! names `E` ≡ the number of **reference-map** entries naming `E`. The
//! map (`record address → {extent id, value len}`, one entry per live
//! extent-carrying record) is the RAM-resident identity that lets a
//! *cold* record's death name its extent without a disk read (§3.3
//! forbids the read; the S02 hash sidecar solves the same problem for
//! keys). All state is per-cell, single-owner, no atomics (L1); the map
//! is a named L5 term with no cap of its own: one entry a live
//! extent-carrying record, whose extent holds 8 KiB of the device at least
//! (a header block and a frame), so at most the namespace's extent bytes
//! over 8 KiB. `DISK-BUDGET / BLOB-THRESHOLD` is no bound: either key may be
//! lowered under what is stored, and a boot's extents ask neither
//! (ADR-0257 D2).
//!
//! Lifecycle sites (ADR-0061 D4): births at `insert_extent`/
//! `update_extent`/`replay_upsert_extent`; deaths ride the `note_death`
//! routing (the S06/S14 choke point) on its unconditional side;
//! compaction **moves** the entry before the old address dies — the
//! count never dips or spikes across a relocation. Reclaim gates on the
//! killing record's WAL durability, not on checkpoints (deaths are
//! logged; ADR-0061 D5), then on the plane's in-flight read pins.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use inf_log::blob::{ExtentId, LifeExtentId, StartExtentIds};

use crate::tiered_recover::IdChunks;

/// Default out-of-line threshold: exactly the u24 inline ceiling, so the
/// default changes no existing value's path (ADR-0061 D1). Values at or
/// above it must take the extent path.
pub const BLOB_THRESHOLD_DEFAULT: u32 = 1 << 24;
/// Default hard cap on one value (everything has a limit; the S17
/// budget row is proven at exactly this size).
pub const BLOB_MAX_BYTES_DEFAULT: u64 = 1 << 30;
/// Default unlink candidates one MAINTAIN reclaim slice hands the plane
/// (M4-S18): each candidate is one syscall-class unlink, so the bound
/// keeps a slice's wall time flat regardless of backlog depth — the
/// queue is stamp-ordered and a slice pops at most `max` from its front
/// (F-L04-11) — the backlog itself stays visible as `blob_reclaimable`.
/// A plane budget, not an `INF.NS` key (the `EvictBudget` class of bound).
pub const BLOB_RECLAIM_PER_SLICE_DEFAULT: usize = 8;

/// Per-namespace blob routing bounds (ADR-0061 D1). Construction
/// parameters until S19's `INF.NS` ADR ships the knob (`BLOB-THRESHOLD`
/// reserved; the plan's cut line allows the knob to slip to v0.4.1 —
/// the mechanism may not).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BlobConfig {
    /// Values with `len >= threshold_bytes` store out of line.
    pub threshold_bytes: u32,
    /// Hard per-value cap — beyond it the write refuses typed.
    pub max_bytes: u64,
}

impl Default for BlobConfig {
    fn default() -> BlobConfig {
        BlobConfig { threshold_bytes: BLOB_THRESHOLD_DEFAULT, max_bytes: BLOB_MAX_BYTES_DEFAULT }
    }
}

/// A namespace's `BLOB-THRESHOLD` as one command read it (ADR-0255 D2):
/// once, at its head, and kept, the store's own test included, so a key
/// lowered while a command waits changes nothing for that command as long as
/// the tail takes its record (ADR-0255 A2).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BlobThreshold(u32);

impl BlobThreshold {
    /// Whether a value of `len` bytes is stored in an extent.
    #[inline]
    pub fn takes_extent(self, len: usize) -> bool {
        len >= self.bytes()
    }

    /// The least length stored in an extent.
    #[inline]
    pub fn bytes(self) -> usize {
        self.0 as usize
    }
}

impl BlobConfig {
    /// The threshold, for one command to keep.
    #[inline]
    pub fn threshold(&self) -> BlobThreshold {
        BlobThreshold(self.threshold_bytes)
    }

    /// Panics on nonsense bounds (config validation is loud — the
    /// `CompactionConfig` posture).
    pub fn validate(&self) {
        assert!(self.threshold_bytes > 0, "a zero blob threshold routes every value out of line");
        assert!(
            self.max_bytes >= u64::from(self.threshold_bytes),
            "the value cap sits at or above the threshold"
        );
    }
}

/// One live extent's aggregate: how many live records reference it and
/// the value length its header declares (accounting; restore-checked).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct ExtentEntry {
    refs: u64,
    len: u64,
}

/// Why a reclaim candidate is eligible (ADR-0096 D1) — the plane's
/// disposal dispatches on it: a refcount-proven death unlinks; a
/// boot-listed orphan is probed and **quarantined** (renamed), never
/// unlinked in the life it booted in; a quarantined file re-listed by a
/// later boot — still unreferenced — unlinks its `.quarantine` twin.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ReclaimOrigin {
    /// Refcount reached zero in this life or replayed from the log
    /// (ADR-0061 D5) — the count is the proof; unlink as always.
    Death,
    /// Listed at boot, referenced by nothing after replay (ADR-0061 D6)
    /// — the verdict rests on one rebuilt map, so the disposal is
    /// probe-then-quarantine (ADR-0096 D2).
    BootOrphan,
    /// A `.quarantine` twin re-listed by this boot and still
    /// unreferenced — the second verdict (ADR-0096 D4).
    Quarantined,
}

/// One reclaim candidate handed to the plane: the extent id and the
/// provenance its disposal dispatches on (ADR-0096 D1).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ReclaimCandidate {
    /// The extent to dispose of.
    pub extent_id: u64,
    /// Why it is eligible — selects unlink vs quarantine vs
    /// second-verdict unlink.
    pub origin: ReclaimOrigin,
}

/// A reclaim candidate: refcount hit zero. `len` is the dead extent's
/// declared value length — its bytes stay on the device until the
/// unlink completes, so the disk-budget accounting (M4-S19, ADR-0062
/// D5) carries it through the queue. Boot-sweep orphans carry 0 (the
/// sweep lists names only — a bounded under-count that heals at their
/// unlink, disclosed).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Reclaimable {
    extent_id: u64,
    len: u64,
    origin: ReclaimOrigin,
}

/// The reclaim queue's hand-out order (F-L04-11): `stamp` is the WAL
/// epoch the killing record staged under (0 = durable by construction —
/// replayed, orphaned, or re-offered), `seq` keeps arrival order within
/// a stamp. Stamps arrive monotone (`stage_wal` epochs), so the set
/// eligible under any durable epoch is a prefix of this order and one
/// slice never examines past its `max`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ReclaimKey {
    stamp: u64,
    seq: u64,
}

/// Where a refcount-zero extent waits for its disposal: one place an id.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Waiting {
    /// No staged record covers its death yet: its arrival in `parked`.
    Parked(u64),
    /// Stamped, or seeded by the boot sweep: its key in `reclaimable`.
    Queued(ReclaimKey),
}

/// Observable blob-extent state (`INFO tiering` + the §3.3 zero-assert
/// lists — memory-mode namespaces have no table, hence all-zero).
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct ExtentStats {
    /// Extents currently referenced by at least one live record.
    pub live: u64,
    /// Value bytes those extents hold (declared lengths).
    pub live_bytes: u64,
    /// Extents allocated this life (ids handed out).
    pub created: u64,
    /// Extents whose unlink completed.
    pub reclaimed: u64,
    /// Stored records given an extent for their length: longer than half
    /// the ring their settings derive (ADR-0257 D2).
    pub long_to_extent: u64,
    /// Refcount-zero extents awaiting durability, pins, or unlink.
    pub reclaimable: u64,
    /// Reclaim work handed to the plane this life (slices).
    pub reclaim_slices: u64,
    /// Unlink failures deferred non-fatally (`blob_unlink_fail` — the
    /// candidate re-offers; the boot sweep re-drives after a crash).
    pub reclaim_deferred: u64,
    /// Boot orphans quarantined instead of unlinked (ADR-0096 D2 —
    /// header-valid files renamed to their `.quarantine` twin).
    pub quarantined: u64,
    /// Quarantined extents revived at boot because the replayed map
    /// references them (ADR-0096 D3 — a wrong orphan verdict healed;
    /// nonzero is the upstream-accounting falsifier signal).
    pub quarantine_revived: u64,
    /// Blob read-modify-write rewrites (ADR-0061 D7 — the doc-path cost
    /// counter, reserved at this seam; zero until doc-tiering wires).
    pub rmw_ops: u64,
    /// Device bytes the namespace's extents hold right now — live plus
    /// awaiting reclaim (M4-S19, ADR-0062 D5: a dead extent's bytes are
    /// on disk until its unlink completes, so the disk budget counts
    /// them). Boot-sweep orphans count 0 until unlinked (names-only
    /// listing — a bounded, disclosed under-count).
    pub disk_bytes: u64,
}

/// The per-namespace extent table: reference map + refcounts + the
/// stamped reclaim queue + the allocate-once id cursor.
#[derive(Default, Debug)]
pub struct ExtentRefs {
    /// record address (raw) → (extent id, value len) — ordered, so the
    /// checkpoint section emits in ascending address order for free.
    refs: BTreeMap<u64, (u64, u64)>,
    /// extent id → live aggregate. Ordered for deterministic iteration.
    extents: BTreeMap<u64, ExtentEntry>,
    /// Refcount-zero extents whose killing record has not staged yet —
    /// stamped with the WAL epoch at the next successful `stage_wal`
    /// (exact when the death's own effect stages next; conservative —
    /// deferral, never early release — under any other order). Keyed by
    /// arrival, so deaths stamp in the order they died; carries
    /// `(extent id, value len)` — the len rides the whole queue for the
    /// D5 disk accounting.
    parked: BTreeMap<u64, (u64, u64)>,
    /// Stamped candidates in hand-out order; `reclaim_work` pops at most
    /// `max` from the front under the plane's durable epoch.
    reclaimable: BTreeMap<ReclaimKey, Reclaimable>,
    /// extent id → where it waits, over `parked` and `reclaimable` both:
    /// the boot sweep's candidacy test and a replay revival's retraction
    /// in O(log n), never a walk of either.
    waiting: BTreeMap<u64, Waiting>,
    /// Arrival counter for `parked`'s keys and [`ReclaimKey::seq`].
    arrivals: u64,
    /// Candidates handed out and not yet confirmed or deferred, as
    /// `(extent id, value len, origin)`.
    in_reclaim: Vec<(u64, u64, ReclaimOrigin)>,
    /// Allocate-once cursor (ADR-0061 D1/D6): never reissued while any
    /// durable artifact can name the id. A life's ids alone (ADR-0257 D3).
    next_extent_id: LifeExtentId,
    stats: ExtentStats,
    /// Candidates a reclaim slice, a sweep candidacy test or a
    /// registration's retraction examined — the cost witness (test-only;
    /// shipped code pays nothing).
    #[cfg(test)]
    scan_steps: u64,
}

impl ExtentRefs {
    pub fn new() -> ExtentRefs {
        ExtentRefs::default()
    }

    /// Allocates the next extent id (the plane creates the file under
    /// it *before* the referencing record exists; a failed write
    /// quarantines the id — never reused, swept as an orphan).
    pub fn allocate_id(&mut self) -> LifeExtentId {
        self.stats.created += 1;
        // Canary: a client's extent takes the id after a start's.
        #[cfg(inf_canary_cursor_follows_starts)]
        if let Some((&id, _)) = self.extents.last_key_value()
            && LifeExtentId::of(ExtentId(id)).is_none()
        {
            return LifeExtentId::planted(ExtentId(id));
        }
        let id = self.next_extent_id;
        self.next_extent_id = id.next();
        id
    }

    /// Advances the cursor past an id observed from a durable artifact
    /// (0x05 restore, tag-9 image/tail replay, the directory listing). It
    /// passes over a start's, which no write of a life takes (ADR-0257 D3).
    pub fn note_observed_id(&mut self, extent_id: u64) {
        if let Some(seen) = LifeExtentId::of(ExtentId(extent_id)) {
            self.next_extent_id = self.next_extent_id.max(seen.next());
        }
    }

    /// Registers a live record's reference (birth site). Idempotent on
    /// the exact same entry (the walker's at-least-once duplicates);
    /// a *different* entry at a registered address is a lifecycle bug.
    pub fn register(&mut self, addr: u64, extent_id: u64, len: u64) {
        debug_assert!(len > 0, "an extent reference names at least one byte");
        self.note_observed_id(extent_id);
        // Retract a pending park (found by the DST sweep, 329/3000 seeds):
        // replay legitimately dips a count to zero and revives it — a
        // mid-walk mutation is captured twice (imaged by the fuzzy walk
        // AND re-covered by the tail, the ADR-0057 D4 rules), and the
        // displace-then-reapply pairing transiently zeroes the extent's
        // count between the two. A park latched at the dip must revoke at
        // re-registration or the boot sweep reclaims a live extent — the
        // same at-least-once physics that makes `replay_ref` idempotent
        // (D4 rule 3), applied to the reclaim queue.
        let _ = self.withdraw(extent_id);
        // Release-checked (F-L04-12): a candidate the plane holds is
        // being disposed of on this very slice — a revival here would
        // leave a live reference to an unlinked file.
        assert!(
            !self.in_reclaim.iter().any(|&(id, _, _)| id == extent_id),
            "a handed-out reclaim candidate re-registered (the plane may be unlinking it)"
        );
        match self.refs.insert(addr, (extent_id, len)) {
            None => {}
            Some(prev) => {
                assert_eq!(
                    prev,
                    (extent_id, len),
                    "an address re-registered with a different reference"
                );
                return; // exact duplicate — counted once
            }
        }
        let entry = self.extents.entry(extent_id).or_insert(ExtentEntry { refs: 0, len });
        debug_assert_eq!(entry.len, len, "one extent, one declared length");
        entry.refs += 1;
    }

    /// Moves a reference across a relocation (ADR-0061 D4): the count
    /// never changes — called **before** the old address's `note_death`,
    /// which then finds no entry and decrements nothing. Returns whether
    /// an entry moved (false for non-extent records — the caller checks
    /// the record tag first, this is the belt to that suspender).
    pub fn relocate(&mut self, old_addr: u64, new_addr: u64) -> bool {
        let Some(entry) = self.refs.remove(&old_addr) else {
            return false;
        };
        let prev = self.refs.insert(new_addr, entry);
        // Release-checked (F-L04-12): a clobbered reference would keep
        // its extent's count above zero forever — a silent disk leak.
        assert!(prev.is_none(), "relocation target already registered");
        true
    }

    /// Death site (rides `TieredTable::note_death`, unconditional side):
    /// removes the address's reference if it names an extent; a count
    /// reaching zero parks the extent for the durability stamp. Returns
    /// the extent id that hit zero, if any (tests assert on it).
    pub fn note_death(&mut self, addr: u64) -> Option<u64> {
        let (extent_id, len) = self.refs.remove(&addr)?;
        let Entry::Occupied(mut extent) = self.extents.entry(extent_id) else {
            unreachable!("a mapped reference has an extent")
        };
        // Release-checked (the F-L04-12 class): a wrapped count is an
        // extent that never reclaims.
        let refs = extent.get().refs.checked_sub(1).expect("refcount underflow");
        if refs > 0 {
            extent.get_mut().refs = refs;
            return None;
        }
        extent.remove();
        let arrival = self.next_arrival();
        self.place(extent_id, Waiting::Parked(arrival));
        self.parked.insert(arrival, (extent_id, len));
        Some(extent_id)
    }

    /// Stamps every parked extent with `wal_epoch` (called by
    /// `stage_wal` after a successful staging — the killing record is
    /// at or before this epoch, so `epoch ≤ durable` implies the death
    /// is durable; ADR-0061 D5).
    pub fn stamp(&mut self, wal_epoch: u64) {
        // Every staged write comes here, nearly always with nothing parked,
        // so the test reads one field. Bound: the parked deaths, four
        // ordered-map operations each.
        while !self.parked.is_empty() {
            self.stamp_oldest(wal_epoch);
        }
    }

    /// Queues the oldest parked death at the back of `stamp`'s arrival
    /// order; false when none is parked.
    fn stamp_oldest(&mut self, stamp: u64) -> bool {
        let Some((_, (extent_id, len))) = self.parked.pop_first() else { return false };
        self.waiting.remove(&extent_id);
        self.enqueue(extent_id, len, stamp, ReclaimOrigin::Death);
        true
    }

    /// The next place in arrival order.
    fn next_arrival(&mut self) -> u64 {
        let arrival = self.arrivals;
        self.arrivals += 1;
        arrival
    }

    /// Records where `extent_id` waits: the one insert into `waiting`.
    fn place(&mut self, extent_id: u64, place: Waiting) {
        // Release-checked: a twice-queued id is a double disposal.
        let prev = self.waiting.insert(extent_id, place);
        assert!(prev.is_none(), "an extent queued for reclaim twice");
    }

    /// Queues one candidate at the back of its stamp's arrival order.
    fn enqueue(&mut self, extent_id: u64, len: u64, stamp: u64, origin: ReclaimOrigin) {
        let key = ReclaimKey { stamp, seq: self.next_arrival() };
        self.place(extent_id, Waiting::Queued(key));
        self.reclaimable.insert(key, Reclaimable { extent_id, len, origin });
    }

    /// Retracts a parked death or a queued candidate (a replay revival) and
    /// answers its length; no-op when the id waits nowhere.
    fn withdraw(&mut self, extent_id: u64) -> Option<u64> {
        // Canary: the id's parked death is found by a walk of them all.
        if cfg!(inf_canary_extent_park_walk) {
            self.parked.retain(|_, &mut (id, _)| {
                #[cfg(test)]
                {
                    self.scan_steps += 1;
                }
                id != extent_id
            });
        }
        #[cfg(test)]
        {
            self.scan_steps += 1;
        }
        match self.waiting.remove(&extent_id) {
            Some(Waiting::Parked(arrival)) => self.parked.remove(&arrival).map(|(_, len)| len),
            Some(Waiting::Queued(key)) => self.reclaimable.remove(&key).map(|queued| queued.len),
            None => None,
        }
    }

    /// Takes a dead extent whose id is one of `ids` off the queue: its id
    /// and length, `None` with none left. A boot asks for the extents it
    /// made itself: no log record names one, so its unlink waits for no
    /// barrier and the caller makes it at once (ADR-0257 D2).
    pub(crate) fn take_dead_of(&mut self, ids: StartExtentIds) -> Option<(u64, u64)> {
        let (&extent_id, _) = self.waiting.range(ids.all()).next()?;
        let len = self.withdraw(extent_id);
        debug_assert!(len.is_some(), "a waiting extent is in its queue");
        self.stats.reclaimed += 1;
        Some((extent_id, len?))
    }

    /// Counts a stored record that took an extent for its length alone.
    pub(crate) fn note_long(&mut self) {
        self.stats.long_to_extent += 1;
    }

    /// Seeds the boot sweep (ADR-0061 D6, disposal per ADR-0096), whole:
    /// its three stages in order — the parked replay deaths stamped at 0
    /// (they were replayed *from* the log — durable by construction), the
    /// listed ids seeded, the quarantined ids seeded — each over its whole
    /// list. Returns the quarantined ids the replayed map references, for
    /// revival. The boot's recovery driver runs the same stages a batch a
    /// step ([`stamp_parked`](Self::stamp_parked),
    /// [`seed_listed`](Self::seed_listed),
    /// [`seed_quarantined`](Self::seed_quarantined)), so the queue takes its
    /// candidates in one order whatever the batches.
    pub fn sweep_seed(&mut self, listed: &[u64], quarantined: &[u64]) -> Vec<u64> {
        self.stamp_parked(usize::MAX);
        self.seed_listed(listed);
        let mut revive = IdChunks::new();
        self.seed_quarantined(quarantined, &mut revive);
        revive.to_vec()
    }

    /// The boot sweep seed's first stage, a batch (ADR-0061 D5, D6): stamps
    /// at most `max` parked replay deaths at 0, in park order, and answers
    /// how many. Each leaves the parked deaths as it is queued, so the next
    /// call resumes at the oldest left. Called after replay ends, before
    /// anything parks again: the ticket rebuild's deaths park after the
    /// stage, and the next `stage_wal` stamps them.
    pub fn stamp_parked(&mut self, max: usize) -> usize {
        let mut count = 0usize;
        // Bound: `max` parked deaths, four ordered-map operations each.
        while count < max && self.stamp_oldest(0) {
            count += 1;
        }
        count
    }

    /// Parked deaths the boot seed has not stamped yet.
    #[must_use]
    pub fn parked_unstamped(&self) -> usize {
        self.parked.len()
    }

    /// The boot sweep seed's second stage, over `listed` (a batch of the
    /// boot listing, in its order): every listed extent id not referenced
    /// by any live record is an orphan, immediately *eligible* (stamp 0 —
    /// nothing durable names it, by the replay that just completed) — typed
    /// `BootOrphan`, so the plane quarantines rather than unlinks. Advances
    /// the id cursor past everything listed.
    pub fn seed_listed(&mut self, listed: &[u64]) {
        // Bound: one candidacy probe and at most one enqueue per listed id.
        for &extent_id in listed {
            self.note_observed_id(extent_id);
            if self.sweep_candidate(extent_id) {
                // Orphans list by name only (D6 — no content reads at
                // boot), so their device bytes are unknown: len 0 is the
                // disclosed under-count that heals at unlink.
                self.enqueue(extent_id, 0, 0, ReclaimOrigin::BootOrphan);
            }
        }
    }

    /// The boot sweep seed's third stage, over `quarantined` (a batch of
    /// the `.quarantine` listing, in its order): a quarantined id still
    /// unreferenced is the second verdict (`Quarantined` — the plane
    /// unlinks its twin); one the replayed map *does* reference is counted
    /// and appended to `revive`, for the caller to rename back
    /// (ADR-0096 D3). Advances the id cursor past everything listed.
    pub fn seed_quarantined(&mut self, quarantined: &[u64], revive: &mut IdChunks) {
        // Bound: one map probe and one candidacy probe per listed id.
        for &extent_id in quarantined {
            self.note_observed_id(extent_id);
            if self.extents.contains_key(&extent_id) {
                self.stats.quarantine_revived += 1;
                revive.push(extent_id);
            } else if self.sweep_candidate(extent_id) {
                self.enqueue(extent_id, 0, 0, ReclaimOrigin::Quarantined);
            }
        }
    }

    /// True when a listed id is neither referenced nor already queued —
    /// the sweep's candidacy test: one index probe per id (F-L04-11;
    /// `in_reclaim` holds at most one slice, answered before any sweep).
    fn sweep_candidate(&mut self, extent_id: u64) -> bool {
        #[cfg(test)]
        {
            self.scan_steps += 1;
        }
        let live = self.extents.contains_key(&extent_id);
        let queued = self.waiting.contains_key(&extent_id)
            || self.in_reclaim.iter().any(|&(id, _, _)| id == extent_id);
        !live && !queued
    }

    /// Candidates examined so far (the F-L04-11 witness): a reclaim
    /// slice must examine at most `max + 1`, a boot sweep at most one
    /// per listed id.
    #[cfg(test)]
    fn scan_steps(&self) -> u64 {
        self.scan_steps
    }

    /// Hands the plane up to `max` disposal candidates whose killing
    /// record is durable (`stamp ≤ durable_epoch`), each typed with its
    /// [`ReclaimOrigin`] (ADR-0096 D1). The plane composes the
    /// in-flight read pin check (pins are runtime state the store never
    /// sees — the ADR-0059 D3 fence), dispatches the disposal on the
    /// origin, and answers each candidate via
    /// [`reclaim_done`](Self::reclaim_done),
    /// [`reclaim_quarantined`](Self::reclaim_quarantined), or
    /// [`reclaim_deferred`](Self::reclaim_deferred).
    ///
    /// Cost: at most `max` pops from the front of the stamp order plus
    /// one peek (F-L04-11) — never a walk of the backlog; the oldest
    /// eligible stamp hands out first, arrival order within a stamp.
    pub fn reclaim_work(&mut self, durable_epoch: u64, max: usize) -> Vec<ReclaimCandidate> {
        let mut out = Vec::with_capacity(max.min(self.reclaimable.len()));
        while out.len() < max {
            #[cfg(test)]
            {
                self.scan_steps += 1;
            }
            let Some(front) = self.reclaimable.first_entry() else { break };
            if front.key().stamp > durable_epoch {
                break;
            }
            let candidate = front.remove();
            self.waiting.remove(&candidate.extent_id);
            out.push(ReclaimCandidate { extent_id: candidate.extent_id, origin: candidate.origin });
            self.in_reclaim.push((candidate.extent_id, candidate.len, candidate.origin));
        }
        if !out.is_empty() {
            self.stats.reclaim_slices += 1;
        }
        out
    }

    /// Confirms one unlink (the file is gone; `statfs` sees the space). Returns
    /// the device bytes the file held.
    pub fn reclaim_done(&mut self, extent_id: u64) -> u64 {
        let at = self.in_reclaim.iter().position(|&(id, _, _)| id == extent_id);
        let at = at.expect("reclaim_done for a candidate reclaim_work handed out");
        let (_, len, _) = self.in_reclaim.swap_remove(at);
        self.stats.reclaimed += 1;
        inf_log::blob::extent_device_bytes(len)
    }

    /// Confirms one boot-orphan quarantine (ADR-0096 D2): the file left
    /// the reachable namespace by rename, not unlink — counted apart
    /// from `reclaimed` because the bytes are still on the device until
    /// a later boot's second verdict.
    pub fn reclaim_quarantined(&mut self, extent_id: u64) {
        let at = self.in_reclaim.iter().position(|&(id, _, _)| id == extent_id);
        let at = at.expect("reclaim_quarantined for a candidate reclaim_work handed out");
        self.in_reclaim.swap_remove(at);
        self.stats.quarantined += 1;
    }

    /// Returns one candidate after a non-fatal disposal failure
    /// (`blob_unlink_fail`): counted, re-offered next round with its
    /// origin intact; the boot sweep re-drives it after any crash
    /// (idempotent by construction).
    pub fn reclaim_deferred(&mut self, extent_id: u64) {
        let at = self.in_reclaim.iter().position(|&(id, _, _)| id == extent_id);
        let at = at.expect("reclaim_deferred for a candidate reclaim_work handed out");
        let (_, len, origin) = self.in_reclaim.swap_remove(at);
        self.stats.reclaim_deferred += 1;
        // Stamp 0: durable already — re-offered at the next slice's front.
        self.enqueue(extent_id, len, 0, origin);
    }

    /// The reference at `addr`, if that record stores out of line.
    #[must_use]
    pub fn reference_at(&self, addr: u64) -> Option<(u64, u64)> {
        self.refs.get(&addr).copied()
    }

    /// Device bytes of the extent that the record at `addr` alone references, 0
    /// where it has none or another record names it too: what the disk is given
    /// back once that record is displaced.
    #[must_use]
    pub fn sole_device_bytes_at(&self, addr: u64) -> u64 {
        let sole = self.refs.get(&addr).filter(|(id, _)| self.refcount(*id) == 1);
        sole.map_or(0, |&(_, len)| inf_log::blob::extent_device_bytes(len))
    }

    /// Device bytes of the extents that a record references. O(extents).
    #[must_use]
    pub fn live_disk_bytes(&self) -> u64 {
        let live = self.extents.values().map(|extent| extent.len);
        live.map(inf_log::blob::extent_device_bytes).fold(0, u64::saturating_add)
    }

    /// Whether a dead extent is still on the disk: its unlink comes by itself.
    #[must_use]
    pub fn unlinks_owed(&self) -> bool {
        !(self.parked.is_empty() && self.reclaimable.is_empty() && self.in_reclaim.is_empty())
    }

    /// Live refcount of one extent (0 = unreferenced).
    #[must_use]
    pub fn refcount(&self, extent_id: u64) -> u64 {
        self.extents.get(&extent_id).map_or(0, |e| e.refs)
    }

    /// Reference-map entries strictly below `watermark`, in ascending
    /// address order — the checkpoint 0x05 emission set (cold entries
    /// only; resident extent records ride tag-9 images).
    pub fn entries_below(&self, watermark: u64) -> impl Iterator<Item = (u64, u64, u64)> + '_ {
        self.refs.range(..watermark).map(|(&addr, &(extent_id, len))| (addr, extent_id, len))
    }

    /// [`entries_below`](Self::entries_below) resumed at `resume` — the
    /// multi-slice walk's cursor form (review of 2026-08-30, C4 /
    /// F-L03-01): the resume is an **address**, so a removal below it
    /// (foreground DEL/overwrite, compaction relocate) between two
    /// slices cannot shift what the next slice sees — the ordinal
    /// `.skip(n)` resume it replaces stepped over one live entry per
    /// below-cursor removal, and the boot sweep then unlinked the
    /// never-emitted extent.
    pub fn entries_from(
        &self,
        resume: u64,
        watermark: u64,
    ) -> impl Iterator<Item = (u64, u64, u64)> + '_ {
        self.refs.range(resume..watermark).map(|(&addr, &(extent_id, len))| (addr, extent_id, len))
    }

    /// Counts a blob read-modify-write rewrite (ADR-0061 D7 — reserved
    /// seam; doc-tiering wires the caller).
    pub fn note_rmw(&mut self) {
        self.stats.rmw_ops += 1;
    }

    /// Point-in-time observable state. `disk_bytes` walks the maps —
    /// O(extents), control plane, once per scrape/round (the L5 "counted
    /// term" rule beats a shadow counter that can drift).
    #[must_use]
    pub fn stats(&self) -> ExtentStats {
        use inf_log::blob::extent_device_bytes;
        let mut stats = self.stats;
        stats.live = self.extents.len() as u64;
        stats.live_bytes = self.extents.values().map(|e| e.len).fold(0, u64::saturating_add);
        stats.reclaimable =
            (self.parked.len() + self.reclaimable.len() + self.in_reclaim.len()) as u64;
        // This accounting feeds admission: overflow must report a full
        // device, never wrap small and manufacture budget headroom.
        stats.disk_bytes = self
            .extents
            .values()
            .map(|e| e.len)
            .chain(self.parked.values().map(|&(_, len)| len))
            .chain(self.reclaimable.values().map(|r| r.len))
            .chain(self.in_reclaim.iter().map(|&(_, len, _)| len))
            .map(extent_device_bytes)
            .fold(0, u64::saturating_add);
        stats
    }

    /// Total live reference-map entries (== live extent-carrying
    /// records; the L5 bound observable).
    #[must_use]
    pub fn reference_count(&self) -> usize {
        self.refs.len()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use proptest::test_runner::{TestCaseError, TestRunner};

    use super::*;

    /// What a displaced record gives back is asked of its own extent: none where
    /// another record names that one too, whatever was asked before.
    #[test]
    fn a_displaced_record_gives_back_the_extent_that_it_alone_names() {
        let mut refs = ExtentRefs::new();
        for (addr, id, len) in [(100, 7, 5_000), (200, 7, 5_000), (300, 8, 60_000)] {
            refs.register(addr, id, len);
        }
        let given = [100, 300, 200, 400].map(|addr| refs.sole_device_bytes_at(addr));
        let own = inf_log::blob::extent_device_bytes(60_000);
        assert_eq!(given, [0, own, 0, 0], "the shared one, its own, the shared one, inline");
    }

    #[test]
    fn device_accounting_never_wraps_across_reclaim_states() {
        let max_frames = (u128::from(u64::MAX) - inf_log::blob::BLOB_HEADER_BYTES as u128)
            / inf_log::tier::TIER_FRAME_BYTES as u128;
        let max_data = (max_frames * inf_log::tier::TIER_FRAME_DATA as u128) as u64;
        for state in 0..4 {
            let mut refs = ExtentRefs::new();
            refs.register(1, 1, max_data);
            refs.register(2, 2, 1);
            if state >= 1 {
                refs.note_death(1);
            }
            if state >= 2 {
                refs.stamp(1);
            }
            if state >= 3 {
                assert_eq!(refs.reclaim_work(1, 1).len(), 1);
            }
            assert_eq!(refs.stats().disk_bytes, u64::MAX, "state {state}");
        }
        let mut refs = ExtentRefs::new();
        refs.register(1, 1, max_data);
        refs.register(2, 2, max_data);
        assert_eq!(refs.stats().live_bytes, u64::MAX);
    }

    /// An overwritten record gives its extent's bytes back where it is the last to
    /// name it, and an extent's unlink is owed from its death to its reclaim's end.
    #[test]
    fn an_extent_is_displaced_by_its_last_reference_and_owed_until_it_is_gone() {
        let mut refs = ExtentRefs::new();
        assert!(!refs.unlinks_owed());
        refs.register(1, 7, 5_000);
        assert_eq!(refs.sole_device_bytes_at(1), inf_log::blob::extent_device_bytes(5_000));
        refs.register(2, 7, 5_000);
        assert_eq!([1, 2, 3].map(|at| refs.sole_device_bytes_at(at)), [0; 3], "two name it");
        assert_eq!(refs.live_disk_bytes(), inf_log::blob::extent_device_bytes(5_000), "once");
        refs.note_death(1);
        assert!(refs.sole_device_bytes_at(2) > 0 && !refs.unlinks_owed());
        refs.note_death(2);
        assert!(refs.unlinks_owed(), "parked");
        refs.stamp(1);
        assert!(refs.unlinks_owed(), "queued");
        assert_eq!(refs.reclaim_work(1, 1).len(), 1);
        assert!(refs.unlinks_owed(), "in hand");
        assert_eq!(refs.live_disk_bytes(), 0);
    }

    #[test]
    fn refcount_follows_the_reference_map_exactly() {
        // Goal: births increment, relocations move without touching the
        // count, deaths decrement, zero parks.
        let mut x = ExtentRefs::new();
        let e = x.allocate_id().id().0;
        x.register(100, e, 4096);
        assert_eq!(x.refcount(e), 1);
        assert!(x.relocate(100, 900));
        assert_eq!(x.refcount(e), 1, "relocation never changes the count");
        assert_eq!(x.note_death(100), None, "the old address no longer maps");
        assert_eq!(x.refcount(e), 1);
        assert_eq!(x.note_death(900), Some(e), "the real death zeroes the count");
        assert_eq!(x.refcount(e), 0);
        // Parked until a stamp; reclaimable only under a durable epoch.
        assert!(x.reclaim_work(u64::MAX, 8).is_empty(), "unstamped deaths never reclaim");
        x.stamp(7);
        assert!(x.reclaim_work(6, 8).is_empty(), "not durable yet");
        assert_eq!(
            x.reclaim_work(7, 8),
            vec![ReclaimCandidate { extent_id: e, origin: ReclaimOrigin::Death }]
        );
        let held = x.stats().disk_bytes;
        assert_eq!((x.reclaim_done(e), x.stats().disk_bytes), (held, 0), "what the file held");
        assert_eq!(x.stats().reclaimed, 1);
    }

    #[test]
    fn deferred_unlinks_reoffer_and_orphans_sweep() {
        let mut x = ExtentRefs::new();
        let e = x.allocate_id().id().0;
        x.register(50, e, 10);
        x.note_death(50);
        x.stamp(1);
        let death = ReclaimCandidate { extent_id: e, origin: ReclaimOrigin::Death };
        assert_eq!(x.reclaim_work(1, 8), vec![death]);
        x.reclaim_deferred(e);
        assert_eq!(
            x.reclaim_work(1, 8),
            vec![death],
            "a deferred candidate re-offers with its origin intact"
        );
        x.reclaim_done(e);
        // Orphans: listed on disk, referenced by nothing — typed
        // `BootOrphan`, so the plane quarantines them (ADR-0096 D2).
        let mut y = ExtentRefs::new();
        y.register(10, 3, 100);
        assert!(y.sweep_seed(&[2, 3, 9], &[]).is_empty(), "nothing to revive");
        let mut orphans = y.reclaim_work(0, 8);
        orphans.sort_unstable_by_key(|c| c.extent_id);
        assert_eq!(
            orphans,
            vec![
                ReclaimCandidate { extent_id: 2, origin: ReclaimOrigin::BootOrphan },
                ReclaimCandidate { extent_id: 9, origin: ReclaimOrigin::BootOrphan },
            ],
            "live extents never sweep; orphans carry boot provenance"
        );
        assert_eq!(
            y.allocate_id().id(),
            ExtentId(10),
            "the cursor advanced past everything listed"
        );
    }

    /// A start's ids, stored, listed or set aside, never move the cursor of
    /// the writes: a client's extent under one would be removed by the next
    /// start of that checkpoint.
    #[test]
    fn the_cursor_passes_over_a_starts_ids() {
        let ids = inf_log::blob::StartExtentIds::of(3).expect("31 bits");
        let mut x = ExtentRefs::new();
        x.register(10, ids.id(1).0, 100);
        x.sweep_seed(&[4, ids.id(2).0], &[ids.id(3).0]);
        assert_eq!(x.allocate_id().id(), ExtentId(5), "past the life's greatest alone");
        x.note_observed_id(LifeExtentId::LAST.id().0);
        assert_eq!(x.allocate_id(), LifeExtentId::LAST);
    }

    /// ADR-0096 D3/D4: a quarantined id the replayed map references is
    /// revived (and counted — the upstream-omission falsifier signal);
    /// one still unreferenced is the second verdict, unlinked through
    /// its own typed candidate.
    #[test]
    fn quarantined_ids_revive_when_referenced_and_unlink_on_the_second_verdict() {
        let mut x = ExtentRefs::new();
        x.register(10, 3, 100);
        let revive = x.sweep_seed(&[9], &[3, 7]);
        assert_eq!(revive, vec![3], "the referenced quarantined id revives");
        assert_eq!(x.stats().quarantine_revived, 1);
        let mut work = x.reclaim_work(0, 8);
        work.sort_unstable_by_key(|c| c.extent_id);
        assert_eq!(
            work,
            vec![
                ReclaimCandidate { extent_id: 7, origin: ReclaimOrigin::Quarantined },
                ReclaimCandidate { extent_id: 9, origin: ReclaimOrigin::BootOrphan },
            ],
            "second verdict + fresh boot orphan, each typed"
        );
        // The plane's dispositions: the fresh orphan quarantines (rename
        // — bytes survive), the second verdict unlinks its twin.
        x.reclaim_quarantined(9);
        x.reclaim_done(7);
        assert_eq!(x.stats().quarantined, 1);
        assert_eq!(x.stats().reclaimed, 1);
        assert_eq!(x.refcount(3), 1, "the revived extent's count is untouched");
        assert_eq!(
            x.allocate_id().id(),
            ExtentId(10),
            "listed and quarantined names both advance the cursor"
        );
    }

    /// The boot seed's stages a batch at a time (ADR-0174 A1.3): the queue
    /// takes the whole seed's candidates in its order, the revive list is the
    /// whole seed's, and between two batches a parked death counts once,
    /// parked or queued, never in both.
    #[test]
    fn a_seed_stepped_a_batch_at_a_time_queues_what_the_whole_seed_queues() {
        let build = || {
            let mut x = ExtentRefs::new();
            for addr in 0..40u64 {
                x.register(addr, addr + 1, 64);
            }
            // Deaths park in the order replay meets them, not by id.
            for addr in (0..30u64).rev() {
                assert_eq!(x.note_death(addr), Some(addr + 1));
            }
            x
        };
        // Extents 1–30 died (queued at the stamp, so not candidates), 31–40
        // are live, 41–60 are orphans; 35 and 36 revive, 70 and 71 do not.
        let listed: Vec<u64> = (1..=60).collect();
        let quarantined = [35u64, 36, 70, 71];
        let mut whole = build();
        let revive_whole = whole.sweep_seed(&listed, &quarantined);
        let mut stepped = build();
        assert_eq!(stepped.parked_unstamped(), 30);
        let (reclaimable, disk_bytes) = (stepped.stats().reclaimable, stepped.stats().disk_bytes);
        let mut batches = 0;
        while stepped.parked_unstamped() > 0 {
            let expect = stepped.parked_unstamped().min(7);
            assert_eq!(stepped.stamp_parked(7), expect, "a batch stamps what it is given");
            batches += 1;
            let stats = stepped.stats();
            assert_eq!(stats.reclaimable, reclaimable, "a death counts once, parked or queued");
            assert_eq!(stats.disk_bytes, disk_bytes, "and its bytes once");
        }
        assert_eq!(batches, 5, "thirty deaths in batches of seven");
        assert_eq!(stepped.stamp_parked(7), 0, "nothing left to stamp");
        for batch in listed.chunks(9) {
            stepped.seed_listed(batch);
        }
        let mut revive = IdChunks::new();
        for batch in quarantined.chunks(1) {
            stepped.seed_quarantined(batch, &mut revive);
        }
        assert_eq!(revive.to_vec(), revive_whole, "the revive list is the whole seed's");
        assert_eq!(revive.to_vec(), vec![35, 36]);
        let order = |x: &mut ExtentRefs| x.reclaim_work(0, usize::MAX);
        let (stepped_order, whole_order) = (order(&mut stepped), order(&mut whole));
        assert_eq!(stepped_order.len(), 30 + 20 + 2, "deaths, orphans and second verdicts");
        assert_eq!(stepped_order, whole_order, "one hand-out order whatever the batches");
        assert_eq!(stepped.allocate_id(), whole.allocate_id(), "one id cursor");
    }

    #[test]
    fn duplicate_registration_counts_once() {
        // The walker's at-least-once duplicate collapses; a different
        // reference at the same address is a bug and panics.
        let mut x = ExtentRefs::new();
        x.register(7, 1, 100);
        x.register(7, 1, 100);
        assert_eq!(x.refcount(1), 1);
        assert_eq!(x.note_death(7), Some(1));
        assert_eq!(x.refcount(1), 0);
    }

    #[test]
    fn entries_below_filters_and_orders() {
        let mut x = ExtentRefs::new();
        x.register(300, 3, 30);
        x.register(100, 1, 10);
        x.register(200, 2, 20);
        let got: Vec<_> = x.entries_below(250).collect();
        assert_eq!(got, vec![(100, 1, 10), (200, 2, 20)], "ascending, watermark-filtered");
    }

    /// Review of 2026-08-30 (C4 / F-L03-01, F-L14-02): the checkpoint's
    /// 0x05 walk resumes across MAINTAIN slices while foreground DEL /
    /// overwrite / compaction mutate the reference map, so the resume
    /// must be stable under removals on either side of the cursor.
    /// `entries_from` (the address-cursor resume `tier_walk_step` pass 3
    /// composes) is; the ordinal `.skip(n)` resume it replaced stepped
    /// over one live entry per below-cursor removal — this exact
    /// schedule against `entries_below(MAX).skip(2)` emitted
    /// `[100, 200, 400, 500]`, silently missing live entry 300, and the
    /// boot sweep then unlinked its extent (the recorded falsifier run).
    #[test]
    fn mid_walk_death_below_the_cursor_never_hides_an_entry() {
        let mut x = ExtentRefs::new();
        for addr in [100u64, 200, 300, 400, 500] {
            x.register(addr, addr / 100, 10);
        }
        // Slice 1: the walk emits the first two entries, exactly as
        // `tier_walk_step` pass 3 does; the cursor is the last emitted
        // address + 1, never an ordinal.
        let mut emitted: Vec<(u64, u64, u64)> = x.entries_from(0, u64::MAX).take(2).collect();
        let cursor = emitted.last().expect("two entries staged").0 + 1;
        // Between slices: a DEL kills an entry *below* the cursor and an
        // overwrite kills one above it.
        assert_eq!(x.note_death(100), Some(1));
        assert_eq!(x.note_death(400), Some(4));
        // Slice 2 resumes at the address; every surviving entry that
        // existed the whole walk must still be emitted.
        emitted.extend(x.entries_from(cursor, u64::MAX));
        let got: Vec<u64> = emitted.iter().map(|&(addr, _, _)| addr).collect();
        assert_eq!(
            got,
            vec![100, 200, 300, 500],
            "a still-live pre-watermark entry was never emitted into any 0x05 section"
        );
    }

    /// F-L04-12: a candidate handed to the plane for disposal cannot be
    /// revived — the guard holds in every profile (a release build once
    /// let the unlink proceed against a live reference).
    #[test]
    #[should_panic(expected = "a handed-out reclaim candidate re-registered")]
    fn reviving_a_handed_out_candidate_is_refused_in_every_profile() {
        let mut x = ExtentRefs::new();
        let e = x.allocate_id().id().0;
        x.register(100, e, 64);
        x.note_death(100);
        x.stamp(1);
        assert_eq!(x.reclaim_work(1, 8).len(), 1, "handed out");
        x.register(200, e, 64);
    }

    /// F-L04-12: a relocation onto a live address is a lifecycle bug in
    /// every profile (a release build once dropped the displaced
    /// reference — that extent's count could never reach zero again).
    #[test]
    #[should_panic(expected = "relocation target already registered")]
    fn relocating_onto_a_live_reference_is_refused_in_every_profile() {
        let mut x = ExtentRefs::new();
        x.register(100, 1, 64);
        x.register(200, 2, 64);
        x.relocate(100, 200);
    }

    /// F-L04-11: a MAINTAIN reclaim slice examines at most `max + 1`
    /// candidates whatever the backlog — the flat-cost claim the
    /// `BLOB_RECLAIM_PER_SLICE_DEFAULT` doc makes. Pre-fix every slice
    /// drained and rebuilt the whole queue (steps == backlog).
    #[test]
    fn reclaim_slice_examines_at_most_max_plus_one_candidates() {
        let mut x = ExtentRefs::new();
        let backlog = 10_000u64;
        for i in 0..backlog {
            let e = x.allocate_id().id().0;
            x.register(i, e, 64);
            x.note_death(i);
            if i % 100 == 99 {
                x.stamp(i / 100 + 1); // epochs 1..=100, 100 deaths each
            }
        }
        assert_eq!(x.stats().reclaimable, backlog);
        let before = x.scan_steps();
        let work = x.reclaim_work(u64::MAX, 8);
        assert_eq!(work.len(), 8);
        let steps = x.scan_steps() - before;
        assert!(steps <= 9, "one slice examined {steps} candidates for 8 hand-outs (F-L04-11)");
        for c in work {
            x.reclaim_done(c.extent_id);
        }
        // A partially durable epoch: eligible = the first 50 epochs. The
        // slice still costs max + 1, and it hands out the oldest first.
        let before = x.scan_steps();
        let work = x.reclaim_work(50, 8);
        assert_eq!(work.len(), 8);
        let steps = x.scan_steps() - before;
        assert!(steps <= 9, "partial epoch: {steps} candidates examined");
        for c in work {
            x.reclaim_done(c.extent_id);
        }
        // Nothing eligible: one peek, no scan of the ineligible tail.
        let before = x.scan_steps();
        assert!(x.reclaim_work(0, 8).is_empty());
        let steps = x.scan_steps() - before;
        assert!(steps <= 1, "nothing eligible cost {steps} steps");
    }

    /// F-L04-11: seeding the boot sweep costs one candidacy probe per
    /// listed id — never a walk of the queue per id (pre-fix O(n²):
    /// every listed id scanned every already-queued candidate).
    #[test]
    fn boot_sweep_seeding_is_linear_in_the_listing() {
        let mut x = ExtentRefs::new();
        // Half the listing is already queued (replayed deaths the
        // directory also lists — the common boot shape); half is orphans.
        let n = 20_000u64;
        for i in 0..n / 2 {
            let e = x.allocate_id().id().0;
            x.register(i, e, 64);
            x.note_death(i);
        }
        let listed: Vec<u64> = (1..=n).collect();
        let before = x.scan_steps();
        assert!(x.sweep_seed(&listed, &[]).is_empty());
        let steps = x.scan_steps() - before;
        assert!(
            steps <= n,
            "seeding {n} listed ids examined {steps} queued candidates (F-L04-11: O(n²))"
        );
        assert_eq!(x.stats().reclaimable, n, "every listed id queued exactly once");
    }

    /// F-L04-11, the regime witness (run explicitly — a wall-clock
    /// bound has no place in the parallel suite): 50 000 boot orphans
    /// seeded then drained eight per slice. Pre-fix: seconds (the
    /// quadratic seed plus a full queue rebuild per slice); after: tens
    /// of milliseconds. `cargo test -p inf-store --lib -- --ignored
    /// large_backlog_seeds_and_drains_in_bounded_time`.
    #[test]
    #[ignore = "wall-clock witness; run explicitly"]
    #[allow(clippy::disallowed_methods, reason = "test-only wall-clock witness, not cell code")]
    fn large_backlog_seeds_and_drains_in_bounded_time() {
        let n = 50_000u64;
        let mut x = ExtentRefs::new();
        let listed: Vec<u64> = (1..=n).collect();
        let started = std::time::Instant::now();
        assert!(x.sweep_seed(&listed, &[]).is_empty());
        let mut slices = 0u64;
        loop {
            let work = x.reclaim_work(0, BLOB_RECLAIM_PER_SLICE_DEFAULT);
            if work.is_empty() {
                break;
            }
            slices += 1;
            for c in work {
                x.reclaim_quarantined(c.extent_id);
            }
        }
        let elapsed = started.elapsed();
        assert_eq!(slices, n / BLOB_RECLAIM_PER_SLICE_DEFAULT as u64);
        assert_eq!(x.stats().reclaimable, 0);
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "seed + drain of {n} orphans took {elapsed:?} (F-L04-11)"
        );
    }

    /// A blob overwritten in the tail registers its new extent beside every death replay parked:
    /// each call looks at one place at most, so `k` overwrites cost `k` looks (a walk of the
    /// parked deaths is `k²/2`: 49,995,000 here).
    #[test]
    fn a_revival_finds_its_parked_death_without_a_walk() {
        const OVERWRITES: u64 = 10_000;
        let mut x = ExtentRefs::new();
        x.register(1, 1, 4096);
        for id in 2..=OVERWRITES + 1 {
            x.register(id, id, 4096);
            assert_eq!(x.note_death(id - 1), Some(id - 1));
        }
        assert_eq!(x.parked_unstamped() as u64, OVERWRITES, "every death parked");
        let (calls, steps) = (OVERWRITES + 1, x.scan_steps());
        assert!(steps <= calls, "a revival walked the parked deaths: {steps} in {calls} calls");
        // The extent in the middle of the parked deaths lives again.
        let revived = OVERWRITES / 2;
        x.register(OVERWRITES + 2, revived, 4096);
        let steps = x.scan_steps() - steps;
        assert!(steps <= 1, "a revival walked the parked deaths: {steps} in one call");
        assert_eq!(x.parked_unstamped() as u64, OVERWRITES - 1, "its death alone withdrawn");
        assert_eq!(x.refcount(revived), 1);
    }

    /// The table's rules over plain lists: a revival scans both for its id, a slice sorts by
    /// stamp and keeps the arrivals' order within one.
    #[derive(Default)]
    struct ListModel {
        /// (address, extent id), a live record each.
        live: Vec<(u64, u64)>,
        parked: Vec<u64>,
        /// (stamp, extent id), in arrival order.
        queued: Vec<(u64, u64)>,
        handed_out: Vec<u64>,
    }

    impl ListModel {
        fn register(&mut self, addr: u64, extent_id: u64) {
            self.parked.retain(|&id| id != extent_id);
            self.queued.retain(|&(_, id)| id != extent_id);
            self.live.push((addr, extent_id));
        }

        fn die(&mut self, at: usize) -> (u64, Option<u64>) {
            let (addr, extent_id) = self.live.remove(at);
            let last = self.live.iter().all(|&(_, id)| id != extent_id);
            if last {
                self.parked.push(extent_id);
            }
            (addr, last.then_some(extent_id))
        }

        fn stamp(&mut self, stamp: u64) {
            self.queued.extend(self.parked.drain(..).map(|id| (stamp, id)));
        }

        fn slice(&mut self, durable: u64, max: usize) -> Vec<u64> {
            self.queued.sort_by_key(|&(stamp, _)| stamp);
            let eligible = self.queued.iter().filter(|&&(stamp, _)| stamp <= durable).count();
            let handed = self.queued.drain(..eligible.min(max)).map(|(_, id)| id).collect();
            self.handed_out.clone_from(&handed);
            handed
        }

        /// Ids that wait: their count, and the device bytes of every id the table still holds.
        fn observables(&self) -> (u64, u64) {
            let queued = self.queued.iter().map(|&(_, id)| id);
            let waiting: Vec<u64> =
                self.parked.iter().copied().chain(queued).chain(self.handed_out.clone()).collect();
            let mut held: Vec<u64> = self.live.iter().map(|&(_, id)| id).collect();
            held.extend(&waiting);
            held.sort_unstable();
            held.dedup();
            let bytes = |id| inf_log::blob::extent_device_bytes(length_of(id));
            (waiting.len() as u64, held.into_iter().map(bytes).sum())
        }
    }

    /// An extent's one declared length: ids differ in device bytes, so a count of the wrong one
    /// shows in the sum.
    fn length_of(extent_id: u64) -> u64 {
        extent_id * 5_000
    }

    #[derive(Clone, Debug)]
    enum TableStep {
        Birth,
        /// A second record names a live extent.
        Share(usize),
        Death(usize),
        /// A parked or queued extent lives again.
        Revive(usize),
        Stamp,
        /// The boot seed's stamp stage, whole, in batches of this many.
        StampDurable(usize),
        /// A reclaim slice this many epochs behind the last, its candidates each confirmed or,
        /// one in four, deferred.
        Slice {
            behind: u64,
            max: usize,
        },
    }

    fn table_step() -> impl Strategy<Value = TableStep> {
        prop_oneof![
            8 => Just(TableStep::Birth),
            1 => any::<usize>().prop_map(TableStep::Share),
            6 => any::<usize>().prop_map(TableStep::Death),
            4 => any::<usize>().prop_map(TableStep::Revive),
            3 => Just(TableStep::Stamp),
            1 => (1usize..5).prop_map(TableStep::StampDurable),
            3 => (0u64..3, 1usize..9).prop_map(|(behind, max)| TableStep::Slice { behind, max }),
        ]
    }

    /// What the cases reached: (parked ids revived, queued ids revived, candidates deferred).
    type Reached = (u32, u32, u32);

    fn table_beside_its_model(steps: Vec<TableStep>) -> Result<Reached, TestCaseError> {
        let (mut x, mut model) = (ExtentRefs::new(), ListModel::default());
        let (mut addr, mut epoch) = (0u64, 1u64);
        let mut reached = (0, 0, 0);
        for step in steps {
            addr += 1;
            match step {
                TableStep::Birth => {
                    let id = x.allocate_id().id().0;
                    x.register(addr, id, length_of(id));
                    model.register(addr, id);
                }
                TableStep::Share(pick) if !model.live.is_empty() => {
                    let (_, id) = model.live[pick % model.live.len()];
                    x.register(addr, id, length_of(id));
                    model.register(addr, id);
                }
                TableStep::Death(pick) if !model.live.is_empty() => {
                    let (died_at, zeroed) = model.die(pick % model.live.len());
                    prop_assert_eq!(x.note_death(died_at), zeroed);
                }
                TableStep::Revive(pick)
                    if !(model.parked.is_empty() && model.queued.is_empty()) =>
                {
                    let at = pick % (model.parked.len() + model.queued.len());
                    let id = match model.parked.get(at) {
                        Some(&id) => {
                            reached.0 += 1;
                            id
                        }
                        None => {
                            reached.1 += 1;
                            model.queued[at - model.parked.len()].1
                        }
                    };
                    x.register(addr, id, length_of(id));
                    model.register(addr, id);
                }
                TableStep::Stamp => {
                    epoch += 1;
                    x.stamp(epoch);
                    model.stamp(epoch);
                }
                TableStep::StampDurable(batch) => {
                    while x.stamp_parked(batch) > 0 {}
                    model.stamp(0);
                }
                TableStep::Slice { behind, max } => {
                    let durable = epoch.saturating_sub(behind);
                    let work = x.reclaim_work(durable, max);
                    let handed: Vec<u64> = work.iter().map(|c| c.extent_id).collect();
                    prop_assert_eq!(&handed, &model.slice(durable, max), "the hand-out order");
                    prop_assert_eq!(x.stats().reclaimable, model.observables().0, "handed out");
                    model.handed_out.clear();
                    for id in handed {
                        if (id + addr).is_multiple_of(4) {
                            x.reclaim_deferred(id);
                            model.queued.push((0, id));
                            reached.2 += 1;
                        } else {
                            x.reclaim_done(id);
                        }
                    }
                }
                TableStep::Share(_) | TableStep::Death(_) | TableStep::Revive(_) => {}
            }
            let stats = x.stats();
            prop_assert_eq!((stats.reclaimable, stats.disk_bytes), model.observables());
            prop_assert_eq!(x.parked_unstamped(), model.parked.len());
        }
        Ok(reached)
    }

    /// Births, deaths, revivals, stamps, slices and deferrals in any order: the table hands out
    /// what its model hands out, in its order, and counts what waits and its bytes alike after
    /// every step.
    #[test]
    fn the_queues_hand_out_as_their_model() {
        let [runs, parked, queued, deferred] = [0u32; 4].map(core::cell::Cell::new);
        let mut runner = TestRunner::new(ProptestConfig::with_source_file(file!()));
        let run = runner.run(&prop::collection::vec(table_step(), 1..300), |steps| {
            let reached = table_beside_its_model(steps)?;
            runs.set(runs.get() + 1);
            parked.set(parked.get() + reached.0);
            queued.set(queued.get() + reached.1);
            deferred.set(deferred.get() + reached.2);
            Ok(())
        });
        if let Err(failed) = run {
            panic!("{failed}");
        }
        for (what, count) in
            [("parked revivals", &parked), ("queued revivals", &queued), ("deferrals", &deferred)]
        {
            let (count, runs) = (count.get(), runs.get());
            assert!(count > runs, "VACUOUS: {count} {what} in {runs} runs");
        }
    }
}
