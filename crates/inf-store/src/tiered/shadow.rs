//! Shadow-slot reconciliation (M4.5-S37, ADR-0093): a plain `SET` whose
//! only exact-hash candidate is cold appends its record and leaves the
//! candidate slotted as a *shadow* — the new record is the key's only
//! logical value (a RAM-resident, key-verified slot outranks every cold
//! candidate in `lookup`'s probe order), and a MAINTAIN read verifies
//! the shadow later: the same read, the same full-key comparison, the
//! same exact death the synchronous path performs today, moved off the
//! command's critical path. Nothing is ever removed on hash evidence.
//!
//! **A ticket is ambiguous until its full-key read** (ADR-0093 A1): the
//! cold slot may be the key's old record or a different key with the
//! same 64 bits, and nobody knows which until the record is read. A
//! ticket is therefore *unverified* or *verified* (`verified_len`), and
//! reconciliation has two halves — **verify** (the read) and **settle**
//! (no read: the exact removal, death and origin chain). Both run under a
//! checkpoint's walk too: the winner keeps the form the walk latched, and
//! the twin's file takes the death's bytes as the walk ends (ADR-0260 D9),
//! so no ticket holds the head as long as a walk. Every answer the engine
//! derives from a ticket is exact or waits: `DBSIZE` verifies before it
//! counts (the plane's fenced drain, A3), `SCAN` names the twin like any
//! cold slot (A3), the recovery rebuild reads the slots it cannot pair
//! by construction (A4).
//!
//! The ticket set is a **projection of the index** (L2): a ticket exists
//! exactly for a same-64-bit-hash pair of one RAM slot and one cold
//! slot, so it is rebuilt from the finished index at recovery-complete
//! ([`TieredTable::rebuild_shadow_tickets`]) and lost tickets lose
//! nothing. The rebuild is a **resumable cursor**: one 16-slot probe
//! group per step, one settle slot handed to the caller at a time, no
//! list of anything — its memory is the group's scratch plus the ticket
//! maps, which never exceed the cap (`register_shadow` asserts it in
//! release). Every bound is a named constant with a counter (ADR-0093 D7,
//! A6), and every exhaustion turns the eligible write back into the
//! synchronous verify — slower, never less correct.
//!
//! Invariants this module enforces mechanically (ADR-0093 §Invariants):
//! a winner is RAM-resident for the ticket's life (the record pin on
//! the release ceiling — `AddressSpace::set_record_pin`); a cold address
//! carries **one** ticket (`register_shadow` asserts in release, A2); a
//! ticket's cold address is never relocated (compaction and promotion
//! consult [`TieredTable::is_shadow_cold`]); a winner is never deleted
//! while a ticket names it (`TieredTable::delete` asserts); `len()` is
//! the index minus the open tickets, exact once every open ticket is
//! verified.

#[allow(clippy::disallowed_types, reason = "container: R")]
use std::collections::{BTreeMap, HashMap};
use std::fmt;

use inf_foundation::{BuildIntHasher, LocalCounter, LogicalAddr};

use super::TieredTable;
use crate::address_space::AddrClass;
use crate::index::{GROUP, HomeGroupCursor};
use crate::record::{ColdKey, ColdKeyError};
use crate::tiered::TieredLookup;

/// Open tickets per table (ADR-0093 D7): above it new eligible writes
/// verify synchronously, and a recovery rebuild settles the excess pairs
/// at boot instead of ticketing them (A4′). ≈ 100 KiB of map entries at
/// the cap — a bound `register_shadow` asserts in release: every
/// producer checks it first, so the maps never hold more.
pub const SHADOW_TICKETS_CAP: usize = 4096;
/// Reconciliation reads in flight per table (D7).
pub const SHADOW_READS_IN_FLIGHT: usize = 4;
/// The pinned-suffix cap is `MEM-BUDGET / SHADOW_PIN_CAP_DIVISOR` (D7 as
/// amended by A6 — the throttle: above half of it the reconciler reads
/// Foreground, above it no new ticket is admitted; the structural bound
/// is the committed window, where writes park).
pub const SHADOW_PIN_CAP_DIVISOR: u64 = 8;
/// Approximate bytes per open ticket across the two maps (the L5 term
/// `shadow_bytes` reports `pending × this`, plus the checkpoint walk's
/// latch of winners at its capacity): a `BTreeMap<(u64, u64), ()>`
/// entry plus a `HashMap<u64, ColdEntry>` entry with their overheads.
const SHADOW_TICKET_BYTES: u64 = 104;

/// The hashtag every forced-collision key starts with (ADR-0232 D3):
/// both keys of a pair route to one cell (the collision must meet inside
/// one table), and under the `collision-oracle` feature the hasher
/// hashes only the first 32 bytes of a 48-byte key with this prefix.
pub use inf_foundation::COLLISION_KEY_PREFIX;

/// Three distinct 48-byte keys — the [`COLLISION_KEY_PREFIX`] hashtag,
/// 16 tag-derived bytes, and a distinct 16-byte suffix each — with one
/// [`TieredTable::hash_key`] **under the `collision-oracle` feature**
/// (ADR-0232 D3; ADR-0093 A7's proof set): the collision oracle for the
/// store suite and the simulators; `tag` selects the triple. Ordinary
/// distinct keys in a shipping build, where no collision is
/// constructible. Never an engine capability — the builders are gated
/// like the hasher branch (L16 style row, batch 47): a shipping build
/// carries neither half of the oracle.
#[cfg(feature = "collision-oracle")]
#[must_use]
pub fn forced_collision_triple(tag: u64) -> [[u8; 48]; 3] {
    let head = tag.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let build = |suffix: u8| -> [u8; 48] {
        let mut out = [0u8; 48];
        out[..16].copy_from_slice(COLLISION_KEY_PREFIX);
        out[16..24].copy_from_slice(&head.to_le_bytes());
        out[24..32].copy_from_slice(&tag.to_le_bytes());
        out[32..].copy_from_slice(&[suffix; 16]);
        out
    };
    [build(b'a'), build(b'b'), build(b'c')]
}

/// The first two keys of [`forced_collision_triple`].
#[cfg(feature = "collision-oracle")]
#[must_use]
pub fn forced_collision_pair(tag: u64) -> ([u8; 48], [u8; 48]) {
    let [first, second, _] = forced_collision_triple(tag);
    (first, second)
}

/// `count` pairs of keys the index cannot tell apart and their hashes can:
/// each shares its 22-bit filter and the low 10 bits, one home group in a
/// table of up to 1,024, and no more. The pair a client meets by chance,
/// where [`forced_collision_pair`]'s needs the oracle's hash mode: ordinary
/// keys, hashed whole, found by a birthday search over `hasher` (some 10⁵
/// keys for one pair). They carry the forced pairs' hashtag, so one cell
/// owns both kinds.
#[cfg(feature = "collision-oracle")]
#[must_use]
pub fn filter_collision_pairs(
    hasher: &inf_foundation::KeyHasher,
    tag: u64,
    count: usize,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let key = |i: u64| {
        let mut out = COLLISION_KEY_PREFIX.to_vec();
        out.extend_from_slice(format!("filter:{tag:x}:{i}").as_bytes());
        out
    };
    let mut seen = std::collections::BTreeMap::new();
    let mut pairs = Vec::with_capacity(count);
    let mut i = 0u64;
    while pairs.len() < count {
        let hash = hasher.hash(&key(i));
        if let Some(first) = seen.insert((hash >> 42, hash & 0x3FF), i) {
            debug_assert_ne!(hasher.hash(&key(first)), hash, "a filter's pair, not a hash's");
            pairs.push((key(first), key(i)));
        }
        i += 1;
    }
    pairs
}

/// One open shadow: the key's hash, the unverified-or-verified cold
/// slot, and the RAM-resident winner.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ShadowTicket {
    pub hash: u64,
    pub cold: LogicalAddr,
    pub winner: LogicalAddr,
    /// `Some(len)` once a full-key read proved the cold record is the
    /// winner's key (its exact encoded length — the settle needs no
    /// read); `None` while the twin's identity is unknown (A1).
    pub verified_len: Option<u32>,
}

/// One reconciliation read the plane issues (D4): the ticket, and the
/// read class the pinned suffix asks for.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ShadowRead {
    pub ticket: ShadowTicket,
    /// `true` = the pinned suffix crossed half its cap: read Foreground
    /// (the oldest ticket is what releases RAM).
    pub foreground: bool,
}

/// What the write path found for the key (D2 step 2, as amended by A2).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ShadowProbe {
    /// A RAM-resident, key-verified record: an ordinary overwrite.
    RamHit(LogicalAddr),
    /// No candidate of any kind: the ordinary insert path (untouched).
    Miss,
    /// `lookup` reported a cold candidate but no slot carries the key's
    /// 64-bit hash below the head: a fingerprint-only match, i.e.
    /// another key — an insert is correct without a read.
    NoCandidate,
    /// Exactly one cold slot carries the key's 64-bit hash and no ticket
    /// names it: the shadow candidate.
    One(LogicalAddr),
    /// Exactly one cold slot carries the hash and it is already a
    /// ticket's cold address — a second key colliding with a ticketed
    /// slot (A2): the synchronous path's business, whose read tells the
    /// keys apart.
    Ticketed(LogicalAddr),
    /// Two or more cold slots carry the hash (a 64-bit collision on
    /// disk): the synchronous path's business.
    Many,
}

