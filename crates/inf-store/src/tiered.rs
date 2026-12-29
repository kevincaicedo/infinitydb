//! Tiered record table (M4-S02): the §7.3 index over the M4-S01 address
//! space. The index does not change shape — the frozen 8 B slot's 48-bit
//! field is reinterpreted as a [`LogicalAddr`] at table granularity
//! (`Index<TieredMode>`, monomorphized — memory-mode tables are untouched
//! by construction), and record fetch routes through the resolver.
//!
//! This module is **mechanism**; suspension policy stays with the caller
//! (L6): a lookup that lands on a cold candidate returns
//! [`TieredLookup::Cold`] — the command layer (S04's steel thread, S08's
//! hardened path) fetches the bytes through the tier store and settles the
//! candidate by the key they name, through [`KeySearch`]: on the ≈2⁻²²
//! fingerprint false positive it searches on with that record excluded.
//! Nothing here reads a disk byte or holds anything across a suspension:
//! every entry point takes and returns plain addresses, so the resumed
//! command re-resolves by contract (the M0 custody rule).
//!
//! Mutation surface (S02 + S05/S06): insert / [`update`] (the routed
//! entry — in-place above the ro-boundary, copy-to-tail below) /
//! overwrite (copy-to-tail mechanism) / delete. TTL, eviction pressure,
//! and WAL wiring arrive with the stories that own them (S07, S11).

pub mod compact;
pub mod promote;
pub mod replay;
pub mod shadow;

#[allow(clippy::disallowed_types, reason = "container: R")]
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use inf_foundation::bounded::CapCensus;
use inf_foundation::{BuildIntHasher, KeyHasher, LogicalAddr};

use inf_log::flush::{TierFileMeta, TierFlush, TierFlushError};
use inf_log::fs::SegmentFs;
use inf_log::{LiveSetFileEntry, MutationEffect, SealedExtent, StagedAt, StagingFull, StagingRing};

use crate::address_space::{
    AddrClass, AddressSpace, AddressSpaceConfig, FlushChunk, PlaceableLen, RecordLenMax, Room,
};
use crate::demote::DemotionConfig;
use crate::extents::BlobThreshold;
use crate::index::{Index, TieredMode};
use crate::instance::InstanceIssuer;
use crate::live_set::LiveSet;
use crate::record::{ExtentRef, RecordKind, RecordSpec, RecordView};
use crate::store::{DiskFullCause, OpError};
use crate::write_accounting::WriteAccounting;

use covered::{Covered, MoveRight};
use rooms::DiskLine;
use stored::{StoredBounds, StoredExtent, StoredForm, StoredInline, StoredLong};

mod covered;
mod extent;
mod flush;
mod landing;
mod measure;
pub mod need;
mod rooms;
mod seal_marks;
mod search;
pub mod select;
mod stored;

pub use flush::SealedFiles;
pub use landing::LandingOwed;
pub use search::{ColdCandidate, KeySearch, Probed, Standing};

// ---- shared data definitions (behaviour lives in the child modules) ----------

/// Answer of a tiered lookup. `Cold` is a *candidate*: the 22-bit
/// fingerprint matched but the key is on disk — the caller fetches,
/// verifies with [`TieredTable::decode_record`], and on mismatch retries
/// via `lookup` with the address added to `exclude`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum TieredLookup {
    /// RAM-resident, key verified.
    Ram(LogicalAddr),
    /// Cold candidate (addr < head) — fetch + verify, never trust.
    Cold(LogicalAddr),
    /// No live entry for this key.
    Miss,
}

/// Decoded view of one record's parts — the RAM read result and the
/// cold-fetch deserialization result share this shape.
#[derive(Copy, Clone, Debug)]
pub struct RecordParts<'a> {
    pub key: &'a [u8],
    /// Inline value bytes — for a [`TypeTag::StringExtent`]
    /// (crate::TypeTag::StringExtent) record these are the 24-byte
    /// reference ([`extent_ref`](Self::extent_ref) decodes it), never
    /// the value.
    pub value: &'a [u8],
    pub version: u32,
    pub encoded_len: usize,
    /// The record's type — walk drivers and cold-read consumers branch
    /// on it (an extent record's payload is elsewhere; M4-S17).
    pub type_tag: crate::record::TypeTag,
}

impl<'a> RecordParts<'a> {
    fn of(view: RecordView<'a>) -> RecordParts<'a> {
        RecordParts {
            key: view.key(),
            value: view.value(),
            version: view.version(),
            encoded_len: view.encoded_len(),
            type_tag: view.type_tag(),
        }
    }

    /// The out-of-line reference, when this record stores its value in
    /// a blob extent (ADR-0061 D2).
    #[must_use]
    pub fn extent_ref(&self) -> Option<ExtentRef> {
        match self.type_tag {
            crate::record::TypeTag::StringExtent => Some(ExtentRef::decode(self.value)),
            crate::record::TypeTag::String | crate::record::TypeTag::JsonDoc => None,
        }
    }
}

/// One durable-tiered namespace's record table on one cell (L1).
#[allow(clippy::disallowed_types, reason = "container: R")]
pub struct TieredTable {
    /// The key hash's secret (ADR-0232) — the node's one value, injected.
    hasher: KeyHasher,
    index: Index<TieredMode>,
    space: AddressSpace,
    /// The latest checkpoint walk's begin: the id it began under, which
    /// tells a pin its walk left behind (ADR-0057 A3), and the watermark it
    /// latched, which outlives the walk for the commit's seal request
    /// (ADR-0247 D3).
    walk_begun: Option<(u64, LogicalAddr)>,
    /// The addresses below its watermark that the pinned walk images
    /// (ADR-0260 D1): the winners of the tickets open as the walk began,
    /// ascending. Written by `begin_ckpt_walk` and emptied by
    /// `end_ckpt_walk`; at most `SHADOW_TICKETS_CAP` addresses (32 KiB,
    /// counted in the ticket registry's bytes).
    walk_image_addrs: Vec<u64>,
    live_bytes: u64,
    /// Dead record bytes of the mutable region, which no file is to hold while it
    /// stands (ADR-0266 D2): a death there adds, and the seal takes off what it
    /// passes.
    region_dead: u64,
    demote: DemotionConfig,
    /// The longest record the tail takes, `demote`'s own bound (ADR-0257
    /// D1): [`set_demotion`](Self::set_demotion) moves the two together.
    record_len_max: RecordLenMax,
    /// Who waits for room at the tail (ADR-0257 D4).
    need: need::RoomNeed,
    /// Record-start addresses the ro-boundary may seal to (ADR-0053 D2):
    /// the first record placed in each bucket of commit pages pushes its
    /// start. Address-ordered by construction (bump allocation); a capped
    /// deque on the cell's census, under `SEAL_MARKS` (stale marks pop as
    /// the boundary passes them).
    seal_marks: seal_marks::SealMarks,
    /// Flush-chunk ends appended but not yet confirmed (M4-S11, ADR-0056
    /// D3): ascending (the drive cursor is monotone), pruned below
    /// `flushed` after every confirm, capped by [`FLUSH_ENDS_CAP`]
    /// (overflow drops the smallest — a dominated confirm candidate;
    /// coarser confirmation, never a wrong boundary).
    flush_ends: VecDeque<u64>,
    /// The four write-path byte counters (M4-S13).
    write: WriteAccounting,
    /// Pipeline device bytes already folded into `write.flush_bytes`.
    /// The flush legs read the pipeline's monotone total and charge the
    /// delta once per slice (not per byte), so pairing a table with a
    /// recovered pipeline can never double-count and a slice that wrote
    /// nothing charges nothing.
    flush_device_seen: u64,
    /// Per-tier-file live-set counters (M4-S14, ADR-0058): fed by the
    /// same repoint/delete hooks as the space's dead-byte aggregate,
    /// filed by `flush_slice`, reconciled by the recovery appliers.
    live: LiveSet,
    /// Copy-forward configuration (M4-S15, ADR-0059 D1/D6).
    compact_cfg: compact::CompactionConfig,
    /// The in-flight compaction scan cursor — one candidate at a time
    /// (bounded state; ADR-0059 D2). `None` between candidates.
    compact: Option<compact::CompactCursor>,
    /// What the picker's last pass found of what a landing would give (ADR-0236
    /// A2.1); `None` from a landing to the pass after it.
    found: Option<landing::Found>,
    /// Whose the next turn of the read chain is (ADR-0058 A1.4).
    turns: measure::Turns,
    /// Relocation-origin map (M4-S15, ADR-0059 D9): for records
    /// relocated since their covering swap, the `(address, walk-stamp)`
    /// pairs un-superseded checkpoints may still reference, keyed by
    /// `(full hash, current address)`. Displacing mutations take these
    /// and stage one extra `ColdDisplace` per origin — the repair that
    /// keeps ADR-0057 D4's exact replay exact across unlogged
    /// relocations. Bounded: [`RELOC_ORIGIN_CAP`] origins per record
    /// (the scan defers at cap); entries drop at covering swaps;
    /// per-life (boot starts it empty — no live relocation exists).
    /// Hashed by `BuildIntHasher` (ADR-0093 A15): the key is a keyed
    /// SipHash output and an allocator-issued address, and a
    /// cell-resident map carries no per-process `RandomState` (L7).
    reloc_origins: HashMap<(u64, u64), Vec<(u64, u64)>, BuildIntHasher>,
    /// Blob-extent reference map + refcounts + reclaim queue (M4-S17,
    /// ADR-0061 D4/D5): fed by the same `note_death` routing as the
    /// live set; the checkpoint 0x05 section and the replay appliers
    /// rebuild it exactly at recovery.
    extents: crate::extents::ExtentRefs,
    /// Blob routing bounds (ADR-0061 D1; S19 owns the knob).
    blob: crate::extents::BlobConfig,
    /// Cell-local staging epoch: incremented per successful
    /// [`stage_wal`](Self::stage_wal). Extent deaths stamp with it and
    /// reclaim gates on `stamp ≤` the plane-supplied durable epoch —
    /// "the killing record is fsync-covered" in store-visible units
    /// (ADR-0061 D5).
    wal_epoch: u64,
    /// `DISK-BUDGET` (M4-S19, ADR-0062 D5): bounds tier files + extents.
    /// `0` = unbounded; nonzero drives the compaction pressure arm
    /// through [`disk_pressure`](Self::disk_pressure) and, since M4-S21
    /// (ADR-0063), the [`DiskAdmission`] bound enforced at the
    /// `append`/`append_extent` funnels.
    disk_budget_bytes: u64,
    /// Cached disk-admission verdict (M4-S21, ADR-0063 D2): re-derived
    /// from counted terms at the MAINTAIN cadence, debited per
    /// placement in between — the M1-S07 cached-flag pattern hardened
    /// into a countdown so between-round staleness cannot leak the RAM
    /// window past the budget.
    disk_admit: DiskAdmission,
    /// Pressure asked compaction for space and no eligible file had a
    /// dead byte — ADR-0059 D1's `nothing_compactable` verdict, counted
    /// (ADR-0063 D5: the honest "genuinely full of live data" alarm).
    compact_idle_pressure: u64,
    /// Read-driven promotion admission (M4.5-S30, ADR-0085 D6): the
    /// `tiered-promote-on-read` CONFIG key, pushed per cell. Disabled
    /// is fully inert (no filter traffic — the pre-S30 read path).
    promote_enabled: bool,
    /// The second-touch admission filter (ADR-0085 D2): 64 KiB fixed,
    /// direct-mapped, no per-record metadata — the bounded form of the
    /// LRU machinery §9 refuses.
    promote_filter: promote::PromoteFilter,
    /// Promotion observability (ADR-0085 D6) — `INFO tiering` renders
    /// these; the A/B and the DST oracles read them.
    promote_stats: promote::PromotionCounters,
    /// Shadow-slot tickets (M4.5-S37, ADR-0093): the open `(hash, cold,
    /// winner)` pairs, the record pin's source, the reconciler's work
    /// list — a projection of the index, rebuilt at recovery.
    shadow: shadow::ShadowSet,
}

/// Cached disk-admission state (M4-S21, ADR-0063 D2). Two legs: the
/// budget countdown (`headroom`) and the device latch. Refreshed where
/// both halves of `disk_used` are simultaneously fresh — after the
/// flush leg of a MAINTAIN round — and recomputed on budget hot-reload
/// once a usage snapshot exists. Until the first refresh admission is
/// open: recovery's re-appends replay bytes the prior life already
/// admitted, and refusing them would turn a full disk into a boot
/// failure (D5 — boot performs no tier writes).
#[derive(Copy, Clone, Debug, Default)]
struct DiskAdmission {
    /// Bytes that writes which add live bytes may still take (ADR-0266 D2), below
    /// 0 where the disk stands above their line; `None` = unbounded (zero budget,
    /// or no usage snapshot yet).
    headroom: Option<i64>,
    /// How much further a rewrite goes than an add: fixed for the turn, so that
    /// one debit keeps both.
    rewrites_further: i64,
    /// Device leg (ADR-0063 D4): a tier-flush write refused with
    /// ENOSPC; cleared by the next successful flush barrier — MAINTAIN
    /// retries the unflushed backlog, so recovery is automatic.
    device_full: bool,
    /// The tier-file byte half at the last refresh (`None` = never
    /// refreshed). Lets `set_disk_budget` recompute without the plane.
    last_tier_bytes: Option<TierFileBytes>,
    /// Where the filed bytes ended then: a span that a round files between two looks
    /// is not in that half yet.
    filed: u64,
    /// `disk_used` at the last recompute — the refusal payload numbers.
    used: u64,
    /// The longest write that adds live bytes among those refused, until a
    /// recompute finds room for it, or that the live bytes leave it none, or
    /// compaction finds no dead byte left to give; 0 where there is none. The few
    /// bytes a recompute may leave are no room for that write.
    refused_add: u64,
    /// The same of the rewrites, which one number for both would forget late.
    refused_rewrite: u64,
    /// The live bytes as the turn's first refused write found them.
    live: Option<u64>,
    /// Typed refusals issued (observable; `INFO tiering`).
    refusals: u64,
    /// Bytes of the emptied files that wait for a landing or their unlink, as
    /// the last pick counted them (observable; `INFO tiering`).
    waiting: u64,
}

/// What the plane counts of a table's tier files on the disk (ADR-0063 D2): it
/// owns them, and the store asks nobody.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct TierFileBytes {
    /// Every tier file's, a retired one's until its unlink is done.
    pub used: u64,
    /// Those of `used` whose file a landing retired: the live set holds it no
    /// more, and its unlink's result is still out.
    pub unlinking: u64,
}