/// Why admission refused a shadow write (D2; each counted).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ShadowRefusal {
    /// The knob is off for this table.
    Off,
    /// A `DBSIZE` drain is fencing admission (A3): the unverified set
    /// may only shrink until the count is answered.
    Fence,
    /// The ticket cap.
    Tickets,
    /// The pinned-suffix cap.
    Pin,
    /// The candidate's origin list has no room for one more entry.
    Origin,
}

/// How a settled cold slot's death is attributed and where its address
/// goes — ADR-0174 D3's R8, the one typed argument of `settle_pair`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum SettleCase {
    /// A ref settled at boot, below the life origin: counted and
    /// stamped as a marker's removal is (the file's slot count and unref
    /// stamp) and its blob reference released, **no bytes charged** —
    /// the crashed life may have charged this death already; the address
    /// is chained into the survivor's origins.
    RefAtBoot,
    /// A slot this boot's replay demoted, at or above the origin: the
    /// exact death (this life's file is byte-exact); the survivor takes
    /// the slot's origins and gains none — the address names nothing an
    /// older checkpoint references.
    ThisLife { len: u32 },
    /// The live settle and the rebuild: the exact death; the address and
    /// its own origins chain into the survivor's.
    Exact { len: u32 },
}

impl SettleCase {
    /// The boot settle's case, decided once from the slot's address
    /// (ADR-0174 R8): below the life origin a ref — counted, stamped,
    /// chained, no bytes; at or above it a record this boot demoted —
    /// its exact death, origins inherited. The seal and end settles (R7,
    /// R10) pass what this answers and never pick a variant themselves.
    pub(super) fn at_boot(cold: LogicalAddr, origin: LogicalAddr, record_len: u32) -> SettleCase {
        if cold >= origin {
            return SettleCase::ThisLife { len: record_len };
        }
        if cfg!(inf_canary_replay_ref_settle_charges) {
            // The planted canary breaks R8: the ref arm charges the
            // record's bytes to the recovered file.
            return SettleCase::Exact { len: record_len };
        }
        SettleCase::RefAtBoot
    }
}

/// The reconciler's verdict on one read (D4).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ShadowVerdict {
    /// The cold record carries the winner's key. From `verify_shadow`:
    /// the ticket is now verified (the settle needs no read). From
    /// `resolve_shadow`: settled — removed exactly, its death
    /// attributed, its address chained as the winner's origin.
    SameKey,
    /// A different key with the same 64-bit hash: both stay, the ticket
    /// ends.
    Collision,
    /// The ticket no longer exists (the key was deleted, or a verified
    /// path removed a slot it named): nothing changed.
    Stale,
    /// Verified same key, but the settle is deferred: the winner's origin
    /// list has no room (A5). The ticket stays verified; the next round
    /// that finds room settles it without a read.
    Deferred,
}

/// Why a rebuilt cold slot must be read before the cell serves (A4).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SettleReason {
    /// Two or more RAM-resident records carry the slot's hash: which
    /// one (if any) the twin belongs to is a full-key question.
    Ambiguous,
    /// Exactly one RAM sibling, but the ticket cap is reached: the pair
    /// is real and must not go unprotected, so it is settled now.
    OverCap,
}

/// A rebuilt cold slot the boot reads and settles (A4).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SettleSlot {
    pub hash: u64,
    pub cold: LogicalAddr,
    pub reason: SettleReason,
}

/// The outcome of settling one rebuilt slot by its full key (A4′): the
/// boot never registers a ticket for it — a same-key twin settles now,
/// a distinct key's record stays.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SettleOutcome {
    /// A RAM record carries the twin's key: removed exactly, its death
    /// attributed, its address chained as that record's origin.
    SameKey,
    /// No RAM record carries the twin's key: the slot is a distinct
    /// key's, untouched, no ticket.
    Distinct,
}

/// Why a rebuilt slot could not be settled (A4′) — corrupt-input class,
/// the recovery's fail-stop posture (ADR-0057), never a panic.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SettleError {
    /// The twin's owner already holds `RELOC_ORIGIN_CAP` origins. At
    /// boot the lists are empty (recovery builds a fresh table) and a
    /// checkpoint names at most one cold record per key, so a fourth
    /// same-key twin of one winner is input no engine wrote.
    OriginRoom { winner: LogicalAddr, cold: LogicalAddr },
}

impl fmt::Display for SettleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SettleError::OriginRoom { winner, cold } => write!(
                f,
                "rebuilt twin at {} is a fourth same-key cold record of the winner at {} (its \
                 origin list is full at boot — a checkpoint names one cold record per key)",
                cold.to_raw(),
                winner.to_raw()
            ),
        }
    }
}

impl std::error::Error for SettleError {}

/// What a settle read hands back (ADR-0174 D3, the settle read's `read`
/// step): the record's key window — its first
/// [`TieredTable::KEY_PREFIX_LEN`] bytes, or fewer at the file's end —
/// and `left`, the bytes from the record's address to the end of its
/// file, which bounds the record's length. The window parses into a
/// [`ColdKey`](crate::ColdKey) under the slot's hash, or refuses typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyWindow {
    pub bytes: Vec<u8>,
    pub left: u64,
}

/// Why [`TieredTable::rebuild_shadow_tickets`] stopped before the index
/// was fully walked: the caller's read failed on a slot, the bytes it
/// read are not a verified record of the slot's hash, or the slot could
/// not be settled. Each is a recovery fail-stop for the server.
#[derive(Debug)]
pub enum ShadowRebuildError<E> {
    Read { slot: SettleSlot, cause: E },
    Identity { slot: SettleSlot, cause: ColdKeyError },
    Settle { slot: SettleSlot, cause: SettleError },
}

impl<E: fmt::Display> fmt::Display for ShadowRebuildError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShadowRebuildError::Read { slot, cause } => write!(
                f,
                "shadow rebuild: settle slot at {} ({:?}) unreadable: {cause}",
                slot.cold.to_raw(),
                slot.reason
            ),
            ShadowRebuildError::Identity { slot, cause } => write!(
                f,
                "shadow rebuild: settle slot at {} ({:?}) fails the identity check: {cause} \
                 (ADR-0174 D3)",
                slot.cold.to_raw(),
                slot.reason
            ),
            ShadowRebuildError::Settle { slot, cause } => write!(
                f,
                "shadow rebuild: settle slot at {} ({:?}): {cause}",
                slot.cold.to_raw(),
                slot.reason
            ),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for ShadowRebuildError<E> {}

/// What one [`TieredTable::shadow_rebuild_step`] call did: the probe groups
/// it scanned, and where the rebuild stands after them.
#[must_use = "a slot the rebuild returns must be read and settled before the cell serves"]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RebuildStep {
    /// A slot the boot must read and settle, after `groups` probe groups;
    /// the walk resumes after it.
    Settle { slot: SettleSlot, groups: usize },
    /// `groups` probe groups scanned, the call's bound: call again.
    More { groups: usize },
    /// The index is fully walked, after `groups` probe groups.
    Done { groups: usize },
}

/// The recovery rebuild's cursor (A4′): where the home-group walk stands
/// and the cold slots of the probe group it last stepped, not yet
/// classified. Fixed size — one probe group of scratch; the walk resumes
/// after every settle slot the caller is handed.
#[must_use = "a rebuild must be driven to completion before the cell serves"]
pub struct ShadowRebuild {
    /// The next home group to open once the current chain ends.
    group: usize,
    /// The chain in progress, if one is open.
    cursor: Option<HomeGroupCursor>,
    /// `(hash, cold address)` of the last stepped group's cold slots.
    scratch: [(u64, u64); GROUP],
    scratch_len: usize,
    done: bool,
}

/// Shadow observability (D8) — `INFO tiering` renders these; the A/B
/// and the DST oracles read them. Gauges (`pending`, `verified_pending`,
/// `pinned_bytes`, `pin_cap_bytes`, `bytes`, `enabled`) are filled by
/// [`TieredTable::shadow_counters`].
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct ShadowCounters {
    pub created: u64,
    /// Same-key settles (the exact removal), read-driven or read-free.
    pub resolved_same_key: u64,
    pub resolved_collision: u64,
    /// Reads whose full-key comparison verified a same-key twin.
    pub verified: u64,
    /// Settles that needed no read (a verified ticket past its deferral).
    pub settled_without_read: u64,
    pub stale: u64,
    pub read_errors: u64,
    pub reads_issued: u64,
    pub reads_foreground: u64,
    pub pending: u64,
    /// Gauge: open tickets already verified same-key (exact in `len()`).
    pub verified_pending: u64,
    pub pending_peak: u64,
    pub pinned_bytes: u64,
    /// Folded on every tail advance while a ticket is open (A6).
    pub pinned_bytes_peak: u64,
    pub pin_cap_bytes: u64,
    pub fallback_off: u64,
    pub fallback_fence: u64,
    pub fallback_multi: u64,
    /// The one exact candidate already carries a ticket (A2).
    pub fallback_ticketed: u64,
    pub fallback_tickets: u64,
    pub fallback_pin: u64,
    pub fallback_origin: u64,
    /// Inserts that skipped the read because no exact-hash cold slot
    /// existed (the fingerprint-only candidate was another key).
    pub exact_miss_inserts: u64,
    pub compaction_deferred: u64,
    pub promote_skip: u64,
    /// `scan_slots` slots that were a ticket's cold address, emitted
    /// like any cold slot (A3).
    pub scan_twins_emitted: u64,
    pub forced_by_delete: u64,
    /// `DEL`/`GETDEL`s refused typed because the same-key twins of one
    /// winner would overrun the replay register (A11/A13 — input no
    /// engine writes; the twin scratch is sized from the register).
    pub delete_run_refused: u64,
    /// Tickets retargeted to a later winner (the key was overwritten
    /// while its ticket was open).
    pub retargeted: u64,
    /// Tickets ended because a slot they named was removed by another
    /// verified path (a collision key deleted or moved).
    pub dropped_by_removal: u64,
    /// Settles under a checkpoint's walk, whose death's bytes the tier file
    /// takes as the walk ends (ADR-0260 D9).
    pub deferred_walk: u64,
    /// Settles deferred by a full origin list (A5).
    pub deferred_origin: u64,
    /// `DBSIZE` drains raised (A3) and the twins they read.
    pub dbsize_drains: u64,
    pub dbsize_reads: u64,
    /// Gauge: drains in flight — the fence count (F-L13-09's witness: a
    /// drain that ended without lowering it would show here forever).
    pub dbsize_fence: u64,
    /// The recovery rebuild's boot reads (A4): slots read, settled as
    /// the same key, found distinct, and pairs beyond the cap.
    pub rebuild_reads: u64,
    pub rebuild_settled_same_key: u64,
    pub rebuild_settled_distinct: u64,
    pub rebuild_over_cap: u64,
    pub bytes: u64,
    /// Gauge: 1 per table with the arm on (the CONFIG fan's witness).
    pub enabled: u64,
    /// Gauge: 1 per table whose reconciler is paused (ADR-0093 A8 — the
    /// `tiered-shadow-reconcile no` witness).
    pub reconcile_paused: u64,
}

impl ShadowCounters {
    /// Field-wise fold for the cell aggregate (`INFO tiering`).
    /// Saturating: a scrape must never panic a serving cell.
    pub fn add(&mut self, ns: ShadowCounters) {
        macro_rules! fold {
            ($($field:ident),*) => { $( self.$field = self.$field.saturating_add(ns.$field); )* };
        }
        fold!(
            created,
            resolved_same_key,
            resolved_collision,
            verified,
            settled_without_read,
            stale,
            read_errors,
            reads_issued,
            reads_foreground,
            pending,
            verified_pending,
            pending_peak,
            pinned_bytes,
            pinned_bytes_peak,
            pin_cap_bytes,
            fallback_off,
            fallback_fence,
            fallback_multi,
            fallback_ticketed,
            fallback_tickets,
            fallback_pin,
            fallback_origin,
            exact_miss_inserts,
            compaction_deferred,
            promote_skip,
            scan_twins_emitted,
            forced_by_delete,
            delete_run_refused,
            retargeted,
            dropped_by_removal,
            deferred_walk,
            deferred_origin,
            dbsize_drains,
            dbsize_reads,
            dbsize_fence,
            rebuild_reads,
            rebuild_settled_same_key,
            rebuild_settled_distinct,
            rebuild_over_cap,
            bytes,
            enabled,
            reconcile_paused
        );
    }
}

/// The cold-address side of one ticket.
#[derive(Copy, Clone, Debug)]
struct ColdEntry {
    hash: u64,
    winner: u64,
    verified_len: Option<u32>,
}

/// The open tickets of one table (L1: cell-local, one owner).
#[allow(clippy::disallowed_types, reason = "container: R")]
pub(super) struct ShadowSet {
    /// `(winner, cold)`, ascending by winner: the front is the oldest
    /// unresolved winner — the record pin — and the read order.
    by_winner: BTreeMap<(u64, u64), ()>,
    /// `cold → (hash, winner, verified)`: the compaction/promotion/
    /// removal probe and the ticket's state. Keyed access only — never
    /// walked to choose an order (F-L07-02): every walk goes through
    /// `by_winner`. Hashed by `BuildIntHasher` (ADR-0093 A15): cold
    /// addresses are allocator-issued, never client-chosen, and a
    /// cell-resident map carries no per-process `RandomState` (L7).
    by_cold: HashMap<u64, ColdEntry, BuildIntHasher>,
    /// Open tickets whose twin has not been read (A1).
    unverified: usize,
    /// Cold addresses whose read is in flight (bounded by
    /// [`SHADOW_READS_IN_FLIGHT`]).
    in_flight: Vec<u64>,
    /// `DBSIZE` drains in progress (A3): admission refuses while > 0.
    fence: u32,
    enabled: bool,
    /// `false` = paused (A8): `shadow_work` issues no reads and settles
    /// nothing; `DBSIZE` and `DEL` keep their own reads.
    reconcile: bool,
    counters: ShadowCounters,
    /// `scan_slots` runs on `&self` — interior-mutable like the
    /// resolver's `cold_resolves`.
    scan_twins: LocalCounter,
}

impl ShadowSet {
    #[allow(clippy::disallowed_types, reason = "container: R")]
    pub(super) fn new() -> ShadowSet {
        ShadowSet {
            by_winner: BTreeMap::new(),
            by_cold: HashMap::default(),
            unverified: 0,
            in_flight: Vec::with_capacity(SHADOW_READS_IN_FLIGHT),
            fence: 0,
            enabled: false,
            reconcile: true,
            counters: ShadowCounters::default(),
            scan_twins: LocalCounter::new(),
        }
    }

    fn oldest_winner(&self) -> Option<u64> {
        self.by_winner.keys().next().map(|(winner, _)| *winner)
    }

    /// The winners below `watermark`, ascending, each once however many
    /// tickets name it (the checkpoint walk's latch, ADR-0093 A12).
    pub(super) fn winners_below(&self, watermark: u64) -> impl Iterator<Item = u64> + '_ {
        let mut last = None;
        self.by_winner
            .range(..(watermark, 0))
            .map(|((winner, _), ())| *winner)
            .filter(move |winner| last.replace(*winner) != Some(*winner))
    }

    fn winner_tickets(&self, winner: u64) -> impl Iterator<Item = u64> + '_ {
        self.by_winner.range((winner, 0)..=(winner, u64::MAX)).map(|((_, cold), ())| *cold)
    }

    /// The first verified ticket past `after` in registry order
    /// (`(winner, cold)` ascending): its cold address and its key.
    fn next_verified_after(&self, after: Option<(u64, u64)>) -> Option<(u64, (u64, u64))> {
        let from = match after {
            None => (0, 0),
            Some((w, c)) if c == u64::MAX => (w.checked_add(1)?, 0),
            Some((w, c)) => (w, c + 1),
        };
        self.by_winner
            .range(from..)
            .map(|(key, ())| *key)
            .find(|(_, cold)| self.by_cold[cold].verified_len.is_some())
            .map(|key| (key.1, key))
    }

    fn ticket(&self, cold: u64) -> Option<ShadowTicket> {
        self.by_cold.get(&cold).map(|entry| ShadowTicket {
            hash: entry.hash,
            cold: LogicalAddr::from_raw(cold).expect("slot addresses are 48-bit"),
            winner: LogicalAddr::from_raw(entry.winner).expect("slot addresses are 48-bit"),
            verified_len: entry.verified_len,
        })
    }
}

impl TieredTable {
    /// Whether eligible writes may take the shadow path (ADR-0093 D8:
    /// the `tiered-shadow-overwrite` CONFIG key, pushed per cell).
    #[inline]
    #[must_use]
    pub fn shadow_enabled(&self) -> bool {
        self.shadow.enabled
    }

    /// Flips shadow admission (hot — the `push_pressure` fan). Off is
    /// inert for new writes; open tickets keep reconciling (D8).
    pub fn set_shadow_enabled(&mut self, on: bool) {
        self.shadow.enabled = on;
    }

    /// Pauses (`false`) or resumes the reconciler (ADR-0093 A8 — the
    /// `tiered-shadow-reconcile` CONFIG key): paused, `shadow_work` hands
    /// the plane nothing and settles nothing, so open tickets stay
    /// exactly as they are — the DST's lever for the open-ticket rows,
    /// an operator's pause. Bounded by the pin cap (new writes go
    /// synchronous) and the ticket cap; `DBSIZE`'s drain and `DEL`'s
    /// forced resolution keep their own reads.
    pub fn set_shadow_reconcile(&mut self, on: bool) {
        self.shadow.reconcile = on;
    }

    /// Whether the reconciler is paused (A8).
    #[inline]
    #[must_use]
    pub fn shadow_reconcile_paused(&self) -> bool {
        !self.shadow.reconcile
    }