impl TierFileBytes {
    /// `used` bytes with no unlink out.
    #[must_use]
    pub const fn standing(used: u64) -> TierFileBytes {
        TierFileBytes { used, unlinking: 0 }
    }
}

impl DiskAdmission {
    /// The one test of disk pressure, for the write that is refused and for
    /// the compaction that gives the space back (ADR-0063 D2): whether a
    /// placement of `bytes` is refused, and by which leg.
    fn short_of(&self, bytes: u64, line: DiskLine, budget: u64) -> Option<DiskFullCause> {
        if self.device_full {
            return Some(DiskFullCause::Device);
        }
        let further = if line.rewrites() { self.rewrites_further } else { 0 };
        let room = self.headroom?.saturating_add(further);
        // A length above the signed range fits no room.
        let fits = i64::try_from(bytes).is_ok_and(|bytes| bytes <= room);
        (!fits).then_some(DiskFullCause::Budget { used: self.used, budget })
    }

    /// The bytes that a landing already gave up and the disk still holds, as the
    /// picker reads them.
    fn unlinking(&self) -> u64 {
        // The planted canary counts none: beside a file whose unlink is out,
        // one more is taken past the budget.
        if cfg!(inf_canary_pick_forgets_unlinks) { 0 } else { self.given_up() }
    }

    /// Those bytes as the sums read them, in the same count as the `used` they are
    /// part of.
    fn given_up(&self) -> u64 {
        self.last_tier_bytes.map_or(0, |bytes| bytes.unlinking)
    }

    /// A landing gives up files of `bytes`: they are on their way out from this
    /// step on, whoever asks before the cell counts them.
    fn note_given_up(&mut self, bytes: u64) {
        if let Some(counted) = &mut self.last_tier_bytes {
            counted.unlinking += bytes;
        }
    }

    /// Whether compaction works for a refused write: a new byte, or the longest
    /// one that stands refused at either line, does not fit.
    fn asked(&self, budget: u64) -> bool {
        // Canary: a refusal is forgotten at the recompute behind it.
        let forgets = cfg!(inf_canary_disk_refusal_forgotten);
        let (add, rewrite) =
            if forgets { (0, 0) } else { (self.refused_add, self.refused_rewrite) };
        self.short_of(add.max(1), DiskLine::ADDS, budget).is_some()
            || rewrite > 0 && self.short_of(rewrite, DiskLine::REWRITES, budget).is_some()
    }

    /// Whether a write stands refused, at either line.
    fn refused(&self) -> bool {
        self.refused_add > 0 || self.refused_rewrite > 0
    }

    /// Nothing is left to give: the refused writes ask for no more.
    fn forget_refused(&mut self) {
        (self.refused_add, self.refused_rewrite) = (0, 0);
    }
}

/// Cap on remembered relocation origins per record (ADR-0059 D9): a
/// record at cap defers further relocation until a covering swap
/// drains its entry — deferral, never growth. Public for the plane (ADR-0093
/// A11): the delete run's marker budget derives from it; the write admission's
/// (`staged_worst`) is the literal `4 * marker`, which restates
/// `RELOC_ORIGIN_CAP + 1`.
pub const RELOC_ORIGIN_CAP: usize = 3;

/// Cap on retained unconfirmed flush-chunk ends (~32 KiB worst case).
const FLUSH_ENDS_CAP: usize = 4096;

/// Which length bound refused a placement — the typed length refusals of
/// `append` and of boot replay's entries (ADR-0174 D1).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum LengthBound {
    /// The key is longer than `MAX_KEY_LEN`.
    Key,
    /// The value is longer than `MAX_VAL_LEN`.
    Value,
    /// An inline value at or above `BLOB-THRESHOLD`: it takes the extent
    /// path (ADR-0061 D1).
    BlobThreshold,
    /// The record is longer than half the ring that the settings in force
    /// derive (ADR-0257 D1).
    InlineRecord,
    /// The extent is longer than the blob maximum.
    BlobMax,
    /// The extent's disk admission cost is not representable.
    AdmissionCost,
}

/// A length refusal: the bound, the length that crossed it and the
/// bound's value, all in bytes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LengthRefusal {
    pub bound: LengthBound,
    pub len: u64,
    pub limit: u64,
}

impl LengthRefusal {
    fn new(bound: LengthBound, len: usize, limit: usize) -> LengthRefusal {
        LengthRefusal { bound, len: len as u64, limit: limit as u64 }
    }

    /// Refuses `len` above `limit`.
    fn check(bound: LengthBound, len: usize, limit: usize) -> Result<(), LengthRefusal> {
        if len > limit {
            return Err(LengthRefusal::new(bound, len, limit));
        }
        Ok(())
    }
}

impl From<LengthRefusal> for OpError {
    fn from(_: LengthRefusal) -> OpError {
        OpError::TooLarge
    }
}

impl core::fmt::Display for LengthRefusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (what, bound) = match self.bound {
            LengthBound::Key => ("key", "the longest key"),
            LengthBound::Value => ("value", "the longest value"),
            LengthBound::BlobThreshold => ("inline value", "BLOB-THRESHOLD"),
            LengthBound::InlineRecord => ("record", "half the ring"),
            LengthBound::BlobMax => ("extent", "the blob maximum"),
            LengthBound::AdmissionCost => ("extent", "the representable admission cost"),
        };
        write!(f, "a {}-byte {what} crosses {bound} ({} bytes)", self.len, self.limit)
    }
}

/// What a move of a cold record's image to the tail answers. Each caller,
/// a promotion and copy-forward, matches it whole: the two refusals differ
/// in what makes them pass.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Relocated {
    /// The image stands at this address.
    Placed(LogicalAddr),
    /// The window is full until the head reaches this address, or the tail
    /// where it lies above that: the caller ends its slice (ADR-0059 D6,
    /// never a suspension inside the MAINTAIN round), and one that comes back
    /// leaves it as its need (ADR-0257 D4). `None` at the end of the address
    /// space, where no address helps.
    Wait(Option<LogicalAddr>),
    /// The record is longer than the tail takes under the settings in force
    /// ([`RecordLenMax`]), so it stays cold while they stand: a tier file
    /// keeps what a larger budget wrote.
    Long,
}

/// An inline placement the length refusals admitted, a new write's
/// (`admit_inline`) or a stored record's (`StoredInline`): the key and value
/// with the record's encoded length, so a placement writes what was admitted
/// and checks nothing twice.
#[derive(Debug)]
pub(crate) struct AdmittedInline<'a> {
    key: &'a [u8],
    value: &'a [u8],
    len: PlaceableLen,
}

/// What one [`TieredTable::flush_slice`] round did (observability; the
/// storm/DST oracles assert against these).
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct FlushSliceOutcome {
    /// Record bytes appended to tier files this slice.
    pub appended_bytes: u64,
    /// ADR-0052 D2 sealed-dead gaps crossed (file sealed, no bytes).
    pub gaps_crossed: u32,
    /// Files sealed this slice (capacity, gap).
    pub files_sealed: u32,
    /// How far `flushed` advanced this slice, in bytes.
    pub confirmed_bytes: u64,
}

impl TieredTable {
    /// `None` when the ring reservation fails (namespace creation surfaces
    /// it typed). `census` is the cell's cap census (ADR-0163 D2), which
    /// the host passes: the table's capped holders register on it, and no
    /// table mints one or holds a default. `issuer` is the cell's, for the
    /// record table's stamp (ADR-0213 D1).
    #[allow(clippy::disallowed_types, reason = "container: R")]
    pub fn new(
        config: AddressSpaceConfig,
        demote: DemotionConfig,
        initial_keys: usize,
        hasher: KeyHasher,
        census: &Rc<CapCensus>,
        issuer: &mut InstanceIssuer,
    ) -> Option<TieredTable> {
        let mut space = AddressSpace::new(config, census)?;
        // The budget admission bound (ADR-0053 D1): alloc refuses — and
        // backpressure engages — at `budget + slice`, not at the (up to
        // 2×) ring wall. Nonsense budgets refuse typed here.
        let window = demote.mem_budget_bytes.checked_add(demote.slice_bytes)?;
        if window < 4 * space.page_bytes() {
            return None;
        }
        space.set_window_limit(window);
        let record_len_max = Self::record_len_max_in(&space, &demote);
        let seal_marks =
            seal_marks::SealMarks::new(space.ring_bytes(), space.page_bytes(), census).ok()?;
        Some(TieredTable {
            hasher,
            index: Index::with_capacity(initial_keys.max(64), issuer.mint()),
            space,
            walk_begun: None,
            walk_image_addrs: Vec::new(),
            live_bytes: 0,
            region_dead: 0,
            demote,
            record_len_max,
            need: need::RoomNeed::default(),
            seal_marks,
            flush_ends: VecDeque::new(),
            write: WriteAccounting::default(),
            flush_device_seen: 0,
            live: LiveSet::new(config.life_origin.to_raw()),
            compact_cfg: compact::CompactionConfig::default(),
            compact: None,
            found: None,
            turns: measure::Turns::default(),
            reloc_origins: HashMap::default(),
            extents: crate::extents::ExtentRefs::new(),
            blob: Self::clamp_blob_config(record_len_max, crate::extents::BlobConfig::default()),
            wal_epoch: 0,
            disk_budget_bytes: 0,
            disk_admit: DiskAdmission::default(),
            compact_idle_pressure: 0,
            promote_enabled: true,
            promote_filter: promote::PromoteFilter::new(),
            promote_stats: promote::PromotionCounters::default(),
            shadow: shadow::ShadowSet::new(),
        })
    }

    /// The key hash under this table's secret (ADR-0232) — the same value the
    /// node's memory-mode stores compute for the key, whatever the table mode.
    /// An instance method: a hash is meaningful only to the table whose hasher
    /// computed it.
    #[inline]
    #[must_use]
    pub fn hash_key(&self, key: &[u8]) -> u64 {
        self.hasher.hash(key)
    }

    /// This table's key hasher.
    #[inline]
    #[must_use]
    pub fn hasher(&self) -> KeyHasher {
        self.hasher
    }

    /// Probe groups in the index (the SCAN cursor space; the rebuild's
    /// walk) — tests that craft home-group collisions size by it.
    #[must_use]
    pub fn index_group_count(&self) -> usize {
        self.index.group_count()
    }

    /// Read-only DST digest of every index entry and resident record (ADR-0137).
    /// Cold bytes are covered by the simulator's separate disk-image digest.
    pub fn simulation_digest(&self) -> crate::StateDigest {
        let mut digest = crate::StateDigest::default();
        for group in 0..self.index.group_count() {
            self.index.scan_home_group_ext(group, |addr, hash| {
                let mut entry = inf_foundation::hash64(&addr.to_raw().to_le_bytes(), hash);
                if addr.to_raw() >= self.space.head().to_raw() {
                    let parts = self.record(addr);
                    entry =
                        inf_foundation::hash64(self.record_bytes(addr, parts.encoded_len), entry);
                }
                digest.entries += 1;
                digest.digest = digest.digest.wrapping_add(entry);
            });
        }
        digest
    }

    /// Probe-line prefetch (the batch pipeline's phase 1 — L3).
    #[inline]
    pub fn prefetch(&self, hash: u64) {
        self.index.prefetch(hash);
    }

    /// Unverified-candidate record prefetch (phase 2): prefetches the
    /// candidate's record head lines **only when RAM-resident** — cold
    /// addresses are skipped (they suspend in S08 anyway; prefetching
    /// disk is meaningless).
    #[inline]
    pub fn prefetch_candidate(&self, hash: u64) {
        if let Some(addr) = self.index.find(hash, |_| true)
            && self.space.resolve(addr) != AddrClass::Cold
        {
            let head = self.space.bytes(addr, crate::record::HEADER_LEN).as_ptr();
            inf_simd::prefetch_read(head);
            inf_simd::prefetch_read(head.wrapping_add(64));
        }
    }

    /// Index lookup through the resolver. RAM candidates verify the key
    /// here; cold candidates return for the caller to fetch + verify
    /// (`exclude` carries fetched-and-mismatched addresses on retry — the
    /// false-positive path, ≈2⁻²² per candidate).
    pub fn lookup(&self, key: &[u8], hash: u64, exclude: &[LogicalAddr]) -> TieredLookup {
        debug_assert_eq!(hash, self.hash_key(key));
        let mut cold_candidate = None;
        let ram_hit = self.index.find(hash, |addr| match self.space.resolve(addr) {
            AddrClass::Mutable | AddrClass::ReadOnly => self.record(addr).key == key,
            AddrClass::Cold => {
                if cold_candidate.is_none() && !exclude.contains(&addr) {
                    cold_candidate = Some(addr);
                }
                false // keep probing — a RAM entry may still verify
            }
        });
        match (ram_hit, cold_candidate) {
            (Some(addr), _) => TieredLookup::Ram(addr),
            (None, Some(addr)) => TieredLookup::Cold(addr),
            (None, None) => TieredLookup::Miss,
        }
    }