    /// The pinned-suffix cap (D7): `MEM-BUDGET / 8`, never below four
    /// commit pages.
    #[must_use]
    pub fn shadow_pin_cap_bytes(&self) -> u64 {
        (self.demote.mem_budget_bytes / SHADOW_PIN_CAP_DIVISOR).max(4 * self.space.page_bytes())
    }

    /// Open tickets.
    #[inline]
    #[must_use]
    pub fn shadow_pending(&self) -> usize {
        self.shadow.by_winner.len()
    }

    /// Open tickets whose twin has not been read — the ones `len()` is
    /// not yet exact about (A1/A3).
    #[inline]
    #[must_use]
    pub fn shadow_unverified(&self) -> usize {
        self.shadow.unverified
    }

    /// The pinned suffix: `tail − oldest unresolved winner` (0 when no
    /// ticket is open) — the RAM the release watermark may not pass.
    #[must_use]
    pub fn shadow_pinned_bytes(&self) -> u64 {
        self.shadow.oldest_winner().map_or(0, |w| self.space.tail().to_raw() - w)
    }

    /// This table's shadow counters with the gauges filled.
    #[must_use]
    pub fn shadow_counters(&self) -> ShadowCounters {
        let mut counters = self.shadow.counters;
        counters.pending = self.shadow_pending() as u64;
        // A scrape never panics on a counter drift (review L07): the
        // invariant is debug-asserted, the gauge saturates.
        debug_assert!(self.shadow.unverified <= self.shadow_pending(), "unverified ≤ pending");
        counters.verified_pending =
            self.shadow_pending().saturating_sub(self.shadow.unverified) as u64;
        counters.pinned_bytes = self.shadow_pinned_bytes();
        counters.pinned_bytes_peak = counters.pinned_bytes_peak.max(counters.pinned_bytes);
        counters.pin_cap_bytes = self.shadow_pin_cap_bytes();
        counters.bytes = counters.pending * SHADOW_TICKET_BYTES
            + (self.walk_image_addrs.capacity() * size_of::<u64>()) as u64;
        counters.scan_twins_emitted = self.shadow.scan_twins.get();
        counters.enabled = u64::from(self.shadow.enabled);
        counters.reconcile_paused = u64::from(!self.shadow.reconcile);
        counters.dbsize_fence = u64::from(self.shadow.fence);
        counters
    }

    /// The write path's probe (D2 step 2, A2). A `Cold` answer from
    /// `lookup` is a fingerprint match; only the sidecar's 64-bit hash
    /// decides whether a cold slot can be *this* key, and a slot already
    /// under a ticket is never a second ticket's candidate.
    #[must_use]
    pub fn shadow_probe(&self, key: &[u8], hash: u64) -> ShadowProbe {
        debug_assert_eq!(hash, self.hash_key(key));
        match self.lookup(key, hash, &[]) {
            TieredLookup::Ram(addr) => return ShadowProbe::RamHit(addr),
            TieredLookup::Miss => return ShadowProbe::Miss,
            TieredLookup::Cold(_) => {}
        }
        let mut exact: Option<LogicalAddr> = None;
        let mut count = 0usize;
        self.index.each_exact(hash, |addr| {
            if self.space.resolve(addr) == AddrClass::Cold {
                count += 1;
                exact.get_or_insert(addr);
            }
        });
        match (count, exact) {
            (0, _) => ShadowProbe::NoCandidate,
            (1, Some(addr)) if self.is_shadow_cold(addr) => ShadowProbe::Ticketed(addr),
            (1, Some(addr)) => ShadowProbe::One(addr),
            _ => ShadowProbe::Many,
        }
    }

    /// Admission (D2 steps 1, 3, 4, 5; A3's fence) for a shadow write of
    /// `encoded_len` bytes over the cold candidate `cold`. Pure apart
    /// from the refusal counters; the caller then inserts and registers
    /// inside the same borrow.
    ///
    /// # Errors
    /// The first refusal in order — the caller runs the synchronous
    /// verify instead.
    pub fn shadow_admit(
        &mut self,
        hash: u64,
        cold: LogicalAddr,
        encoded_len: usize,
    ) -> Result<(), ShadowRefusal> {
        if !self.shadow.enabled {
            self.shadow.counters.fallback_off += 1;
            return Err(ShadowRefusal::Off);
        }
        if self.shadow.fence > 0 {
            self.shadow.counters.fallback_fence += 1;
            return Err(ShadowRefusal::Fence);
        }
        if self.shadow.by_winner.len() >= SHADOW_TICKETS_CAP {
            self.shadow.counters.fallback_tickets += 1;
            return Err(ShadowRefusal::Tickets);
        }
        if self.shadow_pinned_bytes() + encoded_len as u64 > self.shadow_pin_cap_bytes() {
            self.shadow.counters.fallback_pin += 1;
            return Err(ShadowRefusal::Pin);
        }
        let origins = self.reloc_origins.get(&(hash, cold.to_raw())).map_or(0, Vec::len);
        if origins + 1 > super::RELOC_ORIGIN_CAP {
            self.shadow.counters.fallback_origin += 1;
            return Err(ShadowRefusal::Origin);
        }
        Ok(())
    }

    /// Counts a `Many` probe the caller sent down the synchronous path.
    pub fn note_shadow_multi(&mut self) {
        self.shadow.counters.fallback_multi += 1;
    }

    /// Counts a `Ticketed` probe the caller sent down the synchronous
    /// path (A2).
    pub fn note_shadow_ticketed(&mut self) {
        self.shadow.counters.fallback_ticketed += 1;
    }

    /// Counts an insert that skipped the read on exact-hash evidence
    /// ([`ShadowProbe::NoCandidate`] after a fingerprint-only `Cold`).
    pub fn note_shadow_exact_miss_insert(&mut self) {
        self.shadow.counters.exact_miss_inserts += 1;
    }

    /// Counts a `DEL`/`GETDEL` that resolved a ticket synchronously (D3).
    pub fn note_shadow_forced_delete(&mut self) {
        self.shadow.counters.forced_by_delete += 1;
    }

    /// Counts a `DEL`/`GETDEL` refused at the replay register (A11/A13).
    pub fn note_shadow_delete_run_refused(&mut self) {
        self.shadow.counters.delete_run_refused += 1;
    }

    /// Counts one twin read by a `DBSIZE` drain (A3).
    pub fn note_shadow_dbsize_read(&mut self) {
        self.shadow.counters.dbsize_reads += 1;
    }

    /// Raises or lowers the `DBSIZE` fence (A3): while any drain is in
    /// progress no new ticket is admitted, so the unverified set only
    /// shrinks and the drain terminates.
    ///
    /// # Panics
    /// Debug-panics on a lower without a raise.
    pub fn shadow_fence(&mut self, raise: bool) {
        if raise {
            self.shadow.fence += 1;
            self.shadow.counters.dbsize_drains += 1;
        } else {
            debug_assert!(self.shadow.fence > 0, "fence lowered without a raise");
            self.shadow.fence = self.shadow.fence.saturating_sub(1);
        }
    }

    /// Every open unverified ticket, oldest winner first (the `DBSIZE`
    /// drain's snapshot, A3 — bounded by the ticket cap).
    #[must_use]
    pub fn shadow_unverified_tickets(&self) -> Vec<ShadowTicket> {
        self.shadow_tickets().filter(|t| t.verified_len.is_none()).collect()
    }

    /// Registers the ticket `(hash, cold, winner)` (D2's last step, and
    /// the recovery rebuild's pair formation — D5). The winner is
    /// RAM-resident and the cold address cold; both slots exist exactly;
    /// the cold address carries no ticket (A2).
    ///
    /// # Panics
    /// Panics when a precondition fails — a ticket over a record the
    /// pin cannot keep, a slot that does not exist, or a second ticket
    /// on one cold address is a violated invariant, never an operating
    /// condition (the write path answers `Ticketed` first).
    pub fn register_shadow(&mut self, hash: u64, cold: LogicalAddr, winner: LogicalAddr) {
        let verified_len: Option<u32> = None;
        assert!(self.space.resolve(cold) == AddrClass::Cold, "shadow candidate is not cold");
        assert!(self.space.resolve(winner) != AddrClass::Cold, "shadow winner is not RAM-resident");
        assert!(self.index.contains_pair(hash, cold), "shadow candidate is not slotted");
        assert!(self.index.contains_pair(hash, winner), "shadow winner is not slotted");
        let (c, w) = (cold.to_raw(), winner.to_raw());
        assert!(!self.shadow.by_cold.contains_key(&c), "a cold address carries one ticket");
        // D7 as amended (A4′): the cap is mechanical here, not advisory —
        // admission refuses at it and the rebuild settles past it, so a
        // registration at the cap is a producer that skipped its check.
        assert!(
            self.shadow.by_winner.len() < SHADOW_TICKETS_CAP,
            "a ticket registered at SHADOW_TICKETS_CAP (the producer skipped admission)"
        );
        self.shadow.by_cold.insert(c, ColdEntry { hash, winner: w, verified_len });
        self.shadow.by_winner.insert((w, c), ());
        if verified_len.is_none() {
            self.shadow.unverified += 1;
        }
        self.shadow.counters.created += 1;
        let pending = self.shadow.by_winner.len() as u64;
        self.shadow.counters.pending_peak = self.shadow.counters.pending_peak.max(pending);
        self.sync_shadow_pin();
        self.shadow_note_alloc();
    }