    /// Whether the exact `(hash, addr)` pair is slotted — the sidecar's
    /// 64-bit hash, never the fingerprint (the oracles' and the DST's
    /// probe; ADR-0093's tickets are defined on this relation).
    #[must_use]
    pub fn contains_pair(&self, hash: u64, addr: LogicalAddr) -> bool {
        self.index.contains_pair(hash, addr)
    }

    /// Reads a RAM-resident record (header first, then the exact slice —
    /// the `record_at` shape over the resolver).
    ///
    /// # Panics
    /// Panics when `addr` is cold — RAM access below the head is a
    /// resolver bypass (the address space enforces it).
    pub fn record(&self, addr: LogicalAddr) -> RecordParts<'_> {
        let head = self.space.bytes(addr, crate::record::HEADER_LEN);
        let full_len = crate::record::encoded_len_from_header(head);
        RecordParts::of(RecordView::new(self.space.bytes(addr, full_len)))
    }

    /// Deserializes a cold-fetched record image (the S04/S08 resume path
    /// and the test oracle's simulated tier store). The bytes come from a
    /// CRC-protected tier page; the type tag is checked under `debug_assert!`
    /// only (`RecordView::new`), so a release build reads them with no typed
    /// refusal.
    pub fn decode_record(bytes: &[u8]) -> RecordParts<'_> {
        RecordParts::of(RecordView::new(bytes))
    }

    /// Number of bytes the record's fixed header is (the cold-read
    /// first-window size — S04/S08 read at least this much before they
    /// can size the full fetch).
    pub const RECORD_HEADER_LEN: usize = crate::record::HEADER_LEN;

    /// Bytes from a record's start that always hold its key: the fixed
    /// header, the TTL extension and the longest key (`key_from_prefix`'s
    /// bound). The tier format's one key-window bound: the boot settle
    /// read returns it and the cold-prefix readers ask for it.
    pub const KEY_PREFIX_LEN: usize = inf_log::TIER_KEY_WINDOW_BYTES;

    /// Decodes just the key from a record *prefix* (the SCAN cold-read
    /// window): `Some` when the prefix covers the header, the TTL
    /// extension when present, and the whole key — at most 268 bytes
    /// from the record's start, so one cold window always holds it.
    /// `None` means the prefix stops inside the key: naming a key must
    /// never require the value's bytes.
    #[must_use]
    pub fn key_from_prefix(bytes: &[u8]) -> Option<&[u8]> {
        crate::record::key_from_prefix(bytes)
    }

    /// Sizes a full record from its fixed header alone (the cold-read
    /// two-round contract: a first aligned window covers at least the
    /// header; if the record overruns the window, the exact remainder is
    /// fetched in one more read — S08 replaces the second round with
    /// bounded chunked staging).
    ///
    /// # Panics
    /// Debug-panics when `head` is shorter than the fixed header.
    pub fn record_len_from_header(head: &[u8]) -> usize {
        crate::record::encoded_len_from_header(head)
    }

    /// The record's version, from its fixed header alone.
    ///
    /// # Panics
    /// Debug-panics when `head` is shorter than the fixed header.
    pub fn record_version_from_header(head: &[u8]) -> u32 {
        RecordView::new(head).version()
    }

    /// Inserts a record for an absent key (the caller looked up first —
    /// the memory-mode `write_record` precondition, kept).
    pub fn insert(&mut self, key: &[u8], value: &[u8], hash: u64) -> Result<LogicalAddr, OpError> {
        self.insert_under(key, value, hash, self.blob.threshold())
    }

    /// [`insert`](Self::insert) by a command that read its namespace's
    /// threshold at its head and keeps it to its end (ADR-0255 D2).
    pub fn insert_under(
        &mut self,
        key: &[u8],
        value: &[u8],
        hash: u64,
        threshold: BlobThreshold,
    ) -> Result<LogicalAddr, OpError> {
        // Absence precondition: no RAM-verified hit. A `Cold` answer is
        // NOT presence — a 2⁻²² fingerprint collision with a cold slot
        // legally reports a candidate for an absent key, so asserting
        // `Miss` here would panic on legal input.
        debug_assert_eq!(hash, self.hash_key(key));
        debug_assert!(
            self.index
                .find(hash, |addr| {
                    addr.to_raw() >= self.space.head().to_raw() && self.record(addr).key == key
                })
                .is_none(),
            "insert of a RAM-verified present key"
        );
        let admitted = self.admit_inline(key, value, threshold)?;
        self.insert_admitted(admitted, hash)
    }

    /// [`insert`](Self::insert) of a record the length refusals already
    /// admitted (boot replay admits before it asks for room).
    pub(super) fn insert_admitted(
        &mut self,
        admitted: AdmittedInline<'_>,
        hash: u64,
    ) -> Result<LogicalAddr, OpError> {
        // Before the index grows: a refusal mutates nothing (ADR-0063 D1).
        let addr = self.append(admitted, 0, DiskLine::ADDS, Covered::logged())?;
        if self.index.needs_grow() {
            // Sidecar-only re-placement: cold-addressed slots re-place
            // without a record read (§3.3 — the closure has no record
            // access, so this is structural, not reviewed-for).
            self.index.grow(|_, ext| ext);
        }
        self.index.insert(hash, addr);
        Ok(addr)
    }

    /// Routed mutation for a present key (M4-S05): an exact-fit new record
    /// image for an address still in the **mutable region** rewrites in
    /// place — same bytes footprint, version bumped, index and accounting
    /// untouched. Everything else (size change, or the record is sealed/
    /// cold) routes to [`overwrite`](Self::overwrite) — copy-to-tail, the
    /// emergent hot/cold filter (§9).
    ///
    /// The in-place rule is the M1 `Arena::resize_in_place` rule under
    /// exact bump allocation: the region has no size classes, so "same
    /// class" degenerates to "same encoded length". The boundary decision
    /// is the resolver's `Mutable` classification (one compare beyond the
    /// tail check), and [`AddressSpace::bytes_mut`] structurally refuses
    /// addresses below the ro-boundary even if routing here were wrong —
    /// the §3.1 corollary is enforced twice, not reviewed for.
    pub fn update(
        &mut self,
        key: &[u8],
        value: &[u8],
        hash: u64,
        old: LogicalAddr,
        old_len: usize,
        old_version: u32,
    ) -> Result<LogicalAddr, OpError> {
        let threshold = self.blob.threshold();
        self.update_under(key, value, hash, (old, old_len, old_version), threshold)
    }

    /// [`update`](Self::update) of the record `old` names, its address,
    /// length and version, by a command that read its namespace's threshold
    /// at its head and keeps it to its end (ADR-0255 D2).
    pub fn update_under(
        &mut self,
        key: &[u8],
        value: &[u8],
        hash: u64,
        (old, old_len, old_version): (LogicalAddr, usize, u32),
        threshold: BlobThreshold,
    ) -> Result<LogicalAddr, OpError> {
        debug_assert_eq!(hash, self.hash_key(key));
        let spec = RecordSpec {
            key,
            value,
            version: old_version.wrapping_add(1),
            expire_at_ms: None,
            kind: RecordKind::String { raw: false },
        };
        // The in-place branch additionally requires the OLD record to be
        // a plain string (one RAM byte — legal, the branch already
        // proved `Mutable`): a same-length in-place rewrite over a
        // `StringExtent` record would replace the reference without its
        // death ever reaching the refcount hook — the extent-leak shape
        // ADR-0061 D4 closes at exactly this condition.
        if spec.encoded_len() == old_len
            && self.space.resolve(old) == AddrClass::Mutable
            && self.space.bytes(old, 1)[0] >> 4 == crate::record::TypeTag::String as u8
        {
            spec.write(self.space.bytes_mut(old, old_len));
            // An in-place rewrite never reaches `append`, and it is a
            // user write of a full record image — charge it here or the
            // exact-fit workload reports an infinite write amplification
            // (M4-S13).
            self.write.user_bytes += (key.len() + value.len()) as u64;
            return Ok(old);
        }
        let admitted = self.admit_inline(key, value, threshold)?;
        self.overwrite_admitted(admitted, hash, old, old_len, old_version)
    }

    /// Overwrites the record at `old` (key-verified by the caller's
    /// lookup): copy-to-tail + index repoint + version bump — the S06
    /// shape, address never rewritten in place (§3.1). `old_len` and
    /// `old_version` come from the caller's verified view (RAM read or
    /// cold fetch) — for a cold `old`, reading it here would be a
    /// synchronous disk touch.
    pub fn overwrite(
        &mut self,
        key: &[u8],
        value: &[u8],
        hash: u64,
        old: LogicalAddr,
        old_len: usize,
        old_version: u32,
    ) -> Result<LogicalAddr, OpError> {
        let admitted = self.admit_inline(key, value, self.blob.threshold())?;
        self.overwrite_admitted(admitted, hash, old, old_len, old_version)
    }

    /// [`overwrite`](Self::overwrite) of a record the length refusals
    /// already admitted.
    pub(super) fn overwrite_admitted(
        &mut self,
        admitted: AdmittedInline<'_>,
        hash: u64,
        old: LogicalAddr,
        old_len: usize,
        old_version: u32,
    ) -> Result<LogicalAddr, OpError> {
        let line = self.line_over((old, old_len), admitted.len.bytes() as u64);
        let new_addr =
            self.append(admitted, old_version.wrapping_add(1), line, Covered::logged())?;
        self.index.replace(hash, old, new_addr);
        self.shadow_note_moved(hash, old, new_addr);
        self.note_death(old, old_len as u64);
        Ok(new_addr)
    }

    /// Deletes the record at `addr` (key-verified by the caller's lookup).
    /// For a cold record this touches the index and accounting only —
    /// never a cold read (§3.3).
    ///
    /// # Panics
    /// Panics when an open shadow ticket names `addr` as its winner
    /// (ADR-0093 D3/I7): the caller resolves the ticket first — a
    /// deleted key must never resurface with its unverified twin's
    /// value, and the plane's obligation is mechanical here.
    pub fn delete(&mut self, hash: u64, addr: LogicalAddr, len: usize) {
        assert!(
            self.shadow_of_winner(addr).is_none(),
            "delete of a shadow winner before its ticket resolved"
        );
        self.index.remove(hash, addr);
        self.shadow_note_removed(addr);
        self.note_death(addr, len as u64);
    }

    /// Live keys: the index minus the open shadow tickets (ADR-0093 D3
    /// — each ticket is exactly one extra slot for one key).
    #[inline]
    pub fn len(&self) -> usize {
        self.index.len() - self.shadow_pending()
    }

    /// True when empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    // ---- demotion slices (M4-S07, ADR-0053) ----

    /// This table's demotion configuration.
    #[inline]
    pub fn demotion(&self) -> DemotionConfig {
        self.demote
    }

    /// Hot-reloads the demotion configuration (M4-S19, ADR-0062 D3):
    /// budget/fraction/slice moves apply to future sealing and admission
    /// only — the ring reservation is fixed at construction, so a budget
    /// whose window would not fit the reserved ring refuses typed
    /// (drop + recreate is the growth path). Shrinks apply immediately;
    /// the pressure machinery engages on the next MAINTAIN round.
    ///
    /// # Errors
    /// A static reason (the command layer wraps it into the reply).
    pub fn set_demotion(&mut self, demote: DemotionConfig) -> Result<(), &'static str> {
        let window = demote
            .mem_budget_bytes
            .checked_add(demote.slice_bytes)
            .ok_or("MEM-BUDGET + MAINTAIN-SLICE overflows")?;
        if window < 4 * self.space.page_bytes() {
            return Err("MEM-BUDGET + MAINTAIN-SLICE is below four commit pages");
        }
        let ring = self.space.report().reserved_bytes;
        if window > ring {
            return Err("MEM-BUDGET exceeds the reserved ring — drop and recreate the \
                        namespace at the larger budget (ADR-0062 D3)");
        }
        self.demote = demote;
        self.space.set_window_limit(window);
        let bound = Self::record_len_max_in(&self.space, &demote);
        let before = core::mem::replace(&mut self.record_len_max, bound);
        self.demotion_moved(before);
        Ok(())
    }

    /// The bound of `demote` over this life's ring, which `prospect` asks
    /// too: the ring those settings derive is never the longer one, a boot's
    /// being that ring and a hot change being refused past it.
    fn record_len_max_in(space: &AddressSpace, demote: &DemotionConfig) -> RecordLenMax {
        let bound = demote.record_len_max().min(RecordLenMax::in_ring(space.ring_bytes()));
        // Half of the least power of two that holds the window is no longer
        // than the window's whole pages, so a flush and a release always make
        // room for a record of the bound.
        debug_assert!(bound.bytes() <= space.window_limit(), "the bound above the window");
        bound
    }

    /// This table's disk budget (`0` = unbounded).
    #[inline]
    pub fn disk_budget(&self) -> u64 {
        self.disk_budget_bytes
    }

    /// Hot-reloads the disk budget (ADR-0062 D5 / ADR-0063 D2): a
    /// pressure threshold and an admission input. Recomputes the cached
    /// admission verdict when a usage snapshot exists; before the first
    /// [`refresh_disk_admission`](Self::refresh_disk_admission) the
    /// verdict stays open (recovery replay must never be refused).
    pub fn set_disk_budget(&mut self, bytes: u64) {
        self.disk_budget_bytes = bytes;
        if let Some(bytes) = self.disk_admit.last_tier_bytes {
            self.recompute_disk_admission(bytes.used);
        }
    }

    /// Re-derives the disk-admission verdict from counted terms (M4-S21,
    /// ADR-0063 D2). Call at the MAINTAIN point where both usage halves
    /// are fresh — after the flush leg (tier-file bytes just moved) and
    /// the reclaim leg (extent bytes just moved) — the same cadence the
    /// [`disk_pressure`](Self::disk_pressure) poll already rides.
    pub fn refresh_disk_admission(&mut self, bytes: TierFileBytes) {
        self.disk_admit.last_tier_bytes = Some(bytes);
        self.disk_admit.filed = self.live.filed_end();
        if bytes.unlinking == 0 {
            self.live.note_unlinked();
        }
        self.recompute_disk_admission(bytes.used);
    }

    fn recompute_disk_admission(&mut self, tier_file_bytes: u64) {
        debug_assert_eq!(
            self.region_dead,
            self.live.pending_dead_in(self.space.ro_boundary().to_raw(), u64::MAX),
            "the count of the region's dead bytes is not its spans'"
        );
        debug_assert!(
            self.live.filed_end() >= self.space.flushed().to_raw()
                || cfg!(inf_canary_gap_left_unfiled),
            "the flush moved without the end of what is filed"
        );
        let used = self.disk_used(tier_file_bytes);
        (self.disk_admit.used, self.disk_admit.live) = (used, None);
        if self.disk_budget_bytes == 0 {
            self.disk_admit.headroom = None;
            self.disk_admit.forget_refused();
            return;
        }
        let sums = self.disk_sums(used);
        let adds = sums.room_for_adds();
        self.disk_admit.refused_add =
            self.still_refused(self.disk_admit.refused_add, adds, DiskLine::ADDS);
        let rewrites = sums.room_for_rewrites(self.disk_admit.refused_add > 0);
        self.disk_admit.refused_rewrite =
            self.still_refused(self.disk_admit.refused_rewrite, rewrites, DiskLine::REWRITES);
        self.disk_admit.headroom = Some(adds);
        self.disk_admit.rewrites_further = rewrites - adds;
    }

    /// `bytes`, the longest write refused by its line, where it still is and the
    /// dead bytes would let it in; else 0.
    fn still_refused(&mut self, bytes: u64, room: i64, line: DiskLine) -> u64 {
        let refused = i128::from(bytes) > i128::from(room.max(0));
        if refused && self.dead_bytes_would_do(bytes, line) { bytes } else { 0 }
    }

    /// What the budget bounds, now: the disk usage of the last refresh's tier
    /// files with every byte still to be filed. `None` where nothing bounds
    /// it: no budget, or no usage snapshot yet.
    fn disk_projected(&self) -> Option<u64> {
        let bytes = self.disk_admit.last_tier_bytes.filter(|_| self.disk_budget_bytes > 0)?;
        Some(self.disk_sums(self.disk_used(bytes.used)).gross)
    }

    /// The current disk-admission refusal cause, if admission is closed to a write
    /// that adds bytes (`INFO tiering`). A write asks [`full_for`](Self::full_for).
    #[must_use]
    pub fn disk_full(&self) -> Option<DiskFullCause> {
        self.disk_admit.short_of(1, DiskLine::ADDS, self.disk_budget_bytes)
    }

    /// Refuses the write of a value of `value_len` bytes at `key` ahead of its
    /// placement, where admission is closed for any byte (ADR-0063 D2).
    ///
    /// One that takes an extent is refused before it waits for the extent's
    /// turn, and before `ExtentWriter::create`. One that stays inline is let by
    /// at a closed budget: in place it takes no byte (ADR-0063 D1), and else its
    /// placement refuses it. A full device refuses it here, in place too, which
    /// departs from D1: the next boot's replay appends each logged rewrite
    /// (ADR-0174 D2) and is refused where the device has no room for them, and
    /// no checkpoint that would end the log lands there.
    ///
    /// Counted and remembered as each refused write is: one that is not would
    /// ask for no compaction and for no landing. Asked by the write's own line
    /// (ADR-0266 D1): `old` is the record it displaces.
    pub fn full_for(
        &mut self,
        key: &[u8],
        value_len: usize,
        takes_extent: bool,
        old: Option<(LogicalAddr, usize)>,
    ) -> Option<DiskFullCause> {
        // Canaries: a full budget refuses a write in place, asked as new bytes, and
        // a full device lets one in.
        let device = self.disk_admit.device_full && !cfg!(inf_canary_full_device_lets_in_place);
        if !(takes_extent || device || cfg!(inf_canary_full_refuses_in_place)) {
            return None;
        }
        let record = (Self::RECORD_HEADER_LEN + key.len()) as u64;
        let bytes = match takes_extent {
            true => record.saturating_add(inf_log::blob::extent_device_bytes(value_len as u64)),
            false => record + value_len as u64,
        };
        let line = match cfg!(inf_canary_full_refuses_in_place) {
            true => DiskLine::ADDS,
            false => self.line_of(old, bytes),
        };
        let full = self.disk_admit.short_of(1, line, self.disk_budget_bytes)?;
        let admitted = self.disk_admit_write(bytes, line);
        debug_assert_eq!(admitted, Err(OpError::DiskFull(full)), "closed for one byte");
        Some(full)
    }

    /// Whether the disk budget refuses a new record of `bytes` now, which is
    /// neither counted nor remembered: for a write that knows another way in
    /// (ADR-0266 D1).
    #[must_use]
    pub fn budget_refuses_add(&self, bytes: usize) -> bool {
        let short = self.disk_admit.short_of(bytes as u64, DiskLine::ADDS, self.disk_budget_bytes);
        matches!(short, Some(DiskFullCause::Budget { .. }))
    }

    /// Typed `DISKFULL` refusals issued by this table (observable).
    #[must_use]
    pub fn diskfull_refusals(&self) -> u64 {
        self.disk_admit.refusals
    }

    /// `disk_used` at the last admission recompute — the enforced
    /// snapshot (`INFO tiering`; 0 until the plane first refreshes).
    #[must_use]
    pub fn disk_admission_used(&self) -> u64 {
        self.disk_admit.used
    }

    /// Bytes of this table's emptied tier files that the disk still holds:
    /// a checkpoint's landing gives them back, and then their unlink. As
    /// compaction's last pick counted them (`INFO tiering`); while a scan or a
    /// walk is out none is made.
    #[must_use]
    pub fn disk_waiting_bytes(&self) -> u64 {
        self.disk_admit.waiting
    }

    /// Times pressure asked compaction for space and nothing was
    /// compactable (ADR-0063 D5 — the operator alarm: no tier file holds a
    /// dead byte that is worth its copy, and the mutable region none that a cut of
    /// it would give back).
    #[must_use]
    pub fn compact_idle_pressure(&self) -> u64 {
        self.compact_idle_pressure
    }

    /// Admission check for `bytes` of new tier-byte placement (M4-S21):
    /// refusal is typed and mutates nothing. Split from
    /// [`disk_admit_debit`](Self::disk_admit_debit) so the debit can sit
    /// *after* the fallible alloc — a debit on a path that then refuses
    /// for memory would leak headroom until the next refresh.
    fn disk_admit_check(&mut self, bytes: u64, line: DiskLine) -> Result<(), OpError> {
        let Some(cause) = self.disk_admit.short_of(bytes, line, self.disk_budget_bytes) else {
            return Ok(());
        };
        if let (DiskFullCause::Budget { .. }, Some(left @ 1..), false) =
            (cause, self.disk_admit.headroom, line.rewrites())
        {
            // The first refusal closes the adds' line for the round: a residual
            // sub-record headroom must not read as "open" in `INFO` while every
            // real write refuses. The rewrites keep theirs, and a count below 0
            // is never raised.
            self.disk_admit.headroom = Some(0);
            self.disk_admit.rewrites_further =
                self.disk_admit.rewrites_further.saturating_add(left);
        }
        self.disk_admit.refusals += 1;
        Err(OpError::DiskFull(cause))
    }

    /// [`disk_admit_check`](Self::disk_admit_check) for a write, whose refusal
    /// asks compaction for its bytes past the round. A promotion, which is
    /// skipped and answers nobody, asks for none, nor does a write that all the
    /// dead bytes, given back, would not let in (ADR-0266 D6).
    fn disk_admit_write(&mut self, bytes: u64, line: DiskLine) -> Result<(), OpError> {
        let admitted = self.disk_admit_check(bytes, line);
        if matches!(admitted, Err(OpError::DiskFull(_))) && self.dead_bytes_would_do(bytes, line) {
            // The planted canary has one memory for both lines.
            let apart = line.rewrites() && !cfg!(inf_canary_one_refusal_memory);
            let admit = &mut self.disk_admit;
            let longest = if apart { &mut admit.refused_rewrite } else { &mut admit.refused_add };
            *longest = bytes.max(*longest);
        }
        admitted
    }

    /// Debits an admitted placement from the budget countdown, both lines' by one
    /// count. Approximation (frame/header overhead is not debited) cannot
    /// accumulate: the countdown is re-derived every refresh, and the hundredth
    /// above the rewrites' line absorbs one round's worth.
    fn disk_admit_debit(&mut self, bytes: u64) {
        if let Some(headroom) = self.disk_admit.headroom {
            let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
            self.disk_admit.headroom = Some(headroom.saturating_sub(bytes));
        }
    }

    /// This namespace's disk usage (ADR-0062 D5): the plane supplies the
    /// tier-file half (`inf-log` owns files — §3.3) and the store adds
    /// its extent device bytes, live and awaiting reclaim alike.
    #[must_use]
    pub fn disk_used(&self, tier_file_bytes: u64) -> u64 {
        tier_file_bytes.saturating_add(self.extents.stats().disk_bytes)
    }

    /// The compaction pressure signal S19's budget produces and S15's
    /// trigger arm consumes (ADR-0059 D1): engages at 7/8 of the budget
    /// — *before* the cap, so copy-forward frees space while admission
    /// still succeeds. Integer arithmetic; `0` budget never pressures.
    #[must_use]
    pub fn disk_pressure(&self, tier_file_bytes: u64) -> bool {
        self.pressed_at(self.disk_used(tier_file_bytes))
    }

    /// Whether `used` bytes are 7/8 of the budget or more.
    fn pressed_at(&self, used: u64) -> bool {
        let threshold = self.disk_budget_bytes - self.disk_budget_bytes / 8;
        self.disk_budget_bytes > 0 && used >= threshold
    }

    /// The composed pressure input for `compaction_work` (M4-S21,
    /// ADR-0063 D3): the ADR-0062 D5 materialized arm (`disk_used ≥
    /// 7/8 · budget`) **or** admission closed. The admission projection
    /// counts unflushed RAM bytes the 7/8 arm cannot see, so with a
    /// sizable window it closes first — without this composition,
    /// refusals could begin before compaction was ever pressured. A write
    /// that was refused counts until its bytes fit, so by construction
    /// compaction is reclaiming no later than the first refusal and for as
    /// long as one stands and a file pays for its copy.
    #[must_use]
    pub fn compaction_pressure(&self, tier_file_bytes: u64) -> bool {
        self.pressure_at(self.disk_used(tier_file_bytes))
    }

    /// [`compaction_pressure`](Self::compaction_pressure) at `used` bytes.
    fn pressure_at(&self, used: u64) -> bool {
        self.pressed_at(used) || self.disk_admit.asked(self.disk_budget_bytes)
    }

    /// Mutable-region bytes (`tail − ro_boundary`; includes counted-dead
    /// ring-top holes — documented overcount, ADR-0053 D2).
    #[inline]
    pub fn mutable_bytes(&self) -> u64 {
        self.space.tail().to_raw() - self.space.ro_boundary().to_raw()
    }

    /// Whether a demotion round has work: the mutable region exceeds its
    /// fraction target or holds a need (ADR-0257 D4), or flushed-confirmed
    /// bytes await release. A skip
    /// hint, not a progress guarantee — seal marks are stride-granular, so
    /// a due table's seal step may legally advance nothing (drivers loop
    /// on [`seal_slice`](Self::seal_slice)/[`release_slice`](Self::release_slice)
    /// returns, never on this).
    pub fn demote_due(&self) -> bool {
        self.mutable_bytes() > self.demote.mutable_target_bytes()
            || self.need_above(self.space.ro_boundary().to_raw())
            || self.space.flushed().to_raw() > self.space.head().to_raw()
    }

    // ---- recovery replay arms (ADR-0057 D4 as ADR-0174 D3 states them) ----
    //
    // The entries are `replay::TieredTable::replay_*`, which hold the
    // demote seam (ADR-0174 D1); these are their arms.

    /// Blind key-verified RAM upsert (R5) — checkpoint image and tail-SET
    /// replay, after the entry made room: a RAM record of the key is
    /// overwritten (copy to tail, slot repointed, the old record dead)
    /// and its relocation origins move to the new record; none inserts at
    /// the tail. A cold candidate is neither read nor
    /// touched: a same-key cold slot settles at the record's seal or at
    /// the end of replay (R7).
    ///
    /// # Errors
    /// Space refusals from the store (the entry answered `Fits`, so a
    /// window refusal here names a defect).
    fn apply_image(&mut self, stored: StoredInline<'_>, hash: u64) -> Result<LogicalAddr, OpError> {
        let admitted = stored.image();
        if let TieredLookup::Ram(addr) = self.lookup(admitted.key, hash, &[]) {
            let parts = self.record(addr);
            let (len, version) = (parts.encoded_len, parts.version);
            let new_addr = self.overwrite_admitted(admitted, hash, addr, len, version)?;
            self.move_origins(hash, addr, new_addr);
            return Ok(new_addr);
        }
        self.insert_admitted(admitted, hash)
    }

    /// Tail-`DEL` replay's RAM half (R6): the RAM record of the key is
    /// removed with its relocation origins. Returns whether one was.
    pub(super) fn apply_delete(&mut self, key: &[u8], hash: u64) -> bool {
        if let TieredLookup::Ram(addr) = self.lookup(key, hash, &[]) {
            let len = self.record(addr).encoded_len;
            // ADR-0093 D5: a replayed `Delete` may find a re-formed pair
            // whose twin the crashed life told apart as a *collision*
            // (its `DEL` staged no marker for it — the twin is another
            // key). The ticket ends and the twin stays slotted, which is
            // exactly the crashed life's verdict; a same-key twin was
            // killed by the `ColdDisplace(A)` the forced resolution's
            // markers carried, before this record. Never the foreground
            // `delete`'s assertion: replay cannot read.
            self.shadow_drop_winner_tickets(addr);
            self.delete(hash, addr, len);
            if !self.reloc_origins.is_empty() {
                self.reloc_origins.remove(&(hash, addr.to_raw()));
            }
            return true;
        }
        false
    }

    /// R5's origin move: the slot `(hash, old)` was repointed to `new`
    /// by a replayed overwrite, and the addresses un-superseded
    /// checkpoints may still name it by stay attached to the live record
    /// (ADR-0059 D9; ADR-0174 R5).
    pub(super) fn move_origins(&mut self, hash: u64, old: LogicalAddr, new: LogicalAddr) {
        if self.reloc_origins.is_empty() {
            return;
        }
        if let Some(origins) = self.reloc_origins.remove(&(hash, old.to_raw())) {
            let prev = self.reloc_origins.insert((hash, new.to_raw()), origins);
            debug_assert!(prev.is_none(), "a fresh address carries no origins");
        }
    }

    /// This namespace's MANIFEST v2 tier section (ADR-0247 D3): each
    /// sealed file that holds an address below the commit's watermark,
    /// named whole. No unsealed file is named: the commit asked for the
    /// seal of every file below its watermark
    /// ([`request_commit_seal`](Self::request_commit_seal)) and waited for
    /// it. A file whose base is at or above the watermark is left for the
    /// next commit: no ref of this one's image resolves into it, and an
    /// open removes it and replays its records. Files retiring under the
    /// publication this section feeds are excluded (ADR-0059 D3/D5: the
    /// walk that fed it emitted no reference into them, and the resulting
    /// range gap is legal). `flushed` is the pipeline's watermark, which
    /// no open reads: an open's origin is the named ends' greatest.
    ///
    /// # Panics
    /// Panics while a seal the commit asked for is owed: the swap's gate
    /// waits for it.
    pub fn tier_manifest<F: SegmentFs>(
        &self,
        ns: u32,
        flush: &TierFlush<F>,
    ) -> inf_log::manifest::TierNsManifest {
        use inf_log::manifest::{TierFileRange, TierNsManifest};
        assert_eq!(flush.commit_seals_owed(), 0, "a unit named ahead of its commit's seals");
        let watermark = flush.commit_watermark();
        let flushed = self.space.flushed().to_raw();
        let files = flush
            .sealed()
            .iter()
            .filter(|meta| meta.base.to_raw() < watermark && meta.data_len > 0)
            .filter(|meta| !self.live.is_retiring(meta.id))
            .map(|meta| TierFileRange {
                id: meta.id,
                base: meta.base.to_raw(),
                durable_len: meta.data_len,
            })
            .collect();
        TierNsManifest { ns, flushed, files }
    }

    /// The flushed-watermark value a refused write of `key`/`value` must
    /// wait for (M4-S07 backpressure, ADR-0053 D4), counting the stall.
    /// `None` after a refused write means no watermark progress can help
    /// — a genuine out-of-space verdict, surfaced typed by the caller.
    pub fn write_stall_target(&mut self, key: &[u8], value: &[u8]) -> Option<LogicalAddr> {
        self.stall_target_for(Self::inline_len(key, value))
    }

    /// The encoded length of an inline record of `key` and `value`.
    fn inline_len(key: &[u8], value: &[u8]) -> usize {
        // Length-only: the version never changes the encoded length.
        let kind = RecordKind::String { raw: false };
        RecordSpec { key, value, version: 0, expire_at_ms: None, kind }.encoded_len()
    }

    /// Whether the settings in force made long (ADR-0257 D1) a record that a
    /// command under `kept` writes inline: the tail takes it no more, and a
    /// command that began now would give its value an extent. So one that reads
    /// its terms again never finds the same record long under the same
    /// settings (ADR-0255 A2).
    #[must_use]
    pub fn made_long(&self, kept: BlobThreshold, key: &[u8], value: &[u8]) -> bool {
        !kept.takes_extent(value.len())
            && self.blob.threshold().takes_extent(value.len())
            && self.record_len_max.placeable(Self::inline_len(key, value)).is_none()
    }

    /// [`write_stall_target`](Self::write_stall_target) for a refused
    /// **blob** write (ADR-0102 D3, review of 2026-08-30 F-L06-05): the
    /// record that was refused is the 24-byte extent reference, never
    /// the value — sizing the probe from a 1 GiB value asserted above
    /// `ring / 2` and parked on the wrong watermark below it.
    pub fn extent_stall_target(&mut self, key: &[u8]) -> Option<LogicalAddr> {
        let reference = [0u8; crate::record::EXTENT_REF_LEN];
        let spec = RecordSpec {
            key,
            value: &reference,
            version: 0,
            expire_at_ms: None,
            kind: RecordKind::StringExtent,
        };
        self.stall_target_for(spec.encoded_len())
    }

    /// A total stall probe: a record the tail does not take answers `None`
    /// ("no watermark progress can help"); a fitting one counts the stall.
    fn stall_target_for(&mut self, len: usize) -> Option<LogicalAddr> {
        let len = self.record_len_max.placeable(len)?;
        let target = self.wait_for_room(&len)?;
        self.space.note_tail_alloc_stall();
        Some(target)
    }

    /// What must happen before a record of `len` bytes is placed, for a
    /// driver that asks ahead of its write; `None` where the tail does not
    /// take the length under the settings in force.
    pub fn room_for(&mut self, len: usize) -> Option<Room> {
        let len = self.record_len_max.placeable(len)?;
        Some(self.space.room(&len))
    }

    /// Counts one replan: the plane resolved a key for a write or a delete,
    /// suspended, and found the record moved or dead by the time it was
    /// ready — it re-resolves instead of mutating through a stale address.
    /// Always on; rendered in `INFO tiering`.
    pub fn note_write_replan(&mut self) {
        self.space.note_write_replan();
    }

    /// The underlying address space (watermark advancement, counters,
    /// attribution). Flush/demotion slices (S07/S11) drive it through
    /// here; tests observe it.
    #[inline]
    pub fn space(&self) -> &AddressSpace {
        &self.space
    }

    /// Mutable space access for the lifecycle drivers (seal, flush
    /// confirmation, release — the §3.1 order is enforced inside).
    #[inline]
    pub fn space_mut(&mut self) -> &mut AddressSpace {
        &mut self.space
    }

    /// Raw RAM bytes of an address range — the flush pipeline's page
    /// source (S04/S11) and the test oracle's capture hook.
    #[inline]
    pub fn record_bytes(&self, addr: LogicalAddr, len: usize) -> &[u8] {
        self.space.bytes(addr, len)
    }

    /// Exact index + live-record accounting (L5): index bytes include the
    /// tiered hash sidecar; `live_bytes + space dead = space allocated`.
    pub fn index_bytes(&self) -> u64 {
        self.index.memory_bytes() as u64
    }

    /// Live record bytes (the accounting identity's left half).
    #[inline]
    pub fn live_bytes(&self) -> u64 {
        self.live_bytes
    }

    // ---- per-file live-set counters (M4-S14, ADR-0058) ----

    /// This namespace's per-tier-file live-set counters — S15's trigger
    /// and deletion-precondition input; the checkpoint walk driver
    /// serializes [`LiveSet::files`] into the `.ick` 0x04 section after
    /// this namespace's record/ref emission completes.
    #[inline]
    #[must_use]
    pub fn live_set(&self) -> &LiveSet {
        &self.live
    }

    /// Seeds the recovered files from the manifested catalog (recovery
    /// composition — `recover_tiered_ns` calls this before any replay;
    /// ADR-0058 D4). `boot_ckpt_id` is the manifested checkpoint's id —
    /// the recovered files' initial unref stamp (ADR-0059 D3).
    ///
    /// # Panics
    /// As [`LiveSet::seed_recovered`] — manifest-decode invariants fed
    /// back.
    pub fn seed_recovered_files(&mut self, catalog: &[TierFileMeta], boot_ckpt_id: u64) {
        self.live.seed_recovered(catalog, self.space.life_origin().to_raw(), boot_ckpt_id);
    }

    /// Restores one serialized live-set entry under the ADR-0058 D5
    /// clamp rules (the `.ick` 0x04 applier's per-entry step).
    pub fn restore_live_entry(&mut self, entry: &LiveSetFileEntry) {
        self.live.restore_entry(entry);
    }

    // ---- write-path accounting (M4-S13) ----

    /// This namespace's write-path byte counters for the current boot
    /// life (`INFO tiering`'s per-namespace line; M4-S16's write-amp
    /// input).
    #[inline]
    #[must_use]
    pub fn write_accounting(&self) -> WriteAccounting {
        self.write
    }

    /// Stages one mutation effect for this namespace into the cell's WAL
    /// ring and charges its encoded bytes — **the** WAL-append site for a
    /// tiered namespace, so `wal_bytes` cannot drift from what was
    /// actually staged (a bare `ring.stage()` on a tiered namespace's
    /// effect is the accounting bug this method exists to make
    /// unwritable). A refused staging wrote nothing and charges nothing.
    ///
    /// The caller routed to this table by namespace and owns the
    /// backpressure response to the refusal (M2-S08 admission).
    ///
    /// # Errors
    /// [`StagingFull`] — typed backpressure; the effect is not partially
    /// staged.
    pub fn stage_wal(
        &mut self,
        ring: &mut StagingRing,
        effect: &MutationEffect<'_>,
    ) -> Result<StagedAt, StagingFull> {
        let at = ring.stage(effect)?;
        self.write.wal_bytes += effect.encoded_len() as u64;
        // The staging epoch (M4-S17, ADR-0061 D5): parked extent deaths
        // stamp with the epoch of the next successful staging — exact
        // when the death's own effect stages next; conservative
        // (deferral, never early release) under any other order.
        self.wal_epoch += 1;
        self.extents.stamp(self.wal_epoch);
        Ok(at)
    }

    /// Charges device bytes written by a copy-forward compaction slice.
    /// Called by the compaction slice (`tiered/compact.rs`) for each record it
    /// copies forward.
    ///
    /// Compaction's re-append does not charge `user_bytes`. Relocating a live
    /// record is not new user traffic, and charging it would inflate the
    /// denominator by exactly the amount compaction inflates the numerator —
    /// hiding compaction's cost inside the ratio meant to expose it.
    /// [`append`](Self::append) charges, so copy-forward places through a path
    /// that does not.
    #[inline]
    pub fn note_compaction_bytes(&mut self, bytes: u64) {
        self.write.compaction_bytes += bytes;
    }

    /// The typed length refusals of a new inline write: a value at or
    /// above the caller's blob `threshold` must take the extent path
    /// (M4-S17, ADR-0061 D1 — the inline refusal is what makes the plane's
    /// routing a checked contract), then all a stored record is asked
    /// ([`StoredBounds::inline`]). A record longer than the tail takes is
    /// refused typed there. The clamp keeps the threshold in force clear of
    /// that; one a command kept may meet it ([`made_long`](Self::made_long)).
    pub(super) fn admit_inline<'a>(
        &self,
        key: &'a [u8],
        value: &'a [u8],
        threshold: BlobThreshold,
    ) -> Result<AdmittedInline<'a>, LengthRefusal> {
        if threshold.takes_extent(value.len()) {
            let bound = threshold.bytes();
            return Err(LengthRefusal::new(LengthBound::BlobThreshold, value.len(), bound));
        }
        StoredBounds::of(self.record_len_max).inline(key, value).map(StoredInline::image)
    }

    fn append(
        &mut self,
        admitted: AdmittedInline<'_>,
        version: u32,
        line: DiskLine,
        covered: Covered,
    ) -> Result<LogicalAddr, OpError> {
        let AdmittedInline { key, value, len } = admitted;
        let spec = RecordSpec {
            key,
            value,
            version,
            expire_at_ms: None,
            kind: RecordKind::String { raw: false },
        };
        let len_bytes = len.bytes();
        debug_assert_eq!(spec.encoded_len(), len_bytes, "the admitted length is the record's");
        // M4-S21 disk admission (ADR-0063 D1/D2): before the alloc, so
        // refusal mutates nothing; the debit follows the alloc, so a
        // memory refusal never leaks headroom. Recovery re-appends pass
        // unrefused by construction (admission is open until the
        // plane's first post-recovery refresh).
        self.disk_admit_write(len_bytes as u64, line)?;
        let addr = self.space.alloc(len).ok_or(OpError::OutOfMemory)?;
        self.disk_admit_debit(len_bytes as u64);
        self.shadow_note_alloc();
        self.note_seal_mark(addr, covered);
        spec.write(self.space.bytes_mut(addr, len_bytes));
        self.live_bytes += len_bytes as u64;
        // M4-S13 user bytes at the record boundary: what the client asked
        // to store, not what the wire carried and not what the encoding
        // costs. Every record image the namespace admits passes here —
        // client writes, copy-to-tail relocations, and recovery's
        // re-appends alike — which is what makes write amplification a
        // well-defined ratio for the whole boot life. Compaction's
        // copy-forward is the one placement that must NOT charge here
        // (see `note_compaction_bytes`) — it moves bytes the user already
        // paid for.
        self.write.user_bytes += (key.len() + value.len()) as u64;
        Ok(addr)
    }

    /// Test support: one tiered placement as `append`, `append_extent`
    /// and `relocate` make it — the tail allocation through the room
    /// question's one classification, then the placement's seal-mark step
    /// — with no record written: the placement A/B's judged shape, which
    /// asks no bound, as its lengths are the space's and no table's.
    #[cfg(feature = "test-support")]
    pub fn place_for_bench(&mut self, len: usize) -> Option<LogicalAddr> {
        let addr = self.space.alloc(PlaceableLen::unbounded_for_bench(len))?;
        self.note_seal_mark(addr, Covered::logged());
        Some(addr)
    }

    /// The seal marks' stride in bytes, fixed at the table's build: one
    /// commit page, or a power-of-two multiple of it on a ring that holds
    /// more than half the marks' cap of pages, so that a ring holds at most
    /// half the cap's buckets. A seal step lands on a mark, so it may overrun
    /// its slice by at most this much.
    #[must_use]
    pub fn seal_mark_stride_bytes(&self) -> u64 {
        self.seal_marks.stride_bytes()
    }

    /// Seal-mark bookkeeping (ADR-0053 D2): the first record starting
    /// in each stride bucket of commit pages is a legal ro-boundary
    /// landing point. One
    /// compare per allocation; stale marks (behind the boundary) trim
    /// here so the deque stays bounded even when tests drive the
    /// watermarks directly. Every tail placement — user append and
    /// compaction relocation alike — must pass here, or `seal_slice`
    /// starves of landing points (M4-S15's relocation shares the site
    /// for exactly that reason), so it is here that each hands over what
    /// covers its record (ADR-0260 D8).
    fn note_seal_mark(&mut self, addr: LogicalAddr, _covered: Covered) {
        let offset = addr.offset_from(self.space.life_origin());
        let space = &self.space;
        self.seal_marks.note(addr, offset, || space.ro_boundary());
    }

    /// Places a verbatim record image at the tail (M4-S15, ADR-0059 D2)
    /// — copy-forward's placement primitive. Deliberately **not**
    /// [`append`](Self::append): the image copies bit-for-bit (kind,
    /// TTL, version — a re-encode would silently re-type any record
    /// shape `RecordSpec` does not round-trip), no WAL is staged
    /// (relocations are unlogged — §3.1 "replay rebuilds placement"),
    /// and no `user_bytes` are charged (moving bytes the user already
    /// paid for is compaction cost, `note_compaction_bytes`'s domain).
    /// A refusal places nothing: [`Relocated`] tells the window's, the
    /// bound foreground obeys too, from the length's. Unlogged, it spends
    /// the right to move one record (ADR-0260 D8), placed or refused.
    fn relocate(&mut self, image: &[u8], right: MoveRight) -> Relocated {
        let len_bytes = image.len();
        debug_assert_eq!(
            crate::record::encoded_len_from_header(image),
            len_bytes,
            "relocation image is not exactly one record"
        );
        // The planted canary asks this life's ring, as if no setting moved.
        let bound = if cfg!(inf_canary_move_asks_the_ring) {
            RecordLenMax::in_ring(self.space.ring_bytes())
        } else {
            self.record_len_max
        };
        let Some(len) = bound.placeable(len_bytes) else {
            return Relocated::Long;
        };
        // Asked before the placement, which takes the length.
        if let Some(need) = self.space.stall_target(&len) {
            return Relocated::Wait(Some(need));
        }
        let Some(addr) = self.space.alloc(len) else {
            return Relocated::Wait(None);
        };
        self.shadow_note_alloc();
        self.note_seal_mark(addr, Covered::moved(right));
        self.space.bytes_mut(addr, len_bytes).copy_from_slice(image);
        self.live_bytes += len_bytes as u64;
        Relocated::Placed(addr)
    }

    /// Folds the paired pipeline's monotone device-byte total into
    /// `flush_bytes` (M4-S13). Called at the end of every flush leg;
    /// charging the delta (rather than a per-write callback) keeps the
    /// flush hot path untouched and makes the fold idempotent.
    fn charge_flush_device<P: inf_log::flush::SeamFlush>(&mut self, flush: &P) {
        let total = flush.device_bytes();
        debug_assert!(total >= self.flush_device_seen, "pipeline device bytes are monotone");
        self.write.flush_bytes += total.saturating_sub(self.flush_device_seen);
        self.flush_device_seen = total;
    }
}