    /// The first ticket naming `winner`, if any (the `delete` assert's
    /// probe, D3/I7).
    #[must_use]
    pub fn shadow_of_winner(&self, winner: LogicalAddr) -> Option<ShadowTicket> {
        let cold = self.shadow.winner_tickets(winner.to_raw()).next()?;
        self.shadow.ticket(cold)
    }

    /// Every ticket naming `winner`, ascending by cold address, borrowed
    /// (ADR-0093 A10/A13 — the `DEL` path's in-borrow recheck). One
    /// winner carries several tickets after a boot rebuild paired
    /// several cold slots of one hash with its one RAM sibling (a
    /// same-key twin beside collision keys, or several collision keys);
    /// the review of 2026-08-30 (F-L07-01) found `DEL` resolving only
    /// the first.
    pub fn shadow_winner_tickets(
        &self,
        winner: LogicalAddr,
    ) -> impl Iterator<Item = ShadowTicket> + '_ {
        self.shadow
            .winner_tickets(winner.to_raw())
            .map(|cold| self.shadow.ticket(cold).expect("by_winner and by_cold agree"))
    }

    /// The `DEL` path's resumable ticket cursor (A13): the first ticket
    /// naming `winner` whose cold address is above `after` (`None` =
    /// the first). One probe per step, no snapshot — the plane suspends
    /// on each twin's read and resumes from the last cold address it
    /// saw; a ticket ended meanwhile is simply not visited, one
    /// registered meanwhile lands on a new winner address (retargets)
    /// and the plane's lookup recheck re-resolves.
    #[must_use]
    pub fn shadow_ticket_of_winner_after(
        &self,
        winner: LogicalAddr,
        after: Option<LogicalAddr>,
    ) -> Option<ShadowTicket> {
        if self.shadow.by_winner.is_empty() {
            return None;
        }
        let w = winner.to_raw();
        let from = after.map_or(0, |a| a.to_raw().saturating_add(1));
        let (_, cold) = self.shadow.by_winner.range((w, from)..=(w, u64::MAX)).next()?.0;
        self.shadow.ticket(*cold)
    }

    /// [`shadow_winner_tickets`](Self::shadow_winner_tickets) collected
    /// (tests and the DST mirror; the plane never snapshots — A13).
    #[must_use]
    pub fn shadow_tickets_of_winner(&self, winner: LogicalAddr) -> Vec<ShadowTicket> {
        self.shadow_winner_tickets(winner).collect()
    }

    /// Whether `addr` is a ticket's cold address (compaction, promotion
    /// and the write path consult this — D6, A2).
    #[inline]
    #[must_use]
    pub fn is_shadow_cold(&self, addr: LogicalAddr) -> bool {
        !self.shadow.by_cold.is_empty() && self.shadow.by_cold.contains_key(&addr.to_raw())
    }

    /// The tier files that hold an open ticket's cold address, ascending by
    /// id, one a ticket: a search for each, at most [`SHADOW_TICKETS_CAP`]. The
    /// planted canary finds none.
    pub(super) fn files_with_tickets(&self) -> Vec<u32> {
        if cfg!(inf_canary_pick_takes_ticket_file) {
            return Vec::new();
        }
        let colds = self.shadow.by_winner.keys().map(|(_, cold)| *cold);
        let mut files: Vec<u32> =
            colds.filter_map(|cold| self.live.file_containing(cold)).map(|f| f.id).collect();
        files.sort_unstable();
        files
    }

    /// Every open ticket, oldest winner first (tests and the DST oracle).
    pub fn shadow_tickets(&self) -> impl Iterator<Item = ShadowTicket> + '_ {
        self.shadow
            .by_winner
            .keys()
            .map(|(_, cold)| self.shadow.ticket(*cold).expect("by_winner and by_cold agree"))
    }

    /// Hands the plane up to `max` reconciliation reads (D4): oldest
    /// winner first, unverified tickets only, never one already in
    /// flight, never more than [`SHADOW_READS_IN_FLIGHT`] in flight.
    /// Verified tickets are **settled** here first without a read (A1).
    /// The reads are marked in flight here;
    /// [`resolve_shadow`](Self::resolve_shadow) or
    /// [`shadow_read_failed`](Self::shadow_read_failed) clears them.
    pub fn shadow_work(&mut self, max: usize) -> Vec<ShadowRead> {
        if self.shadow.by_winner.is_empty() || !self.shadow.reconcile {
            return Vec::new();
        }
        self.shadow_settle_verified();
        let free = SHADOW_READS_IN_FLIGHT.saturating_sub(self.shadow.in_flight.len()).min(max);
        if free == 0 || self.shadow.unverified == 0 {
            return Vec::new();
        }
        let foreground = self.shadow_pinned_bytes() >= self.shadow_pin_cap_bytes() / 2;
        let mut out = Vec::with_capacity(free);
        out.extend(
            self.unissued_tickets().take(free).map(|ticket| ShadowRead { ticket, foreground }),
        );
        for read in &out {
            self.shadow.in_flight.push(read.ticket.cold.to_raw());
        }
        self.shadow.counters.reads_issued += out.len() as u64;
        if foreground {
            self.shadow.counters.reads_foreground += out.len() as u64;
        }
        out
    }

    /// The tickets [`shadow_work`](Self::shadow_work) offers, oldest winner
    /// first: unverified and not in flight. The owe predicate's walk too.
    fn unissued_tickets(&self) -> impl Iterator<Item = ShadowTicket> + '_ {
        self.shadow
            .by_winner
            .keys()
            .filter(|(_, cold)| !self.shadow.in_flight.contains(cold))
            .map(|(_, cold)| self.shadow.ticket(*cold).expect("by_winner and by_cold agree"))
            .filter(|ticket| ticket.verified_len.is_none())
    }

    /// Whether [`shadow_work`](Self::shadow_work) would hand one more read
    /// now: the reconciler on, fewer than [`SHADOW_READS_IN_FLIGHT`] in
    /// flight, and an unverified ticket not in flight. O(1), from two
    /// counts: a read is issued only for an unverified ticket and leaves
    /// `in_flight` before its ticket is verified or dropped, so the
    /// unissued unverified tickets number `unverified - in_flight`. A
    /// MAINTAIN pass whose room cut the work short reads it to count the
    /// namespace it leaves for a later pass (ADR-0177 D2).
    #[must_use]
    pub fn shadow_read_owed(&self) -> bool {
        let in_flight = self.shadow.in_flight.len();
        debug_assert!(in_flight <= self.shadow.unverified, "an in-flight read is unverified");
        self.shadow.reconcile
            && in_flight < SHADOW_READS_IN_FLIGHT
            && self.shadow.unverified > in_flight
    }

    /// [`shadow_read_owed`](Self::shadow_read_owed) by a walk of the tickets
    /// `shadow_work` offers, O(open tickets): the predicate's reference, for
    /// tests.
    #[must_use]
    pub fn shadow_read_owed_by_walk(&self) -> bool {
        self.shadow.reconcile
            && self.shadow.in_flight.len() < SHADOW_READS_IN_FLIGHT
            && self.unissued_tickets().next().is_some()
    }

    /// Settles every verified ticket whose winner's origin list has room,
    /// **oldest winner first, then ascending cold address** — the
    /// registry's order, as every other ordering decision here (F-L07-02:
    /// a hash-map walk settled in `RandomState` order, so which twin of
    /// a multi-ticket winner met the origin cap and the order its origins
    /// chained were per-process random). A cursor over `by_winner`: one
    /// range probe per step, no snapshot. Returns how many settled.
    pub fn shadow_settle_verified(&mut self) -> usize {
        if self.shadow.unverified == self.shadow.by_winner.len() {
            return 0;
        }
        let mut settled = 0usize;
        let mut after: Option<(u64, u64)> = None;
        while let Some((cold, key)) = self.shadow.next_verified_after(after) {
            after = Some(key);
            if self.settle_ticket(cold) {
                self.shadow.counters.settled_without_read += 1;
                settled += 1;
            }
        }
        settled
    }

    /// A reconciliation read failed (I/O, CRC, a retired-file miss):
    /// the ticket stays, the next round retries (D4.3).
    pub fn shadow_read_failed(&mut self, cold: LogicalAddr) {
        self.shadow.in_flight.retain(|c| *c != cold.to_raw());
        self.shadow.counters.read_errors += 1;
    }

    /// The verdict without the settle (D3's `DEL` path, A3's `DBSIZE`
    /// drain): re-validates the ticket against the index after the
    /// suspension and compares the **full key** of the cold record with
    /// the ticket's *current* winner — the relation is "the twin versus
    /// the key's current RAM record", so a winner that moved under an
    /// overwrite is still the right comparand. `SameKey` marks the ticket
    /// verified (idempotent — an already-verified ticket answers without
    /// comparing); `Collision` ends the ticket (both records are keys);
    /// `Stale` (the ticket is gone) changes nothing.
    ///
    /// # Panics
    /// Panics when `image` is not exactly one record (the caller's
    /// framing is this crate's own vocabulary fed back).
    pub fn verify_shadow(&mut self, hash: u64, cold: LogicalAddr, image: &[u8]) -> ShadowVerdict {
        let c = cold.to_raw();
        self.shadow.in_flight.retain(|x| *x != c);
        let Some(entry) = self.shadow.by_cold.get(&c).copied() else {
            self.shadow.counters.stale += 1;
            return ShadowVerdict::Stale;
        };
        if entry.hash != hash {
            self.shadow.counters.stale += 1;
            return ShadowVerdict::Stale;
        }
        let winner = LogicalAddr::from_raw(entry.winner).expect("48-bit");
        if !self.index.contains_pair(hash, cold) || !self.index.contains_pair(hash, winner) {
            // The pair no longer exists (a removal path that missed the
            // hook would be a bug — the debug assert names it; the
            // release path drops the dead ticket and moves on).
            debug_assert!(false, "an open ticket names a slot that is gone");
            self.drop_ticket(c);
            self.shadow.counters.stale += 1;
            return ShadowVerdict::Stale;
        }
        assert!(self.space.resolve(winner) != AddrClass::Cold, "a pinned winner went cold");
        if entry.verified_len.is_some() {
            return ShadowVerdict::SameKey;
        }
        assert_eq!(
            crate::record::encoded_len_from_header(image),
            image.len(),
            "shadow image is not exactly one record"
        );
        let same_key = {
            let cold_key = TieredTable::decode_record(image).key;
            self.record(winner).key == cold_key
        };
        if !same_key {
            self.drop_ticket(c);
            self.shadow.counters.resolved_collision += 1;
            return ShadowVerdict::Collision;
        }
        let len = u32::try_from(image.len()).expect("record lengths fit u32");
        self.shadow.by_cold.get_mut(&c).expect("present").verified_len = Some(len);
        self.shadow.unverified -= 1;
        self.shadow.counters.verified += 1;
        ShadowVerdict::SameKey
    }

    /// Applies one read's verdict (D4): [`verify_shadow`]
    /// (Self::verify_shadow), then — same key, origin room — settles:
    /// removes exactly the cold pair, attributes the exact death and
    /// chains the address (with its own origins) into the winner's
    /// relocation-origin list — the ADR-0059 D9 repair the next
    /// displacement stages. With a full origin list the verdict is
    /// `Deferred` and the ticket stays verified (A5). `image` is the
    /// verbatim cold record.
    ///
    /// # Panics
    /// As [`verify_shadow`](Self::verify_shadow).
    pub fn resolve_shadow(&mut self, hash: u64, cold: LogicalAddr, image: &[u8]) -> ShadowVerdict {
        let verdict = self.verify_shadow(hash, cold, image);
        if verdict != ShadowVerdict::SameKey {
            return verdict;
        }
        if self.settle_ticket(cold.to_raw()) {
            ShadowVerdict::SameKey
        } else {
            ShadowVerdict::Deferred
        }
    }

    /// The settle of one verified ticket (A1): the synchronous path's
    /// removal on the same evidence (§I3 — exact pair, exact length),
    /// the death, the origin chain. `false` when the winner's origin
    /// list has no room (A5: deferred, counted; the ticket stays).
    ///
    /// # Panics
    /// Panics on an unverified ticket (the callers check).
    fn settle_ticket(&mut self, c: u64) -> bool {
        let under_walk = self.space.walk_watermark().is_some();
        // Canary: a ticket stays open for the whole of a walk.
        if under_walk && cfg!(inf_canary_settle_waits_for_walk) {
            return false;
        }
        let entry = self.shadow.by_cold[&c];
        let len = entry.verified_len.expect("settle of an unverified ticket");
        if !self.settle_pair(entry.hash, c, entry.winner, SettleCase::Exact { len }) {
            self.shadow.counters.deferred_origin += 1;
            return false;
        }
        self.drop_ticket(c);
        self.shadow.counters.resolved_same_key += 1;
        self.shadow.counters.deferred_walk += u64::from(under_walk);
        true
    }

    /// The settle itself, ticket or no ticket (the live path's verified
    /// ticket, the boot's rebuilt slot, replay's seal and end settles):
    /// remove the exact cold pair, attribute its death and move its
    /// origins as `case` says (ADR-0174 D3 R8). `false` — nothing
    /// changed — when the winner's list has no room for what the case
    /// chains (`RELOC_ORIGIN_CAP`).
    pub(super) fn settle_pair(&mut self, hash: u64, c: u64, w: u64, case: SettleCase) -> bool {
        let cold = LogicalAddr::from_raw(c).expect("48-bit");
        let own = self.reloc_origins.get(&(hash, c)).map_or(0, Vec::len);
        // The planted canary breaks ADR-0174 R8: a boot's ref settle
        // chains nothing, so the next delete stages no marker for it.
        let dropped = cfg!(inf_canary_replay_origin_drop) && case == SettleCase::RefAtBoot;
        let chains_self = !matches!(case, SettleCase::ThisLife { .. }) && !dropped;
        let incoming = own + usize::from(chains_self);
        let existing = self.reloc_origins.get(&(hash, w)).map_or(0, Vec::len);
        if existing + incoming > super::RELOC_ORIGIN_CAP {
            return false;
        }
        let mut origins = self.remove_cold_slot(hash, cold, case);
        if chains_self {
            origins.push((c, self.live.ckpt_begun()));
        }
        if !origins.is_empty() {
            self.reloc_origins.entry((hash, w)).or_default().extend(origins);
        }
        true
    }

    /// Removes the cold slot `(hash, cold)` and attributes its death as
    /// `case` says (ADR-0174 R8): a ref below the life origin is counted
    /// and stamped and its blob reference released, no bytes charged; any
    /// other slot takes its exact death. Returns the slot's own relocation
    /// origins, which the caller moves to a survivor (a settle) or drops
    /// with the key (a replayed `DEL`). The one removal both paths share.
    pub(super) fn remove_cold_slot(
        &mut self,
        hash: u64,
        cold: LogicalAddr,
        case: SettleCase,
    ) -> Vec<(u64, u64)> {
        let c = cold.to_raw();
        self.index.remove(hash, cold);
        match case {
            SettleCase::RefAtBoot => {
                debug_assert!(cold < self.space.life_origin(), "a ref lies below the origin");
                self.live.note_displaced(c);
                self.extents.note_death(c);
            }
            SettleCase::ThisLife { len } => {
                debug_assert!(cold >= self.space.life_origin(), "this life's slot");
                self.note_death(cold, u64::from(len));
            }
            SettleCase::Exact { len } => self.note_settled_death(cold, u64::from(len)),
        }
        if self.reloc_origins.is_empty() {
            return Vec::new();
        }
        self.reloc_origins.remove(&(hash, c)).unwrap_or_default()
    }

    /// A slot at `addr` was removed by a verified path (delete,
    /// displacement replay, a collision key's overwrite): every ticket
    /// naming it as cold or winner ends (D5).
    pub(super) fn shadow_note_removed(&mut self, addr: LogicalAddr) {
        if self.shadow.by_winner.is_empty() {
            return;
        }
        let a = addr.to_raw();
        let mut dropped = 0u64;
        if self.shadow.by_cold.contains_key(&a) {
            self.drop_ticket(a);
            dropped += 1;
        }
        let colds: Vec<u64> = self.shadow.winner_tickets(a).collect();
        for cold in colds {
            self.drop_ticket(cold);
            dropped += 1;
        }
        self.shadow.counters.dropped_by_removal += dropped;
    }

    /// Ends every ticket naming `winner` without touching any slot (the
    /// replayed `Delete` of a winner whose twin the crashed life told
    /// apart — D5; the twin is another key and stays).
    pub(super) fn shadow_drop_winner_tickets(&mut self, winner: LogicalAddr) {
        if self.shadow.by_winner.is_empty() {
            return;
        }
        let colds: Vec<u64> = self.shadow.winner_tickets(winner.to_raw()).collect();
        for cold in colds {
            self.drop_ticket(cold);
            self.shadow.counters.dropped_by_removal += 1;
        }
    }

    /// The slot `(hash, old)` was repointed to `new` (an overwrite or a
    /// relocation): tickets naming `old` as their winner follow it (D3
    /// — "the key's current RAM record"; a verified ticket stays
    /// verified — the twin's identity did not change); a ticket naming
    /// `old` as its cold address ends (its slot moved into RAM under a
    /// verified key — the collision key was overwritten).
    pub(super) fn shadow_note_moved(&mut self, hash: u64, old: LogicalAddr, new: LogicalAddr) {
        if self.shadow.by_winner.is_empty() {
            return;
        }
        let (o, n) = (old.to_raw(), new.to_raw());
        if self.shadow.by_cold.contains_key(&o) {
            self.drop_ticket(o);
            self.shadow.counters.dropped_by_removal += 1;
        }
        let colds: Vec<u64> = self.shadow.winner_tickets(o).collect();
        for cold in colds {
            self.shadow.by_winner.remove(&(o, cold)).expect("listed");
            self.shadow.by_winner.insert((n, cold), ());
            let entry = self.shadow.by_cold.get_mut(&cold).expect("listed");
            debug_assert_eq!(entry.hash, hash, "a winner moves under its own key");
            entry.winner = n;
            self.shadow.counters.retargeted += 1;
        }
        self.sync_shadow_pin();
    }

    /// Opens the recovery rebuild of the ticket set (ADR-0093 D5 as
    /// amended by A4′) — the recovery-complete authority: a ticket **is**
    /// a same-64-bit-hash pair of one RAM slot and one cold slot, so after
    /// the checkpoint and the WAL tail have replayed, the tickets are
    /// exactly those pairs. Clears the set, in-flight, the fence and the
    /// pin; the counters are per-life observability and are not reset (a
    /// boot starts them at 0 anyway). Drive it with
    /// [`shadow_rebuild_next`](Self::shadow_rebuild_next) until `None`, or
    /// through [`rebuild_shadow_tickets`](Self::rebuild_shadow_tickets).
    pub fn begin_shadow_rebuild(&mut self) -> ShadowRebuild {
        self.shadow.by_winner.clear();
        self.shadow.by_cold.clear();
        self.shadow.unverified = 0;
        self.shadow.in_flight.clear();
        self.shadow.fence = 0;
        self.space.set_record_pin(None);
        ShadowRebuild {
            group: 0,
            cursor: None,
            scratch: [(0, 0); GROUP],
            scratch_len: 0,
            done: false,
        }
    }

    /// Advances the rebuild to the next slot the boot must **read and
    /// settle** before the cell serves, registering the tickets it can
    /// form on the way; `None` once the index is fully walked: the
    /// rebuild's step ([`shadow_rebuild_step`](Self::shadow_rebuild_step))
    /// with no bound on the probe groups it scans.
    pub fn shadow_rebuild_next(&mut self, rebuild: &mut ShadowRebuild) -> Option<SettleSlot> {
        // Bound: no call is bounded by `usize::MAX` groups, so the walk ends
        // at a slot or at the index's end.
        loop {
            match self.shadow_rebuild_step(rebuild, usize::MAX) {
                RebuildStep::Settle { slot, .. } => return Some(slot),
                RebuildStep::Done { .. } => return None,
                RebuildStep::More { .. } => {}
            }
        }
    }

    /// One bounded step of the rebuild (ADR-0174 A1.3: the rebuild runs
    /// under the step budget; its cursor and rules are ADR-0093 A4′'s): at
    /// most `max_groups` probe groups scanned, at least one. One home-group
    /// chain at a time, one 16-slot probe group per scan
    /// (`Index::scan_home_group_step`): for each **cold** slot the probe
    /// chain (`each_exact`) names its RAM siblings — no map of the index, no
    /// vector of cold slots, no settle list (O(1) scratch, the ticket maps ≤
    /// the cap). Exactly one RAM sibling under the cap ⇒ a ticket
    /// (unverified: the twin may still be a collision key, and the verdict
    /// is the reconciler's ordinary read). Two or more RAM siblings (two
    /// live keys with one hash — which one, if any, the twin belongs to is a
    /// full-key question no count of siblings answers), or the cap
    /// reached ⇒ the slot is returned for
    /// [`settle_rebuilt_slot`](Self::settle_rebuilt_slot), and the walk
    /// resumes after it (a settle removes a slot of a group already
    /// stepped; the chain's end never moves — `Index::remove` writes
    /// EMPTY only into groups that already hold one). The groups a step
    /// scanned are counted in its answer, a slot returned or not.
    ///
    /// Time is O(cold slots × the probe chain's length) — under the keyed
    /// hash (ADR-0232) the chain is the ordinary open-addressing bound at
    /// the table's load, not a value a client can grow.
    pub fn shadow_rebuild_step(
        &mut self,
        rebuild: &mut ShadowRebuild,
        max_groups: usize,
    ) -> RebuildStep {
        let max_groups = max_groups.max(1);
        let mut groups = 0usize;
        // Bound: `max_groups` probe groups, the cold slots of each at most
        // one group's scratch.
        loop {
            // Classify the last stepped group's cold slots first.
            while rebuild.scratch_len > 0 {
                rebuild.scratch_len -= 1;
                let (hash, c) = rebuild.scratch[rebuild.scratch_len];
                let cold = LogicalAddr::from_raw(c).expect("slot addresses are 48-bit");
                if let Some(slot) = self.classify_rebuilt(hash, cold) {
                    return RebuildStep::Settle { slot, groups };
                }
            }
            if rebuild.done {
                return RebuildStep::Done { groups };
            }
            if groups == max_groups {
                return RebuildStep::More { groups };
            }
            // Step one probe group of the open chain (or open the next).
            let mut cursor = match rebuild.cursor {
                Some(cursor) => cursor,
                None => {
                    if rebuild.group >= self.index.group_count() {
                        rebuild.done = true;
                        return RebuildStep::Done { groups };
                    }
                    self.index.home_group_cursor(rebuild.group)
                }
            };
            let (space, scratch, len) =
                (&self.space, &mut rebuild.scratch, &mut rebuild.scratch_len);
            let more = self.index.scan_home_group_step(&mut cursor, |addr, hash| {
                if space.resolve(addr) == AddrClass::Cold {
                    scratch[*len] = (hash, addr.to_raw());
                    *len += 1;
                }
            });
            groups += 1;
            if more {
                rebuild.cursor = Some(cursor);
            } else {
                rebuild.cursor = None;
                rebuild.group += 1;
            }
        }
    }

    /// One cold slot of a stepped group: a ticket when it has exactly one
    /// RAM sibling under the cap, nothing with none, else the slot to read
    /// and settle.
    fn classify_rebuilt(&mut self, hash: u64, cold: LogicalAddr) -> Option<SettleSlot> {
        let mut siblings = 0usize;
        let mut lowest: Option<LogicalAddr> = None;
        self.index.each_exact(hash, |sib| {
            if self.space.resolve(sib) != AddrClass::Cold {
                siblings += 1;
                lowest = Some(lowest.map_or(sib, |l| l.min(sib)));
            }
        });
        match (siblings, lowest) {
            (0, _) => None,
            (1, Some(winner)) if self.shadow.by_winner.len() < SHADOW_TICKETS_CAP => {
                self.register_shadow(hash, cold, winner);
                None
            }
            (1, Some(_)) => {
                self.shadow.counters.rebuild_over_cap += 1;
                Some(SettleSlot { hash, cold, reason: SettleReason::OverCap })
            }
            _ => Some(SettleSlot { hash, cold, reason: SettleReason::Ambiguous }),
        }
    }

    /// Drives a whole rebuild: every slot the walk hands back is read by
    /// `read` (its key window and `left`), parsed into a [`ColdKey`]
    /// under the slot's hash and this table's keyed hash, and settled by
    /// its full key; the first failure ends it. The simulators and the
    /// store's tests call this, and the boot's recovery driver runs the same
    /// step and settle under its budget; its memory is the cursor's — no
    /// list of slots exists at any point.
    ///
    /// # Errors
    /// An unreadable slot (`read`'s error), bytes that are not a verified
    /// record of the slot's hash, or an unsettleable slot — each the
    /// recovery's fail-stop class for the server.
    pub fn rebuild_shadow_tickets<E>(
        &mut self,
        mut read: impl FnMut(&SettleSlot) -> Result<KeyWindow, E>,
    ) -> Result<(), ShadowRebuildError<E>> {
        let mut rebuild = self.begin_shadow_rebuild();
        while let Some(slot) = self.shadow_rebuild_next(&mut rebuild) {
            let window = read(&slot);
            self.settle_rebuilt_window(slot, window)?;
        }
        Ok(())
    }

    /// Settles one slot the rebuild returned from what its read gave:
    /// `window` parsed into a [`ColdKey`] under the slot's hash and this
    /// table's keyed hash, then settled by its full key
    /// ([`settle_rebuilt_slot`](Self::settle_rebuilt_slot)). The whole
    /// rebuild and the boot's stepped one settle through it.
    ///
    /// # Errors
    /// The read's error, bytes that are not a verified record of the slot's
    /// hash, or an unsettleable slot — the recovery's fail-stop class.
    pub fn settle_rebuilt_window<E>(
        &mut self,
        slot: SettleSlot,
        window: Result<KeyWindow, E>,
    ) -> Result<SettleOutcome, ShadowRebuildError<E>> {
        let window = window.map_err(|cause| ShadowRebuildError::Read { slot, cause })?;
        let key =
            ColdKey::from_window(&window.bytes, window.left, slot.hash, |key| self.hash_key(key))
                .map_err(|cause| ShadowRebuildError::Identity { slot, cause })?;
        self.settle_rebuilt_slot(slot.cold, key)
            .map_err(|cause| ShadowRebuildError::Settle { slot, cause })
    }

    /// Settles one slot the rebuild returned (A4′), by the twin's **full
    /// key**, without ever registering a ticket for it: the finished
    /// index is asked for a RAM record with that key — found ⇒ the twin
    /// is its old record, removed now with the exact death and the origin
    /// chain (the synchronous path's removal on the same evidence, §I3);
    /// not found ⇒ the slot is a distinct key's and nothing changes.
    /// `key` is the twin's identity, verified against the slot's hash by
    /// its one constructor (ADR-0174 D3) — the settle never answers from
    /// unchecked bytes. The boot runs with no walk pinned and empty
    /// origin lists, and a checkpoint names at most one cold record per
    /// key, so the origin room a same-key settle needs is always there —
    /// its absence is corrupt input, a typed error.
    ///
    /// # Errors
    /// [`SettleError::OriginRoom`] — the winner's list is full.
    ///
    /// # Panics
    /// Panics when the slot is not a cold exact pair of the key's hash,
    /// is ticketed, or a walk is pinned — the caller read the slot the
    /// rebuild named, before serving.
    pub fn settle_rebuilt_slot(
        &mut self,
        cold: LogicalAddr,
        key: ColdKey<'_>,
    ) -> Result<SettleOutcome, SettleError> {
        let hash = key.hash();
        assert!(self.index.contains_pair(hash, cold), "settle of a slot that is not there");
        assert!(self.space.resolve(cold) == AddrClass::Cold, "settle of a RAM slot");
        assert!(!self.is_shadow_cold(cold), "settle of a ticketed slot");
        assert!(self.space.walk_watermark().is_none(), "a boot settle under a pinned walk");
        self.shadow.counters.rebuild_reads += 1;
        let TieredLookup::Ram(winner) = self.lookup(key.key(), hash, &[]) else {
            self.shadow.counters.rebuild_settled_distinct += 1;
            return Ok(SettleOutcome::Distinct);
        };
        let case = SettleCase::Exact { len: key.record_len() };
        if !self.settle_pair(hash, cold.to_raw(), winner.to_raw(), case) {
            return Err(SettleError::OriginRoom { winner, cold });
        }
        self.shadow.counters.rebuild_settled_same_key += 1;
        self.shadow.counters.resolved_same_key += 1;
        Ok(SettleOutcome::SameKey)
    }

    /// Counts one compaction record deferred for being a ticket's cold
    /// address (D6).
    pub(super) fn note_shadow_compaction_deferred(&mut self) {
        self.shadow.counters.compaction_deferred += 1;
    }

    /// Counts one promotion skipped for the same reason (D6).
    pub(super) fn note_shadow_promote_skip(&mut self) {
        self.shadow.counters.promote_skip += 1;
    }

    /// Counts one `scan_slots` twin emitted (A3; `&self` — interior).
    pub(super) fn note_shadow_scan_twin(&self) {
        self.shadow.scan_twins.incr();
    }

    /// Folds the pinned suffix's peak on a tail advance (A6): one
    /// `is_empty` branch on the allocation path, nothing when no ticket
    /// is open.
    #[inline]
    pub(super) fn shadow_note_alloc(&mut self) {
        if self.shadow.by_winner.is_empty() {
            return;
        }
        let pinned = self.shadow_pinned_bytes();
        self.shadow.counters.pinned_bytes_peak = self.shadow.counters.pinned_bytes_peak.max(pinned);
    }

    fn drop_ticket(&mut self, cold: u64) {
        if let Some(entry) = self.shadow.by_cold.remove(&cold) {
            self.shadow.by_winner.remove(&(entry.winner, cold));
            if entry.verified_len.is_none() {
                self.shadow.unverified -= 1;
            }
            // The planted canary unlatches the winner of a ticket that
            // ends under a pinned walk (ADR-0093 A12): the walk's later
            // passes then take it for a record no ticket named.
            if cfg!(inf_canary_ckpt_form_unlatched) {
                self.walk_image_addrs.retain(|winner| *winner != entry.winner);
            }
        }
        self.shadow.in_flight.retain(|c| *c != cold);
        self.sync_shadow_pin();
    }

    fn sync_shadow_pin(&mut self) {
        let pin = self.shadow.oldest_winner().map(|w| LogicalAddr::from_raw(w).expect("48-bit"));
        self.space.set_record_pin(pin);
    }
}