impl core::fmt::Debug for TieredTable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TieredTable")
            .field("live", &self.index.len())
            .field("live_bytes", &self.live_bytes)
            .field("space", &self.space)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::{SEAL_MARKS, SEAL_MARKS_MAX};
    use seal_marks::SealMark;

    #[cfg(feature = "doc")]
    impl TieredTable {
        pub(crate) fn instance(&self) -> crate::instance::InstanceId {
            self.index.instance()
        }
    }

    /// The tail's bound is the smaller of the settings' and the ring's: a
    /// table over a ring smaller than its settings derive, which no boot
    /// makes, refuses a record that the settings would take (ADR-0257 D1).
    #[test]
    fn the_tails_bound_is_the_smaller_of_the_settings_and_the_ring() {
        let page = 4_096;
        let of_ring = |ring: usize| {
            let demote = DemotionConfig::for_budget(63 * page, page);
            assert_eq!(demote.ring_reserve_bytes(), Some(64 << 12));
            let config = AddressSpaceConfig {
                reserve_bytes: ring,
                page_bytes: page as usize,
                life_origin: LogicalAddr::ZERO,
            };
            let census = CapCensus::new(inf_foundation::CellId(0)).0;
            let ids = &mut InstanceIssuer::new();
            TieredTable::new(config, demote, 16, KeyHasher::default(), &census, ids)
                .expect("the ring reserves")
                .record_len_max()
                .bytes()
        };
        assert_eq!([of_ring(16 << 12), of_ring(128 << 12)], [8 * page, 32 * page]);
    }

    /// Each admitted write takes its bytes from the headroom that the last
    /// refresh left (ADR-0063 D2): the second of two is refused where one
    /// and a half fit.
    #[test]
    fn an_admitted_write_debits_the_disk_headroom() {
        let mut t = table();
        let hasher = KeyHasher::default();
        let value = [7u8; 1_000];
        let len = (TieredTable::RECORD_HEADER_LEN + 1 + value.len()) as u64;
        t.set_disk_budget(len * 3 / 2 * 20 / 19);
        t.refresh_disk_admission(TierFileBytes::standing(0));
        assert!(t.insert(b"a", &value, hasher.hash(b"a")).is_ok());
        let second = t.insert(b"b", &value, hasher.hash(b"b"));
        assert!(matches!(second, Err(OpError::DiskFull(_))), "{second:?}");
    }

    /// A write refused before its placement, since no byte at all fits, stands
    /// refused as any other: counted, and asking compaction for its bytes until
    /// they fit (ADR-0063 D2). One that nothing refuses is not counted.
    #[test]
    fn a_write_refused_where_nothing_fits_is_remembered() {
        let mut t = table();
        t.set_disk_budget(1 << 20);
        let limit = t.disk_adds_limit();
        let len =
            (TieredTable::RECORD_HEADER_LEN + 3) as u64 + inf_log::blob::extent_device_bytes(1_000);
        t.refresh_disk_admission(TierFileBytes::standing(limit - 1));
        assert_eq!((t.full_for(b"key", 1_000, true, None), t.diskfull_refusals()), (None, 0));
        t.refresh_disk_admission(TierFileBytes::standing(limit));
        assert!(matches!(
            t.full_for(b"key", 1_000, true, None),
            Some(DiskFullCause::Budget { .. })
        ));
        assert_eq!(t.diskfull_refusals(), 1);
        for (free, stands) in [(len - 1, true), (len, false)] {
            t.refresh_disk_admission(TierFileBytes::standing(limit - free));
            assert_eq!(t.compaction_pressure(0), stands, "{free} bytes free of {len}");
        }
    }

    /// A refused add closes the adds' line for the turn and no more: the rewrites
    /// keep every byte of theirs, and a count that stands below 0 is not raised to
    /// it (ADR-0266 D2).
    #[test]
    fn a_refused_add_takes_nothing_from_the_rewrites_and_gives_them_nothing() {
        const BUDGET: u64 = 1 << 20;
        for (headroom, further, left) in [(10, 30, 0), (0, 30, 0), (-10, 30, -10), (-10, 5, -10)] {
            let mut t = table();
            t.set_disk_budget(BUDGET);
            t.disk_admit.headroom = Some(headroom);
            t.disk_admit.rewrites_further = further;
            for _ in 0..2 {
                assert!(t.disk_admit_check(11, DiskLine::ADDS).is_err());
            }
            assert_eq!(t.disk_admit.headroom, Some(left), "{headroom}, {further}");
            let room = headroom + further;
            let short = |bytes| t.disk_admit.short_of(bytes, DiskLine::REWRITES, BUDGET);
            let one_more = short(room.max(0) as u64 + 1).is_some();
            let all = room <= 0 || short(room as u64).is_none();
            assert!(all && one_more, "RAISED or LOWERED: {headroom}, {further}");
        }
    }

    /// A write that the live bytes alone leave no room is refused and not
    /// remembered: compaction would copy file after file for one that no byte given
    /// back lets in (ADR-0266 D6). Of the same length it is, once the live bytes
    /// leave it room.
    #[test]
    fn a_write_that_no_dead_byte_would_let_in_is_not_remembered() {
        let hasher = KeyHasher::default();
        for deleted in [false, true] {
            let mut t = table();
            let value = [7u8; 1_000];
            let len = TieredTable::RECORD_HEADER_LEN + 1 + value.len();
            let at = t.insert(b"a", &value, hasher.hash(b"a")).expect("an empty table");
            t.insert(b"b", &value, hasher.hash(b"b")).expect("room");
            if deleted {
                t.delete(hasher.hash(b"a"), at, len);
            }
            t.set_disk_budget(2 * len as u64);
            // A file's worth beside it, so that both are refused.
            t.refresh_disk_admission(TierFileBytes::standing(4 * len as u64));
            for line in [DiskLine::ADDS, DiskLine::REWRITES] {
                assert!(t.disk_admit_write(500, line).is_err());
            }
            let remembered = (t.disk_admit.refused_add, t.disk_admit.refused_rewrite);
            let bytes = if deleted { 500 } else { 0 };
            assert_eq!(remembered, (bytes, bytes), "REMEMBERED beside {deleted}");
            // Nor for longer than that holds: the budget falls below what lives.
            t.set_disk_budget(len as u64);
            let remembered = (t.disk_admit.refused_add, t.disk_admit.refused_rewrite);
            assert_eq!(remembered, (0, 0), "REMEMBERED under a lower budget");
            (t.disk_admit.refused_add, t.disk_admit.refused_rewrite) = (500, 500);
            t.set_disk_budget(0);
            let remembered = (t.disk_admit.refused_add, t.disk_admit.refused_rewrite);
            assert_eq!(remembered, (0, 0), "REMEMBERED with no budget");
        }
    }

    /// Sealed bytes that no file holds yet may be dead, and are then a file's to give
    /// back: the region and the hot keys in it are cut for a refused write once they
    /// are filed, and not ahead of it (ADR-0266 D6).
    #[test]
    fn the_region_is_not_cut_while_sealed_bytes_wait_for_their_file() {
        for sealed in [false, true] {
            let census = CapCensus::new(inf_foundation::CellId(0)).0;
            let mut t = paged_table(16, &census);
            let starts = place_one_record_a_page(&mut t, 12);
            if sealed {
                assert!(t.seal_slice() > 0, "VACUOUS: nothing is sealed");
            }
            let last = starts[11];
            let len = t.record(last).encoded_len;
            let hash = t.hash_key(b"k00011");
            t.delete(hash, last, len);
            t.set_disk_budget(12 * 4_096 * 100 / 95 - 4_096);
            t.refresh_disk_admission(TierFileBytes::standing(0));
            t.disk_admit.refused_add = 1;
            assert_eq!(t.region_dead, len as u64);
            assert_eq!(t.the_regions_dead_would_do(), !sealed, "CUT AHEAD of the flush");
            // A rewrite asks as an add does, up to the last byte that fits its line
            // once the dead ones are gone; and where nothing is refused nothing asks.
            let without = t.disk_admit.used + 11 * 4_096;
            let fits = crate::limits::disk_rewrites_line_bytes(t.disk_budget_bytes) - without;
            for (rewrite, asks) in [(0, false), (1, true), (fits, true), (fits + 1, false)] {
                (t.disk_admit.refused_add, t.disk_admit.refused_rewrite) = (0, rewrite);
                assert_eq!(
                    t.the_regions_dead_would_do(),
                    asks && !sealed,
                    "a rewrite of {rewrite}"
                );
            }
        }
    }

    /// Each line remembers its own refused write: a rewrite's is not forgotten late
    /// for a longer add, nor asked of the adds' line (ADR-0266 D2).
    #[test]
    fn each_line_remembers_its_own_refused_write() {
        let mut t = table();
        t.set_disk_budget(1 << 20);
        t.refresh_disk_admission(TierFileBytes::standing(2 << 20));
        assert!(t.disk_admit_write(700, DiskLine::ADDS).is_err());
        assert!(t.disk_admit_write(300, DiskLine::REWRITES).is_err());
        assert!(t.disk_admit_write(200, DiskLine::REWRITES).is_err());
        let refused = (t.disk_admit.refused_add, t.disk_admit.refused_rewrite);
        assert_eq!(refused, (700, 300), "ONE MEMORY for two lines");
        // Between the two lines the rewrite is let in, and the add is not.
        let between = t.disk_adds_limit() + 1;
        t.refresh_disk_admission(TierFileBytes::standing(between));
        assert_eq!((t.disk_admit.refused_add, t.disk_admit.refused_rewrite), (700, 0));
        // The region's dead bytes may leave the adds room where rewrites have none:
        // a refused rewrite asks for itself.
        (t.disk_admit.refused_add, t.disk_admit.refused_rewrite) = (0, 300);
        (t.disk_admit.headroom, t.disk_admit.rewrites_further) = (Some(400), -200);
        assert!(t.disk_admit.asked(1 << 20), "FORGOTTEN: a rewrite alone");
        (t.disk_admit.headroom, t.disk_admit.rewrites_further) = (Some(400), -100);
        assert!(!t.disk_admit.asked(1 << 20), "it fits");
        (t.disk_admit.refused_rewrite, t.disk_admit.rewrites_further) = (0, -900);
        assert!(!t.disk_admit.asked(1 << 20), "nobody was refused");
    }

    /// The live bytes may stand between the two lines, as behind a lowered budget: a
    /// refused rewrite is remembered there by its own line, and a new key is not. An
    /// extent that a record names is alive with it (ADR-0266 D6).
    #[test]
    fn a_refused_rewrite_is_remembered_by_its_own_line() {
        const BYTES: u64 = 100;
        for extent in [false, true] {
            let mut t = table();
            let hash = t.hash_key(b"a");
            let at = t.insert(b"a", &[7; 1_000], hash).expect("an empty table");
            let fits = t.record(at).encoded_len as u64 + BYTES;
            if extent {
                t.extents.register(at.to_raw(), 7, 5_000);
            }
            t.set_disk_budget(fits * 100 / 98);
            assert!(t.disk_adds_limit() < fits, "VACUOUS: one line would do");
            t.refresh_disk_admission(TierFileBytes::standing(fits));
            for line in [DiskLine::ADDS, DiskLine::REWRITES] {
                assert!(t.disk_admit_write(BYTES, line).is_err());
            }
            let remembered = (t.disk_admit.refused_add, t.disk_admit.refused_rewrite);
            let bytes = if extent { 0 } else { BYTES };
            assert_eq!(remembered, (0, bytes), "beside an extent: {extent}");
        }
    }

    /// Between two turns a rewrite that is let in takes its bytes off the one count:
    /// the next finds that much less, and a new key too (ADR-0266 D2).
    #[test]
    fn a_rewrite_is_debited_within_its_turn() {
        let mut t = table();
        let hash = t.hash_key(b"a");
        let at = t.insert(b"a", &[7; 1_000], hash).expect("an empty table");
        let len = t.record(at).encoded_len as u64;
        t.set_disk_budget(1 << 20);
        let line = crate::limits::disk_rewrites_line_bytes(1 << 20);
        t.refresh_disk_admission(TierFileBytes::standing(line - len - len * 3 / 2));
        let shorter = |t: &mut TieredTable, len: usize| {
            let (at, old, version) = find(t, b"a");
            t.update(b"a", &vec![8; len], hash, at, old, version)
        };
        assert!(shorter(&mut t, 999).is_ok(), "VACUOUS: no rewrite is let in");
        assert!(matches!(shorter(&mut t, 998), Err(OpError::DiskFull(_))), "NOT DEBITED");
        let held = find(&t, b"a").0;
        assert_eq!(t.record(held).value, [8; 999], "the refused one changes nothing");
    }

    /// Rewrites stop the rewrite room above the adds' line while a refused add waits,
    /// go on to their own without one, and the region is cut for one by the same rule.
    #[test]
    fn a_waiting_add_alone_holds_the_rewrites_short_of_their_line() {
        const BUDGET: u64 = 16 << 20;
        let census = CapCensus::new(inf_foundation::CellId(0)).0;
        let mut t = paged_table(16, &census);
        let hash = t.hash_key(b"dead");
        let at = t.insert(b"dead", &[7; 1_000], hash).expect("an empty table");
        t.delete(hash, at, t.record(at).encoded_len);
        t.set_disk_budget(BUDGET);
        // A little above the rewrite room, which ends far below the rewrites' line.
        let short = t.disk_adds_limit() + t.disk_rewrite_room() + 100;
        assert!(short + 4_096 < crate::limits::disk_rewrites_line_bytes(BUDGET), "VACUOUS");
        t.refresh_disk_admission(TierFileBytes::standing(short - t.disk_used(0)));
        assert!(t.disk_admit_check(1, DiskLine::REWRITES).is_ok(), "nobody waits");
        assert!(t.disk_admit_write(1, DiskLine::ADDS).is_err());
        t.refresh_disk_admission(TierFileBytes::standing(short - t.disk_used(0)));
        assert!(t.disk_admit_check(1, DiskLine::REWRITES).is_err(), "an add does");
        // The dead record gone, a short rewrite fits beside an add, and one of the
        // rewrites' own line fits without.
        let further = short + 2_000;
        t.refresh_disk_admission(TierFileBytes::standing(further - t.disk_used(0)));
        for (add, cut) in [(0, true), (1, false)] {
            (t.disk_admit.refused_add, t.disk_admit.refused_rewrite) = (add, 500);
            assert_eq!(t.the_regions_dead_would_do(), cut, "beside an add of {add}");
        }
    }

    /// A write that stays inline is its placement's to refuse at a closed
    /// budget, and is refused ahead of it on a full device, whatever the budget
    /// says beside it (ADR-0063 D1).
    #[test]
    fn a_full_device_alone_refuses_an_inline_write_ahead_of_its_placement() {
        let mut t = table();
        let hash = t.hash_key(b"held");
        let at = t.insert(b"held", b"value", hash).expect("no budget yet");
        let len = t.record(at).encoded_len;
        t.set_disk_budget(1 << 20);
        t.refresh_disk_admission(TierFileBytes::standing(1 << 20));
        assert!(matches!(t.disk_full(), Some(DiskFullCause::Budget { .. })));
        assert!(t.disk_admit_check(1, DiskLine::REWRITES).is_err(), "VACUOUS: a line is open");
        let refusals = t.diskfull_refusals();
        assert_eq!(t.full_for(b"key", 1_000, false, None), None);
        // In place, a write takes no byte: neither line is asked.
        assert_eq!(t.full_for(b"held", 5, false, Some((at, len))), None, "REFUSED IN PLACE");
        assert_eq!(t.update(b"held", b"other", hash, at, len, 0), Ok(at));
        assert_eq!(t.diskfull_refusals(), refusals);
        t.note_flush_device_full();
        assert_eq!(t.full_for(b"key", 1_000, false, None), Some(DiskFullCause::Device));
        assert_eq!(t.diskfull_refusals(), refusals + 1);
    }

    /// An insert that the disk refuses leaves the table as it was, the index
    /// that the next key would grow included (ADR-0063 D1).
    #[test]
    fn a_refused_insert_grows_no_index() {
        let mut t = table();
        let insert = |t: &mut TieredTable, n: u32| {
            let (key, hasher) = (n.to_le_bytes(), KeyHasher::default());
            t.insert(&key, b"value", hasher.hash(&key))
        };
        let keys = (0..).take_while(|&n| !t.index.needs_grow() && insert(&mut t, n).is_ok());
        let keys = keys.count() as u32;
        t.set_disk_budget(1 << 20);
        t.refresh_disk_admission(TierFileBytes::standing(1 << 20));
        let before = (t.len(), t.index.capacity(), t.diskfull_refusals());
        assert!(matches!(insert(&mut t, keys), Err(OpError::DiskFull(_))));
        let refused = (before.0, before.1, before.2 + 1);
        assert_eq!((t.len(), t.index.capacity(), t.diskfull_refusals()), refused);
        t.set_disk_budget(0);
        assert!(insert(&mut t, keys).is_ok());
        assert!(t.index.capacity() > before.1, "VACUOUS: the index had room");
    }

    /// A table over 4 KiB test pages whose window is `window_pages` pages,
    /// its ring the next power of two, on `census`.
    fn paged_table(window_pages: u64, census: &Rc<CapCensus>) -> TieredTable {
        const PAGE: u64 = 4 << 10;
        let demote = DemotionConfig::for_budget(window_pages * PAGE - PAGE, PAGE);
        let ring = demote.ring_reserve_bytes().expect("a ring");
        TieredTable::new(
            AddressSpaceConfig {
                reserve_bytes: ring,
                page_bytes: PAGE as usize,
                life_origin: LogicalAddr::ZERO,
            },
            demote,
            1024,
            KeyHasher::default(),
            census,
            &mut InstanceIssuer::new(),
        )
        .expect("reservation")
    }

    /// One record a 4 KiB page, `pages` of them, with no seal step: every
    /// page's first record would be a mark. Returns each record's start.
    fn place_one_record_a_page(table: &mut TieredTable, pages: u64) -> Vec<LogicalAddr> {
        const PAGE: usize = 4 << 10;
        let mut starts = Vec::with_capacity(pages as usize);
        let value = vec![0x5A; PAGE - 8 - 6];
        for page in 0..pages {
            let key = format!("k{page:05}");
            let hash = table.hash_key(key.as_bytes());
            starts.push(table.insert(key.as_bytes(), &value, hash).expect("the window holds it"));
        }
        starts
    }

    /// A window past the marks' reach: 16,384 pages of 4 KiB (64 MiB), one
    /// record placed a page and none sealed. The marks hold at most their
    /// cap, `SEAL_MARKS_MAX`, where one mark a page held 16,384.
    #[test]
    fn a_window_of_sixteen_thousand_pages_holds_the_marks_within_their_cap() {
        let census = CapCensus::new(inf_foundation::CellId(0)).0;
        let mut table = paged_table(16_384, &census);
        place_one_record_a_page(&mut table, 16_384);
        let marks = table.seal_marks.len();
        assert!(marks <= SEAL_MARKS_MAX as usize, "{marks} seal marks past the cap");
        let row = census.row(SEAL_MARKS.name()).expect("the seal marks' row");
        assert!(row.high_water as usize >= marks, "the row read the marks held");
        assert!(row.high_water <= SEAL_MARKS_MAX, "the row within the cap");
    }

    /// The stride keeps the seal marks under their cap (ADR-0053 D2), as
    /// the unbounded list's first record of each stride bucket: windows of
    /// `cap/2 − 1`, `cap/2`, `cap/2 + 1` and `4 × cap` pages of 4 KiB, one
    /// record a page, the watermarks driven by the seal steps. The marks
    /// hold at most half the cap and one more and cross nothing; then each
    /// seal step lands on a record start and seals at most its slice and
    /// one stride. Last, each window's stride is the least that buckets its
    /// ring into half the cap, from the window's own arithmetic: a wider one
    /// passes every clause above, and a seal step's overrun, which the tail
    /// stall's liveness reads, grows with it.
    #[test]
    fn the_stride_keeps_the_seal_marks_under_their_cap_at_every_window() {
        const PAGE: u64 = 4 << 10;
        let half = u64::from(SEAL_MARKS_MAX) / 2;
        let mut strides = Vec::new();
        for pages in [half - 1, half, half + 1, 4 * u64::from(SEAL_MARKS_MAX)] {
            let census = CapCensus::new(inf_foundation::CellId(0)).0;
            let mut table = paged_table(pages, &census);
            let starts = place_one_record_a_page(&mut table, pages);
            let crossings = census.row(SEAL_MARKS.name()).map_or(0, |row| row.crossings);
            assert_eq!(crossings, 0, "stride-short — {crossings} crossing(s) at {pages} pages");
            let stride = table.seal_marks.stride_bytes();
            // The ring is the window's next power of two: its pages over half
            // the cap, at least one page.
            let least = PAGE * (pages.next_power_of_two() / half).max(1);
            strides.push((pages, stride, least));
            let ro = table.space().ro_boundary();
            let mut model = Vec::new();
            let mut last_bucket = None;
            for start in &starts {
                let bucket = start.to_raw() / stride;
                if last_bucket != Some(bucket) {
                    model.push(*start);
                    last_bucket = Some(bucket);
                }
            }
            model.retain(|start| *start > ro);
            let held: Vec<LogicalAddr> = table.seal_marks.iter().map(SealMark::addr).collect();
            assert_eq!(held, model, "{pages} pages: the marks are the list's bucket firsts");
            assert!(held.len() as u64 <= half + 1, "{pages} pages: {} marks", held.len());
            let slice = table.demote.slice_bytes;
            let mut steps = 0u32;
            loop {
                let before = table.space().ro_boundary();
                let sealed = table.seal_slice();
                if sealed == 0 {
                    break;
                }
                let after = table.space().ro_boundary();
                assert!(starts.binary_search(&after).is_ok(), "{pages} pages: a seal off a start");
                assert!(
                    sealed <= slice + stride,
                    "{pages} pages: {sealed} B sealed from {before:?}"
                );
                steps += 1;
            }
            assert!(steps > 0, "VACUOUS: {pages} pages sealed nothing");
        }
        for (pages, stride, least) in strides {
            assert_eq!(
                stride, least,
                "stride-wide — {pages} pages: {stride} B, the least {least} B"
            );
        }
    }

    #[test]
    fn simulation_digest_observes_resident_changes_and_cold_index_without_mutation() {
        let mut table = table();
        let hash = table.hash_key(b"key");
        let address = table.insert(b"key", b"one", hash).unwrap();
        let before = table.simulation_digest();
        assert_eq!(before.entries, 1);
        assert_eq!(before, table.simulation_digest());
        assert_eq!(table.walk_ckpt_id(), None);
        let record = table.record(address);
        let (len, version) = (record.encoded_len, record.version);
        table.update(b"key", b"two", hash, address, len, version).unwrap();
        assert_ne!(before, table.simulation_digest());
        assert_eq!(table.walk_ckpt_id(), None);
        let mut cold = cold_table();
        let empty = cold.simulation_digest();
        cold.replay_ref(17, LogicalAddr::ZERO);
        assert_ne!(empty, cold.simulation_digest());
        assert_eq!(cold.simulation_digest().entries, 1);
        assert_eq!(cold.walk_ckpt_id(), None);
    }

    fn cold_table() -> TieredTable {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut cold = TieredTable::new(
            AddressSpaceConfig {
                reserve_bytes: 1 << 16,
                page_bytes: 1 << 12,
                life_origin: LogicalAddr::from_raw(1 << 12).unwrap(),
            },
            DemotionConfig::for_budget(1 << 16, 1 << 12),
            64,
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .unwrap();
        cold.seed_recovered_files(
            &[TierFileMeta {
                id: 0,
                base: LogicalAddr::ZERO,
                data_len: 1 << 12,
                reason: inf_log::tier::SealReason::Capacity,
                path: "tier-0.itier".into(),
            }],
            0,
        );
        cold
    }

    fn assert_insert_does_not_resolve_cold(blob: bool) {
        let mut table = cold_table();
        let hash = table.hash_key(b"absent");
        table.replay_ref(hash, LogicalAddr::ZERO);
        let before = table.space.counters().cold_resolves;
        if blob {
            use inf_log::blob::{ExtentId, ExtentWriter};
            let fs = inf_log::fs::mem::MemFs::new();
            let mut writer = ExtentWriter::create(
                &fs,
                std::path::Path::new("shard"),
                ExtentId(0),
                0,
                inf_log::NsId(1),
                3,
                inf_log::TierIoMode::Buffered,
            )
            .unwrap();
            writer.append_chunk(b"one").unwrap();
            let sealed = writer.finish().unwrap();
            table.insert_extent(b"absent", hash, &sealed).unwrap();
        } else {
            table.insert(b"absent", b"one", hash).unwrap();
        }
        assert_eq!(table.space.counters().cold_resolves, before);
    }

    #[test]
    fn inline_insert_assertion_does_not_count_a_cold_lookup() {
        assert_insert_does_not_resolve_cold(false);
    }

    #[test]
    fn extent_insert_assertion_does_not_count_a_cold_lookup() {
        assert_insert_does_not_resolve_cold(true);
    }

    fn table() -> TieredTable {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        TieredTable::new(
            AddressSpaceConfig {
                reserve_bytes: 1 << 16,
                page_bytes: 1 << 12,
                life_origin: LogicalAddr::ZERO,
            },
            DemotionConfig::for_budget(1 << 16, 1 << 12),
            64,
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .expect("reservation")
    }

    fn find(table: &TieredTable, key: &[u8]) -> (LogicalAddr, usize, u32) {
        let hash = table.hash_key(key);
        match table.lookup(key, hash, &[]) {
            TieredLookup::Ram(addr) => {
                let parts = table.record(addr);
                (addr, parts.encoded_len, parts.version)
            }
            other => panic!("expected RAM hit, got {other:?}"),
        }
    }

    /// M4-S05: an exact-fit update of a mutable-region record rewrites in
    /// place — same address, version bumped, no accounting movement.
    #[test]
    fn update_in_place_when_mutable_and_exact_fit() {
        let mut t = table();
        let hash = t.hash_key(b"k");
        let addr = t.insert(b"k", b"aaaa", hash).expect("fits");
        let (_, len, version) = find(&t, b"k");
        let dead_before = t.space().report().dead_bytes;
        let placed = t.update(b"k", b"bbbb", hash, addr, len, version).expect("fits");
        assert_eq!(placed, addr, "exact fit stays in place");
        let (_, _, new_version) = find(&t, b"k");
        assert_eq!(new_version, version.wrapping_add(1));
        assert_eq!(t.record(addr).value, b"bbbb");
        assert_eq!(t.space().report().dead_bytes, dead_before, "in place moves no accounting");
    }

    /// M4-S05/S06: a size-changing update relocates — copy-to-tail, index
    /// repoint, old bytes attributed dead at the repoint moment.
    #[test]
    fn update_relocates_on_size_change() {
        let mut t = table();
        let hash = t.hash_key(b"k");
        let addr = t.insert(b"k", b"aaaa", hash).expect("fits");
        let (_, len, version) = find(&t, b"k");
        let dead_before = t.space().report().dead_bytes;
        let placed = t.update(b"k", b"longer-value", hash, addr, len, version).expect("fits");
        assert_ne!(placed, addr, "size change copies to tail");
        assert_eq!(t.space().report().dead_bytes, dead_before + len as u64);
        let (found, _, new_version) = find(&t, b"k");
        assert_eq!(found, placed);
        assert_eq!(new_version, version.wrapping_add(1));
        assert_eq!(t.record(placed).value, b"longer-value");
    }

    /// M4-S06: a sealed (read-only) record copies to the tail even on an
    /// exact fit — the §3.1 corollary the routing must never violate.
    #[test]
    fn update_of_sealed_record_copies_to_tail() {
        let mut t = table();
        let hash = t.hash_key(b"k");
        let addr = t.insert(b"k", b"aaaa", hash).expect("fits");
        let (_, len, version) = find(&t, b"k");
        let tail = t.space().tail();
        t.space_mut().advance_ro_boundary(tail);
        let placed = t.update(b"k", b"bbbb", hash, addr, len, version).expect("fits");
        assert_ne!(placed, addr, "sealed record never rewrites in place");
        assert_eq!(t.space().resolve(placed), AddrClass::Mutable, "the copy is hot again");
        assert_eq!(t.record(placed).value, b"bbbb");
        assert_eq!(t.record(placed).version, version.wrapping_add(1));
        assert_eq!(t.space().report().dead_bytes, len as u64);
    }

    /// M4-S07: a seal slice advances the ro-boundary toward the mutable-
    /// fraction target, lands only on record starts, and respects the
    /// per-slice byte bound (ADR-0053 D2/D3).
    #[test]
    fn seal_slice_lands_on_record_boundaries_within_the_slice() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        // Budget = quarter ring, target = 25% of that, slice = one page.
        let mut t = TieredTable::new(
            AddressSpaceConfig {
                reserve_bytes: 1 << 16,
                page_bytes: 1 << 12,
                life_origin: LogicalAddr::ZERO,
            },
            DemotionConfig::for_budget(1 << 14, 1 << 12),
            64,
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .expect("reservation");
        // ~40 records ≈ 2.5 pages of mutable bytes (record ≈ 260 B).
        let mut starts = Vec::new();
        for i in 0..40u32 {
            let key = format!("k:{i:04}");
            let addr = t.insert(key.as_bytes(), &[0xAB; 240], t.hash_key(key.as_bytes()));
            starts.push(addr.expect("fits").to_raw());
        }
        let target = t.demotion().mutable_target_bytes();
        assert!(t.mutable_bytes() > target, "the fill exceeds the fraction target");
        let sealed = t.seal_slice();
        assert!(sealed > 0, "a due table seals");
        // The step bound: one slice plus the page-granular mark overshoot.
        assert!(sealed <= t.demotion().slice_bytes + 2 * t.space().page_bytes());
        let ro = t.space().ro_boundary().to_raw();
        assert!(starts.contains(&ro), "the boundary is a record start");
        // Drain to the target: repeated slices converge and stop.
        let mut rounds = 0;
        while t.seal_slice() > 0 {
            rounds += 1;
            assert!(rounds < 64, "seal must converge");
        }
        assert!(
            t.mutable_bytes() >= target,
            "sealing never overshoots the mutable target past a record"
        );
        let counters = t.space().counters();
        assert!(counters.demote_slices >= 1, "slices counted");
        assert_eq!(counters.demote_sealed_bytes, t.space().ro_boundary().to_raw());
    }

    /// M4-S07: a record wider than the slice still seals — minimum one
    /// record of progress per step (the ADR-0053 D2 anti-deadlock rule).
    #[test]
    fn seal_slice_makes_progress_past_an_oversized_record() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut t = TieredTable::new(
            AddressSpaceConfig {
                reserve_bytes: 1 << 16,
                page_bytes: 1 << 12,
                life_origin: LogicalAddr::ZERO,
            },
            // Target 0 mutable bytes: everything is seal debt.
            DemotionConfig { mem_budget_bytes: 1 << 14, mutable_permille: 0, slice_bytes: 256 },
            64,
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .expect("reservation");
        let hash = t.hash_key(b"wide");
        let wide = t.insert(b"wide", &[0x77; 8 << 10], hash).expect("fits");
        let hash2 = t.hash_key(b"next");
        let next = t.insert(b"next", &[0x11; 64], hash2).expect("fits");
        // First slice: the wide record exceeds 256 B but seals whole.
        assert!(t.seal_slice() > 256, "minimum one record of progress");
        assert_eq!(t.space().ro_boundary(), next, "sealed exactly to the next record start");
        assert_eq!(t.space().resolve(wide), AddrClass::ReadOnly);
        // Remaining debt drains to the tail record boundary.
        while t.seal_slice() > 0 {}
        assert_eq!(t.space().ro_boundary(), next, "the tail record has no successor mark yet");
    }

    /// M4-S07 backpressure: a refused write names the flushed watermark
    /// that unblocks it, and after flush + release at that target the
    /// same write fits (ADR-0053 D4 — exact arithmetic, no spurious wake).
    #[test]
    fn stall_target_names_the_unblocking_flushed_watermark() {
        let mut t = table();
        let value = vec![0x5A; (1 << 14) - 32];
        let hash = t.hash_key(b"a");
        t.insert(b"a", &value, hash).expect("fits");
        let hash_b = t.hash_key(b"b");
        t.insert(b"b", &value, hash_b).expect("fits");
        let hash_c = t.hash_key(b"c");
        t.insert(b"c", &value, hash_c).expect("fits");
        let hash_d = t.hash_key(b"d");
        t.insert(b"d", &value, hash_d).expect("fits");
        // The ring (64 KiB) is full: the next write must stall.
        assert!(t.insert(b"e", &value, t.hash_key(b"e")).is_err());
        let target = t.write_stall_target(b"e", &value).expect("watermark progress can help");
        assert_eq!(t.space().counters().tail_alloc_stalls, 1, "the stall is tripwired");
        // MAINTAIN's job, played by the test: seal → flush → release to
        // (at least) the target, then the retried write fits.
        let tail = t.space().tail();
        t.space_mut().advance_ro_boundary(tail);
        t.space_mut().advance_flushed(tail);
        assert!(tail >= target, "the sealed range covers the stall target");
        while t.release_slice() > 0 {}
        t.insert(b"e", &value, t.hash_key(b"e")).expect("fits after release");
    }

    /// M4-S07: release steps are slice-bounded and stop at `flushed`.
    #[test]
    fn release_slice_is_bounded_and_stops_at_flushed() {
        let mut t = table();
        for i in 0..8u32 {
            let key = format!("r:{i}");
            t.insert(key.as_bytes(), &[0x33; 4000], t.hash_key(key.as_bytes())).expect("fits");
        }
        let tail = t.space().tail();
        t.space_mut().advance_ro_boundary(tail);
        t.space_mut().advance_flushed(tail);
        let slice = t.demotion().slice_bytes;
        let mut released_total = 0;
        loop {
            let released = t.release_slice();
            if released == 0 {
                break;
            }
            assert!(released <= slice, "one slice per step");
            released_total += released;
        }
        assert_eq!(released_total, tail.to_raw(), "released exactly the flushed range");
        assert_eq!(t.space().head(), t.space().flushed(), "release stops at flushed");
        assert_eq!(t.release_slice(), 0, "nothing left to release");
    }

    /// M4-S05: the M3 document in-place mutation shape above the boundary
    /// — value-byte surgery plus a version bump through `bytes_mut`, no
    /// record rewrite (ADR-0037 D4 / ADR-0043 over the address space; the
    /// below-boundary refusal is `write_below_ro_boundary_panics` in
    /// `address_space.rs`).
    #[cfg(feature = "doc")]
    #[test]
    fn doc_shape_in_place_patch_above_boundary() {
        let mut t = table();
        let hash = t.hash_key(b"doc");
        let addr = t.insert(b"doc", b"01234567", hash).expect("fits");
        let (_, len, version) = find(&t, b"doc");
        let record = t.space_mut().bytes_mut(addr, len);
        let view = RecordView::new(record);
        let value_at = view.value_offset();
        record[value_at..value_at + 2].copy_from_slice(b"98");
        crate::record::bump_version_in_place(record);
        let parts = t.record(addr);
        assert_eq!(parts.value, b"98234567");
        assert_eq!(parts.version, version.wrapping_add(1));
    }
}