#[cfg(test)]
mod tests {
    use inf_foundation::KeyHasher;
    use inf_log::TierFileMeta;
    use inf_log::tier::SealReason;

    use super::super::Covered;
    use super::*;
    use crate::address_space::AddressSpaceConfig;
    use crate::demote::DemotionConfig;
    use crate::instance::InstanceIssuer;

    fn table_at(origin: u64) -> TieredTable {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        TieredTable::new(
            AddressSpaceConfig {
                reserve_bytes: 1 << 16,
                page_bytes: 1 << 12,
                life_origin: LogicalAddr::from_raw(origin).expect("48-bit"),
            },
            DemotionConfig::for_budget(1 << 16, 1 << 12),
            64,
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .expect("reservation")
    }

    /// ADR-0174 D3 R8, a ref settled at boot: the slot leaves the index,
    /// its recovered file is uncounted and stamped as a marker's removal
    /// does, **its length is charged** to neither the file nor the space,
    /// and the address is chained into the survivor's origins. The file
    /// counts what a taken slot proves, the shortest record (ADR-0058 A1.2).
    #[test]
    fn settle_pair_ref_at_boot_counts_and_chains_but_charges_no_bytes() {
        let origin = 1u64 << 20;
        let mut t = table_at(origin);
        t.seed_recovered_files(
            &[TierFileMeta {
                id: 0,
                base: LogicalAddr::ZERO,
                data_len: origin,
                reason: SealReason::Capacity,
                path: std::path::Path::new("shard-0/cold/tier-000000.itier").to_path_buf(),
            }],
            3,
        );
        let hash = t.hash_key(b"k");
        let cold = LogicalAddr::from_raw(4096).expect("48-bit");
        t.replay_ref(hash, cold);
        let winner = t.insert(b"k", &[0x11; 100], hash).expect("fits");
        let dead_before = t.space().report().dead_bytes;
        t.live.note_ckpt_begun(9);
        assert!(t.settle_pair(hash, cold.to_raw(), winner.to_raw(), SettleCase::RefAtBoot));
        assert!(!t.contains_pair(hash, cold), "the pair is gone");
        let file = &t.live_set().files()[0];
        assert_eq!(file.live_count, 0, "uncounted as a marker's removal is");
        assert_eq!(file.unref_stamp, 9, "stamped as a marker's removal is");
        assert_eq!(file.dead_bytes, 8, "the floor of one slot and not the record's length");
        assert_eq!(t.space().report().dead_bytes, dead_before, "none to the space");
        assert_eq!(t.take_displacement_origins(hash, winner), vec![(cold.to_raw(), 9)]);
    }

    /// ADR-0174 D3 R8, a slot this life demoted: the exact death is
    /// charged, the survivor inherits the slot's origins and gains none
    /// — so a survivor already at the origin cap still takes a slot with
    /// no origins of its own, where the live form (`Exact`) could not.
    #[test]
    fn settle_pair_this_life_charges_exactly_and_inherits_without_chaining() {
        let mut t = table_at(0);
        let hash = t.hash_key(b"k");
        let old = t.insert(b"k", &[0x22; 100], hash).expect("fits");
        let old_len = t.record(old).encoded_len;
        let admitted = t.admit_inline(b"k", &[0x33; 100], t.blob.threshold()).expect("admitted");
        let newer = t
            .append(admitted, 1, crate::tiered::rooms::WriteClass::ADDS, Covered::logged())
            .expect("fits");
        t.index.insert(hash, newer);
        t.reloc_origins.insert((hash, old.to_raw()), vec![(7, 1)]);
        let dead_before = t.space().report().dead_bytes;
        let case = SettleCase::ThisLife { len: u32::try_from(old_len).expect("fits") };
        assert!(t.settle_pair(hash, old.to_raw(), newer.to_raw(), case));
        assert!(!t.contains_pair(hash, old));
        assert_eq!(t.space().report().dead_bytes, dead_before + old_len as u64, "exact death");
        assert_eq!(
            t.take_displacement_origins(hash, newer),
            vec![(7, 1)],
            "inherited, not chained"
        );

        // At the cap with nothing to inherit: `ThisLife` settles, `Exact` refuses.
        let admitted = t.admit_inline(b"k", &[0x44; 100], t.blob.threshold()).expect("admitted");
        let third = t
            .append(admitted, 2, crate::tiered::rooms::WriteClass::ADDS, Covered::logged())
            .expect("fits");
        t.index.insert(hash, third);
        t.reloc_origins.insert((hash, third.to_raw()), vec![(1, 1), (2, 1), (3, 1)]);
        let newer_len = u32::try_from(t.record(newer).encoded_len).expect("fits");
        let exact = SettleCase::Exact { len: newer_len };
        assert!(!t.settle_pair(hash, newer.to_raw(), third.to_raw(), exact), "no room to chain");
        assert!(t.contains_pair(hash, newer), "a refusal changes nothing");
        let this_life = SettleCase::ThisLife { len: newer_len };
        assert!(t.settle_pair(hash, newer.to_raw(), third.to_raw(), this_life));
        assert!(!t.contains_pair(hash, newer));
        assert_eq!(t.displacement_origins_len(hash, third), 3, "nothing gained");
    }
}
