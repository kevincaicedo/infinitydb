//! Namespace-catalog encoding **v2/v3/v4/v5** (M2-S08/ADR-0015 D3 shape;
//! M4-S19/ADR-0062 D6 adds the tier block; M4.5-S03/ADR-0216 D11 adds the
//! v3 index section; ADR-0100 D1 adds the v4 drop-tombstone section;
//! ADR-0244 D5 adds the v5 entry's path entry limit):
//! the bytes that ride `inf-log`'s `META` envelope.
//! The envelope (write/fsync/rename swap, CRC, version tag) is
//! `inf-log`'s protocol and treats this payload as opaque; `inf-store`
//! owns the encoding. The one file it opens is a boot's: [`DurableCatalog`]
//! reads `META` through the injected file system and syncs its directory.
//!
//! ## Wire format v2/v3 (all integers little-endian)
//!
//! ```text
//! catalog := version: u8 (= 2 | 3 | 4 | 5)
//!            next_id: u32          # node id counter; named ids start at 16;
//!                                  # above every entry's and tombstone's id
//!            count:   u32          # entry count
//!            entry*count
//!            [index_section]       # v3+ (ADR-0216 D11); always present in v4, v5
//!            [dropped_section]     # v4+ (ADR-0100 D1); always present in v5
//! dropped_section := dropped_count: u32      # ≤ DROPPED_IDS_MAX
//!                    dropped_id: u32 * dropped_count
//!                    # strictly ascending; each ≥ 16, < next_id, and
//!                    # absent from the entries (ids never reuse)
//! index_section := next_index_id: u32        # ≥ 1; never regresses
//!                  next_generation: u64      # ≥ 1; never regresses
//!                  index_count: u32          # ≤ INDEXES_PER_NODE_MAX
//!                  index_record*index_count
//! index_record  := id: u32 · generation: u64 · ns: u32 · state: u8
//!                  # 0 = declared, 1 = backfilling, 2 = ready,
//!                  # 3 = dropping
//!                  key_type: u8              # 0 = utf8, 1 = i64,
//!                                            # 2 = f64, 3 = bool
//!                  encoding_version: u16     # must equal 1 (ADR-0074 D1)
//!                  program_len: u16 · program bytes  # M3 bytecode v1
//!                  name_len: u16 · name
//! entry   := id:        u32        # ≥ 16 (0..16 are the implicit defaults),
//!                                  # < next_id (ids never reuse)
//!            mode:      u8         # 0 = memory, 1 = durable, 2 = topic
//!            fsync:     u8         # 0 = none, 1 = everysec, 2 = always
//!            policy:    u8         # 0 = inherit, else EvictionPolicy
//!                                  # discriminant + 1 (1 = noeviction ..
//!                                  # 8 = volatile-lfu)
//!            maxmemory: u64        # u64::MAX = inherit (`None`)
//!            tier:      u8         # 0 = absent, 1 = tier block follows
//!            [tier_block]          # only when tier = 1 (46 bytes)
//!            [path_limit: u8]      # v5 only: 0 = absent (the ceiling),
//!                                  # 1 = a limit follows (ADR-0244 D5)
//!            [path_entries_max: u32]  # only when path_limit = 1;
//!                                  # 1 ..= NS_PATH_ENTRIES_MAX
//!            name_len:  u16
//!            name:      name_len bytes
//! tier_block := mem_budget: u64 · disk_budget: u64 ·
//!               mutable_permille: u16 · maintain_slice: u64 ·
//!               cold_read_qd: u16 · compaction_dead_ratio: u8 ·
//!               compaction_slice: u64 · blob_threshold: u32 ·
//!               tier_io_mode: u8 (0 = buffered, 1 = direct) ·
//!               tail_stall_timeout_ms: u32
//! ```
//!
//! **v1, v2 and v3 decode forever** (ADR-0062 D6 / ADR-0216 D11 /
//! ADR-0100 D1): v1 is v2 without the tier byte; v2 is v3 without the
//! index section; v3 is v4 without the drop-tombstone section — each
//! decodes with the later sections absent; v4 is v5 with every entry's
//! path entry limit absent. The writer emits **v5 iff an entry sets its
//! path entry limit** (ADR-0244 D5), else **v4 iff a drop tombstone is
//! live**, else **v3 iff the index feature has been used** (any index
//! entry, or a moved index counter — a created-then-dropped index must not
//! reset its id space), and v2
//! byte-identically otherwise: never-indexed, tombstone-free nodes stay
//! downgrade-unaffected, the degenerate-case-is-absence rule at the
//! format layer (ADR-0073 D2 precedent). Versions above 5 fail-stop.
//!
//! The tombstone set is **owned by the catalog writer** (the control
//! thread, ADR-0100 D2): cell exports leave `dropped` empty and the
//! writer merges its live set into every payload it writes — `NsCatalog`
//! carries the field so one encoder serves both.
//!
//! Decode is **fail-stop** for callers (§8.4 honesty): unknown version,
//! truncation, trailing bytes, invalid mode/fsync/policy/tier bytes,
//! invalid or reserved names, reserved ids, duplicate ids, and an entry
//! id at or above `next_id` (a counter that would issue it again, ADR-0015
//! D2; the boot's counter check, ADR-0148 D4) are all typed errors —
//! nothing is skipped or repaired. Cross-field rules are
//! enforced too: encode always writes the *resolved* fsync class for
//! durable entries (`None` normalizes to `everysec`, the registry
//! default), so decode requires durable ⇒ fsync ≠ 0 and non-durable ⇒
//! fsync = 0; durable ⇒ policy = 0 (ADR-0015 D5); tier present ⇒ durable
//! (ADR-0062 D1), and a decoded tier block runs the same range gauntlet
//! the command parser does; a v5 path entry limit is built through the
//! one range check the command parser runs (`PathEntriesMax::new`).
//! `maxmemory = u64::MAX` is the reserved
//! inherit sentinel — a literal budget of `u64::MAX` is not
//! representable (it would be meaningless).
// ADR-0144 D2/D3: a decoder scope; docs/lint-scopes.tsv names its tier per lint family.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

mod index_book;

mod durable;

pub use durable::DurableCatalog;

use core::fmt;

use inf_log::fs::TierIoMode;
use inf_log::{FsyncClass, NsId};

use crate::evict::EvictionPolicy;
use crate::index_key::{INDEX_KEY_ENCODING_VERSION, IndexKeyType};
use crate::index_registry::{
    FIRST_INDEX_GENERATION, FIRST_INDEX_ID, INDEX_PROGRAM_MAX, INDEXES_PER_NODE_MAX, IndexId,
    IndexSpec, IndexState,
};
use crate::limits::{NS_PATH_ENTRIES_MAX, PathEntriesMax};
use crate::ns::{FIRST_NAMED_NS_ID, NsMode, NsSpec, TierSpec, is_default_name, valid_ns_name};

pub use index_book::{
    IndexBook, IndexDeclaration, IndexDelta, IndexPair, IndexRebuild, Readiness, ReadinessDelta,
};

/// v5 = v4 + each entry's path entry limit (ADR-0244 D5); the index and
/// tombstone sections are always present in v5.
const CATALOG_VERSION_V5: u8 = 5;
/// v4 = v3 + the drop-tombstone section (ADR-0100 D1); the index
/// section is always present in v4.
const CATALOG_VERSION_V4: u8 = 4;
/// Format bound on the tombstone section (the writer's own bound,
/// `DROPPED_NS_MAX`, is smaller — a payload above this is corrupt).
pub const DROPPED_IDS_MAX: usize = 4096;
/// v3 = v2 + the index section (M4.5-S03, ADR-0216 D11).
const CATALOG_VERSION_V3: u8 = 3;
const CATALOG_VERSION: u8 = 2;
/// The last version whose payloads this decoder still accepts (v1 = the
/// v0.3.0-alpha on-disk catalogs — tier-absent by construction).
const CATALOG_VERSION_V1: u8 = 1;
/// Fixed tier-block size (ADR-0062 D6).
const TIER_BLOCK_BYTES: usize = 46;

/// The index half of the catalog (ADR-0216 D11): the two never-regressing
/// allocator counters plus every live index declaration. Pristine (never
/// used) ⇒ the payload stays v2 byte-identically.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IndexCatalog {
    /// Next index id the node allocator hands out (≥ [`FIRST_INDEX_ID`];
    /// ids are allocated once and never reused — the ADR-0015 D2 rule).
    pub next_id: u32,
    /// Next generation (catalog-global monotone counter, ≥ 1).
    pub next_generation: u64,
    pub entries: Vec<IndexSpec>,
}

impl Default for IndexCatalog {
    fn default() -> IndexCatalog {
        IndexCatalog {
            next_id: FIRST_INDEX_ID,
            next_generation: FIRST_INDEX_GENERATION,
            entries: Vec::new(),
        }
    }
}

impl IndexCatalog {
    /// True while the index feature has never been used — the writer's
    /// v2-vs-v3 pivot (ADR-0216 D11.2).
    #[must_use]
    pub fn is_pristine(&self) -> bool {
        self.entries.is_empty()
            && self.next_id == FIRST_INDEX_ID
            && self.next_generation == FIRST_INDEX_GENERATION
    }

    /// Every record keeps ADR-0216 D11.4's namespace rule against
    /// `ns_entries`, a payload's namespace section ([`index_namespace_rule`]):
    /// the first record that breaks it, as its decode refusal.
    ///
    /// # Errors
    /// `IndexUnknownNamespace` or `IndexOnTieredNamespace` of that record.
    pub fn namespaces_held(&self, ns_entries: &[NsSpec]) -> Result<(), CatalogError> {
        self.entries.iter().try_for_each(|record| index_namespace_rule(record.ns, ns_entries))
    }
}

/// ADR-0216 D11.4's namespace rule for one index record: a default namespace
/// (`0..16`) is always valid; a named one is an entry of the same payload's
/// namespace section, and not tiered (ADR-0072 D8a). The decoder refuses a
/// record that breaks it, and the catalog writer stops before a swap whose
/// payload would, so no payload the writer swaps is one a boot refuses.
///
/// # Errors
/// `IndexUnknownNamespace` for a named namespace the section lacks;
/// `IndexOnTieredNamespace` for a tiered one.
pub fn index_namespace_rule(ns: NsId, ns_entries: &[NsSpec]) -> Result<(), CatalogError> {
    if ns.0 < FIRST_NAMED_NS_ID {
        return Ok(());
    }
    let spec =
        ns_entries.iter().find(|e| e.id == ns).ok_or(CatalogError::IndexUnknownNamespace(ns.0))?;
    if spec.tier.is_some() {
        return Err(CatalogError::IndexOnTieredNamespace(ns.0));
    }
    Ok(())
}

/// The node's namespace catalog: the id counter plus every named entry,
/// and (since v3) the index declarations. Boot seeds each cell's
/// registry from it before cells replay or serve (ADR-0015 D3); DDL
/// persists it through the `META` swap.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct NsCatalog {
    /// Next id the node-level counter issues (≥ [`FIRST_NAMED_NS_ID`]):
    /// above every live and tombstoned id, `u32::MAX` once none is left.
    pub next_id: u32,
    pub entries: Vec<NsSpec>,
    /// Index declarations + counters (M4.5-S03, ADR-0216 D11).
    pub index: IndexCatalog,
    /// Drop tombstones (ADR-0100 D1/D2): ids of durable namespaces whose
    /// `DROP` is durable but whose per-cell `MANIFEST`/checkpoint residue
    /// may still name them. Owned by the catalog writer — cell exports
    /// leave it empty. Strictly ascending; never a live entry.
    pub dropped: Vec<u32>,
}

/// The namespace section of a catalog: the id counter and every named
/// entry. It is what a cell exports of its registry for a namespace DDL,
/// and what the catalog writer keeps of the payload it last wrote. It has
/// no index section and no tombstones: both are the writer's own, so no
/// export can carry index state into a payload (ADR-0215 D3).
///
/// ```
/// let next_id = inf_store::FIRST_NAMED_NS_ID;
/// let _ = inf_store::NsExport { next_id, entries: Vec::new() };
/// ```
///
/// ```compile_fail,E0560
/// let next_id = inf_store::FIRST_NAMED_NS_ID;
/// let index = Some(inf_store::IndexCatalog::default());
/// let _ = inf_store::NsExport { next_id, entries: Vec::new(), index };
/// ```
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct NsExport {
    /// As [`NsCatalog::next_id`].
    pub next_id: u32,
    pub entries: Vec<NsSpec>,
    /// Canary: an export claims index state, as it did when the writer
    /// shaped its payload from one.
    #[cfg(inf_canary_idx_snapshot_wins)]
    pub index: Option<IndexCatalog>,
}

impl NsExport {
    /// The section of `next_id` and `entries`.
    #[must_use]
    pub fn new(next_id: u32, entries: Vec<NsSpec>) -> NsExport {
        NsExport {
            next_id,
            entries,
            #[cfg(inf_canary_idx_snapshot_wins)]
            index: None,
        }
    }

    /// The payload of this section, `index` and the `dropped` tombstones:
    /// [`NsCatalog::encode`]'s bytes for them.
    #[must_use]
    pub fn encode_with(&self, index: &IndexCatalog, dropped: &[u32]) -> Vec<u8> {
        encode_parts(self.next_id, &self.entries, index, dropped)
    }

    /// The catalog of this section and `index`, with no tombstone.
    #[must_use]
    pub fn with_index(self, index: IndexCatalog) -> NsCatalog {
        NsCatalog { next_id: self.next_id, entries: self.entries, index, dropped: Vec::new() }
    }

    /// The section's encoded size.
    #[must_use]
    pub fn encoded_bytes(&self) -> usize {
        section_bytes(&self.entries)
    }
}

/// Why a catalog payload failed to decode. Every variant means the `META`
/// payload is corrupt, foreign, or newer than this binary — callers must
/// fail-stop, never guess.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum CatalogError {
    /// Version byte outside the known vocabulary.
    UnknownVersion(u8),
    /// Payload ends before its declared extent.
    Truncated,
    /// Bytes remain after the declared entries.
    TrailingBytes,
    /// Mode byte outside `0..=2`.
    InvalidMode(u8),
    /// Fsync byte outside `0..=2`, zero on a durable entry, or non-zero on
    /// a non-durable entry.
    InvalidFsync(u8),
    /// Policy byte outside `0..=8`, or non-zero on a durable entry.
    InvalidPolicy(u8),
    /// Name fails [`valid_ns_name`] or collides with a default name.
    InvalidName,
    /// Entry id below [`FIRST_NAMED_NS_ID`] (defaults are implicit).
    ReservedId(u32),
    /// Two entries claim the same id (ids are never reused).
    DuplicateId(u32),
    /// A live entry's id is at or above `next_id`: an id the counter never
    /// issued, which it would issue again (ids are never reused).
    IdNotIssued { id: u32, next_id: u32 },
    /// Tier presence byte outside `0..=1` (M4-S19, ADR-0062 D6).
    InvalidTierByte(u8),
    /// Tier block violates a cross-field or range rule; the reason names
    /// it (the same gauntlet the command parser runs — one vocabulary).
    InvalidTierConfig(&'static str),
    /// A tiered entry carries `MAXMEMORY` (M4-S27, ADR-0068 D1): one
    /// budget authority per namespace — the parser refuses it, so a
    /// catalog holding it is corrupt or foreign.
    TierOwnsBudget(u32),
    /// An index record violates a byte-level or range rule (M4.5-S03,
    /// ADR-0216 D11.4); the reason names it.
    InvalidIndexRecord(&'static str),
    /// An index record's key-encoding version is not the one this binary
    /// writes — a future-encoding catalog needs a future binary
    /// (ADR-0074 D1 / ADR-0073 D7 posture).
    UnknownIndexEncodingVersion(u16),
    /// Two index records claim the same id (ids are never reused).
    DuplicateIndexId(u32),
    /// An index names a named namespace absent from this payload
    /// (defaults `0..16` are implicitly valid).
    IndexUnknownNamespace(u32),
    /// An index names a tiered namespace — `INF.IDX` refuses them
    /// (ADR-0072 D8a), so bytes claiming one are corrupt or foreign.
    IndexOnTieredNamespace(u32),
    /// Index records present but this build has no document engine
    /// (`doc` feature off): declarations cannot be maintained, so the
    /// catalog refuses typed rather than silently dropping them (L8;
    /// the ADR-0073 D7 boundary posture).
    IndexesRequireDocBuild,
    /// A drop tombstone violates the v4 rules (ADR-0100 D1): reserved
    /// id, not strictly ascending, at or above `next_id`, naming a live
    /// entry, or a section above [`DROPPED_IDS_MAX`] (carried as
    /// `u32::MAX`).
    InvalidDroppedId(u32),
    /// A v5 entry's path entry limit is outside 1 to
    /// [`NS_PATH_ENTRIES_MAX`] (ADR-0244 D5).
    InvalidPathEntriesMax { id: u32, value: u32 },
    /// A v5 entry's path-limit presence byte is outside `0..=1`.
    InvalidPathLimitByte(u8),
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CatalogError::UnknownVersion(v) => write!(f, "unknown catalog version {v}"),
            CatalogError::Truncated => write!(f, "catalog payload truncated"),
            CatalogError::TrailingBytes => write!(f, "trailing bytes after catalog entries"),
            CatalogError::InvalidMode(b) => write!(f, "invalid namespace mode byte {b}"),
            CatalogError::InvalidFsync(b) => write!(f, "invalid fsync byte {b}"),
            CatalogError::InvalidPolicy(b) => write!(f, "invalid eviction policy byte {b}"),
            CatalogError::InvalidName => write!(f, "invalid namespace name"),
            CatalogError::ReservedId(id) => write!(f, "namespace id {id} is reserved"),
            CatalogError::DuplicateId(id) => write!(f, "duplicate namespace id {id}"),
            CatalogError::IdNotIssued { id, next_id } => write!(
                f,
                "namespace id {id} is at or above the catalog's next id {next_id}: the counter \
                 would issue it again"
            ),
            CatalogError::InvalidTierByte(b) => write!(f, "invalid tier presence byte {b}"),
            CatalogError::InvalidTierConfig(reason) => write!(f, "invalid tier config: {reason}"),
            CatalogError::TierOwnsBudget(id) => {
                write!(
                    f,
                    "tiered namespace id {id} carries MAXMEMORY (MEM-BUDGET is its one budget \
                         authority)"
                )
            }
            CatalogError::InvalidIndexRecord(reason) => {
                write!(f, "invalid index record: {reason}")
            }
            CatalogError::UnknownIndexEncodingVersion(v) => {
                write!(f, "unknown index key-encoding version {v}")
            }
            CatalogError::DuplicateIndexId(id) => write!(f, "duplicate index id {id}"),
            CatalogError::IndexUnknownNamespace(ns) => {
                write!(f, "index names unknown namespace id {ns}")
            }
            CatalogError::IndexOnTieredNamespace(ns) => {
                write!(f, "index on tiered namespace id {ns} (INF.IDX refuses tiered namespaces)")
            }
            CatalogError::IndexesRequireDocBuild => {
                write!(f, "catalog declares indexes but this build has no document engine")
            }
            CatalogError::InvalidDroppedId(id) => {
                write!(
                    f,
                    "invalid drop tombstone {id} (reserved, unordered, live, or above next_id)"
                )
            }
            CatalogError::InvalidPathEntriesMax { id, value } => write!(
                f,
                "namespace {id}: path-entries-max {value} is outside 1 to {NS_PATH_ENTRIES_MAX}"
            ),
            CatalogError::InvalidPathLimitByte(b) => write!(f, "invalid path-limit byte {b}"),
        }
    }
}

impl std::error::Error for CatalogError {}

impl NsCatalog {
    /// The catalog of a data directory no DDL has written (no `META`): no
    /// namespace, no index and no tombstone.
    #[must_use]
    pub fn empty() -> NsCatalog {
        NsCatalog {
            next_id: FIRST_NAMED_NS_ID,
            entries: Vec::new(),
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        }
    }

    /// Encodes the catalog (see module docs): v5 when an entry sets its
    /// path entry limit, v4 when a drop tombstone is live, v3 when the index
    /// feature has been used, v2 byte-identically otherwise (ADR-0244 D5,
    /// ADR-0216 D11.2, ADR-0100 D1). Durable entries always
    /// encode a resolved fsync class (`None` → `everysec`).
    ///
    /// # Panics
    /// A tombstone set that violates its own rules (unsorted, reserved,
    /// live) — the writer builds it, so that is a violated invariant.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        encode_parts(self.next_id, &self.entries, &self.index, &self.dropped)
    }

    /// Decodes a v1, v2, v3, v4 or v5 payload, enforcing every format and
    /// registry rule (see module docs). v1 — the v0.3.0-alpha on-disk
    /// format — is v2 without the tier byte; v2 is v3 without the index
    /// section; v3 is v4 without the tombstone section; each decodes
    /// with the later sections absent (a shipped catalog never becomes
    /// unreadable).
    ///
    /// # Errors
    /// A [`CatalogError`] naming the violated rule; callers fail-stop.
    pub fn decode(buf: &[u8]) -> Result<NsCatalog, CatalogError> {
        let mut r = Cursor { buf, at: 0 };
        let version = r.u8()?;
        if !(CATALOG_VERSION_V1..=CATALOG_VERSION_V5).contains(&version) {
            return Err(CatalogError::UnknownVersion(version));
        }
        let next_id = r.u32_le()?;
        let count = r.u32_le()?;
        let mut entries = Vec::new();
        for _ in 0..count {
            let entry = decode_entry(&mut r, version)?;
            validate_entry_id(entry.id.0, next_id, &entries)?;
            entries.push(entry);
        }
        let index = if version >= CATALOG_VERSION_V3 {
            decode_index_section(&mut r, &entries)?
        } else {
            IndexCatalog::default()
        };
        let dropped = if version >= CATALOG_VERSION_V4 {
            decode_dropped_section(&mut r, next_id, &entries)?
        } else {
            Vec::new()
        };
        if r.at != buf.len() {
            return Err(CatalogError::TrailingBytes);
        }
        Ok(NsCatalog { next_id, entries, index, dropped })
    }
}

/// A namespace entry's fixed bytes, its tier block and its name aside.
const NS_ENTRY_FIXED_BYTES: usize = 18;
/// The namespace section's own header: the counter and the entry count.
const NS_SECTION_HEADER_BYTES: usize = 8;

/// The namespace section's encoded size. Saturating: a capacity hint and a
/// gauge, never an offset.
fn section_bytes(entries: &[NsSpec]) -> usize {
    let v5 = sets_path_limit(entries);
    entries.iter().fold(NS_SECTION_HEADER_BYTES, |sum, e| {
        let tier = if e.tier.is_some() { TIER_BLOCK_BYTES } else { 0 };
        let path_limit = match (v5, e.path_entries_max) {
            (false, _) => 0,
            (true, None) => PATH_LIMIT_BYTE_BYTES,
            (true, Some(_)) => PATH_LIMIT_BYTE_BYTES + PATH_LIMIT_VALUE_BYTES,
        };
        let fixed = NS_ENTRY_FIXED_BYTES.saturating_add(tier).saturating_add(path_limit);
        sum.saturating_add(fixed).saturating_add(e.name.len())
    })
}

/// A v5 entry's path-limit presence byte.
const PATH_LIMIT_BYTE_BYTES: usize = 1;
/// A v5 entry's path entry limit, where its presence byte is 1.
const PATH_LIMIT_VALUE_BYTES: usize = 4;

/// The writer's v5 pivot (ADR-0244 D5): some entry sets its path entry
/// limit. Absent everywhere, the payload is the one the writer before the
/// limit emits, byte for byte.
fn sets_path_limit(entries: &[NsSpec]) -> bool {
    // The planted canary pivots every catalog, so a catalog with no limit
    // is written in a format an older binary refuses.
    cfg!(inf_canary_catalog_v5_always) || entries.iter().any(|e| e.path_entries_max.is_some())
}

/// The one encoder of a payload, from its parts ([`NsCatalog::encode`]).
fn encode_parts(
    next_id: u32,
    entries: &[NsSpec],
    index: &IndexCatalog,
    dropped: &[u32],
) -> Vec<u8> {
    let dropped_len = dropped.len().saturating_mul(4);
    let capacity = section_bytes(entries).saturating_add(1).saturating_add(dropped_len);
    let mut out = Vec::with_capacity(capacity);
    let version = if sets_path_limit(entries) {
        CATALOG_VERSION_V5
    } else if !dropped.is_empty() {
        CATALOG_VERSION_V4
    } else if index.is_pristine() {
        CATALOG_VERSION
    } else {
        CATALOG_VERSION_V3
    };
    out.push(version);
    out.extend_from_slice(&next_id.to_le_bytes());
    out.extend_from_slice(&len_u32(entries.len()).to_le_bytes());
    for (at, entry) in entries.iter().enumerate() {
        // The wrap canary's writer emits the id its spent counter issued: the
        // wire's ids oracle, not this check, must see it (ADR-0148 D4).
        debug_assert!(
            cfg!(inf_canary_ns_id_wraps)
                || validate_entry_id(entry.id.0, next_id, &entries[..at]).is_ok(),
            "the writer emits each id once, below the counter that issued it"
        );
        encode_entry(entry, version, &mut out);
    }
    if version >= CATALOG_VERSION_V3 {
        encode_index_section(index, &mut out);
    }
    if version >= CATALOG_VERSION_V4 {
        debug_assert!(
            validate_dropped(dropped, next_id, entries).is_ok(),
            "the writer builds a rule-abiding tombstone set"
        );
        out.extend_from_slice(&len_u32(dropped.len()).to_le_bytes());
        for id in dropped {
            out.extend_from_slice(&id.to_le_bytes());
        }
    }
    out
}

fn encode_entry(e: &NsSpec, version: u8, out: &mut Vec<u8>) {
    debug_assert!(valid_ns_name(&e.name), "catalog entries carry validated names");
    out.extend_from_slice(&e.id.0.to_le_bytes());
    out.push(mode_to_byte(e.mode));
    out.push(fsync_to_byte(e));
    out.push(policy_to_byte(e.policy));
    out.extend_from_slice(&e.maxmemory.unwrap_or(u64::MAX).to_le_bytes());
    match &e.tier {
        None => out.push(0),
        Some(tier) => {
            debug_assert!(tier.validate().is_ok(), "registered tier specs are validated");
            out.push(1);
            encode_tier_block(tier, out);
        }
    }
    if version >= CATALOG_VERSION_V5 {
        match e.path_entries_max {
            None => out.push(0),
            Some(limit) => {
                out.push(1);
                out.extend_from_slice(&limit.get().to_le_bytes());
            }
        }
    }
    out.extend_from_slice(&len_u16(e.name.len()).to_le_bytes());
    out.extend_from_slice(&e.name);
}

/// A live entry's id against the entries before it and the counter, the
/// rule both sides check: each id once, and below `next_id` — an id at or
/// above it is one the counter would issue again (ADR-0148 D4).
fn validate_entry_id(id: u32, next_id: u32, before: &[NsSpec]) -> Result<(), CatalogError> {
    if before.iter().any(|e| e.id.0 == id) {
        return Err(CatalogError::DuplicateId(id));
    }
    if id >= next_id {
        return Err(CatalogError::IdNotIssued { id, next_id });
    }
    Ok(())
}

/// The v4 tombstone rules (ADR-0100 D1): strictly ascending, each a named
/// id below `next_id`, none a live entry.
fn validate_dropped(dropped: &[u32], next_id: u32, entries: &[NsSpec]) -> Result<(), CatalogError> {
    if dropped.len() > DROPPED_IDS_MAX {
        return Err(CatalogError::InvalidDroppedId(u32::MAX));
    }
    let mut prev: Option<u32> = None;
    for &id in dropped {
        if id < FIRST_NAMED_NS_ID
            || id >= next_id
            || prev.is_some_and(|p| id <= p)
            || entries.iter().any(|e| e.id.0 == id)
        {
            return Err(CatalogError::InvalidDroppedId(id));
        }
        prev = Some(id);
    }
    Ok(())
}

/// Decodes the v4 tombstone section against the already-decoded entries.
/// Fail-stop strict: nothing is skipped or repaired.
fn decode_dropped_section(
    r: &mut Cursor<'_>,
    next_id: u32,
    entries: &[NsSpec],
) -> Result<Vec<u32>, CatalogError> {
    let count = r.u32_le()? as usize;
    if count > DROPPED_IDS_MAX {
        return Err(CatalogError::InvalidDroppedId(u32::MAX));
    }
    let mut dropped = Vec::with_capacity(count);
    for _ in 0..count {
        dropped.push(r.u32_le()?);
    }
    validate_dropped(&dropped, next_id, entries)?;
    Ok(dropped)
}

fn decode_entry(r: &mut Cursor<'_>, version: u8) -> Result<NsSpec, CatalogError> {
    let id = r.u32_le()?;
    if id < FIRST_NAMED_NS_ID {
        return Err(CatalogError::ReservedId(id));
    }
    let mode = mode_from_byte(r.u8()?)?;
    let fsync = fsync_from_byte(r.u8()?, mode)?;
    let policy = policy_from_byte(r.u8()?, mode)?;
    let maxmemory = match r.u64_le()? {
        u64::MAX => None,
        v => Some(v),
    };
    let tier = if version >= CATALOG_VERSION {
        match r.u8()? {
            0 => None,
            1 => Some(decode_tier_block(r, mode)?),
            b => return Err(CatalogError::InvalidTierByte(b)),
        }
    } else {
        None
    };
    if tier.is_some() && maxmemory.is_some() {
        // The same rule the command parser enforces (ADR-0068 D1): a
        // tiered namespace's budget authority is MEM-BUDGET alone.
        return Err(CatalogError::TierOwnsBudget(id));
    }
    let path_entries_max =
        if version >= CATALOG_VERSION_V5 { decode_path_limit(r, id)? } else { None };
    let name_len = r.u16_le()?;
    let name = r.bytes(usize::from(name_len))?.to_vec();
    if !valid_ns_name(&name) || is_default_name(&name) {
        return Err(CatalogError::InvalidName);
    }
    Ok(NsSpec { id: NsId(id), name, mode, fsync, policy, maxmemory, tier, path_entries_max })
}

/// A v5 entry's path entry limit (ADR-0244 D5): its presence byte, then
/// the value built through the one range check the command parser runs.
fn decode_path_limit(r: &mut Cursor<'_>, id: u32) -> Result<Option<PathEntriesMax>, CatalogError> {
    match r.u8()? {
        0 => Ok(None),
        1 => {
            let value = r.u32_le()?;
            let limit = PathEntriesMax::new(u64::from(value))
                .ok_or(CatalogError::InvalidPathEntriesMax { id, value })?;
            // The planted canary reads the field and keeps none: a node
            // restarted on its catalog serves the namespace at the ceiling.
            if cfg!(inf_canary_ns_limit_decode_drops) {
                return Ok(None);
            }
            Ok(Some(limit))
        }
        b => Err(CatalogError::InvalidPathLimitByte(b)),
    }
}

/// A validated value as its 16-bit on-disk field. The registries admit
/// nothing wider (name and program lengths, the permille); past it is a violated
/// writer invariant — a fail-stop, never a wrapped length in the durable
/// catalog a boot then mis-frames.
fn len_u16(len: usize) -> u16 {
    u16::try_from(len).expect("catalog field exceeds its u16 width")
}

/// A registry entry count as its 32-bit on-disk field (see [`len_u16`]).
fn len_u32(len: usize) -> u32 {
    u32::try_from(len).expect("catalog count exceeds its u32 width")
}

/// The index section, its counters, count and records checked against the
/// rules its decoder refuses by: a writer never emits what the next boot
/// refuses. The namespace rule is the one exception: the catalog writer holds
/// it before its swap, a release check with its own canary, and a copy here
/// would stop that canary's payload before the check it plants.
fn encode_index_section(index: &IndexCatalog, out: &mut Vec<u8>) {
    debug_assert!(
        validate_index_counters(index.next_id, index.next_generation).is_ok(),
        "the writer's index counters sit at or above their floors"
    );
    debug_assert!(
        validate_index_count(index.entries.len()).is_ok(),
        "the writer's index count sits within the node cap, in a doc build"
    );
    for (at, record) in index.entries.iter().enumerate() {
        debug_assert!(
            validate_index_record(record).is_ok(),
            "the writer emits index records its decoder accepts"
        );
        // Canary: a payload with the boot's counters leaves the writer, and
        // the boot that reads it judges it.
        debug_assert!(
            cfg!(inf_canary_idx_floors_not_covered)
                || validate_index_identity(record, index, &index.entries[..at]).is_ok(),
            "the writer emits each index once, below the counters that issued it"
        );
    }
    // The plant: a payload that moves one index leaves out another, Ready.
    if cfg!(inf_canary_catalog_index_left_out)
        && index.entries.iter().any(|e| e.state != IndexState::Ready)
        && let Some(at) = index.entries.iter().position(|e| e.state == IndexState::Ready)
    {
        let mut short = index.clone();
        short.entries.remove(at);
        return encode_index_section_unchecked(&short, out);
    }
    encode_index_section_unchecked(index, out);
}

/// The index section's bytes, its rules unchecked: the writer's own body,
/// and the decoder tests' way to emit what a writer past the rules would.
fn encode_index_section_unchecked(index: &IndexCatalog, out: &mut Vec<u8>) {
    out.extend_from_slice(&index.next_id.to_le_bytes());
    out.extend_from_slice(&index.next_generation.to_le_bytes());
    out.extend_from_slice(&len_u32(index.entries.len()).to_le_bytes());
    for e in &index.entries {
        out.extend_from_slice(&e.id.0.to_le_bytes());
        out.extend_from_slice(&e.generation.to_le_bytes());
        out.extend_from_slice(&e.ns.0.to_le_bytes());
        out.push(index_state_to_byte(e.state));
        out.push(index_key_type_to_byte(e.key_type));
        out.extend_from_slice(&INDEX_KEY_ENCODING_VERSION.to_le_bytes());
        out.extend_from_slice(&len_u16(e.program.len()).to_le_bytes());
        out.extend_from_slice(&e.program);
        out.extend_from_slice(&len_u16(e.name.len()).to_le_bytes());
        out.extend_from_slice(&e.name);
    }
}

/// Decodes the v3 index section against the already-decoded namespace
/// entries (the cross-field rules of ADR-0216 D11.4). Fail-stop strict:
/// nothing is skipped or repaired.
fn decode_index_section(
    r: &mut Cursor<'_>,
    ns_entries: &[NsSpec],
) -> Result<IndexCatalog, CatalogError> {
    let next_id = r.u32_le()?;
    let next_generation = r.u64_le()?;
    validate_index_counters(next_id, next_generation)?;
    let count = r.u32_le()?;
    validate_index_count(count as usize)?;
    let mut index = IndexCatalog { next_id, next_generation, entries: Vec::new() };
    for _ in 0..count {
        let entry = decode_index_record(r)?;
        validate_index_record(&entry)?;
        // Bytes that break the namespace rule are corrupt.
        index_namespace_rule(entry.ns, ns_entries)?;
        validate_index_identity(&entry, &index, &index.entries)?;
        index.entries.push(entry);
    }
    Ok(index)
}

/// The index count, the rule both sides check: at most the node cap, and
/// none in a build without the document engine, which cannot maintain them
/// (the catalog refuses typed rather than drop them; ADR-0073 D7).
fn validate_index_count(count: usize) -> Result<(), CatalogError> {
    if count > INDEXES_PER_NODE_MAX {
        return Err(CatalogError::InvalidIndexRecord("index count above the node cap"));
    }
    if count > 0 && !cfg!(feature = "doc") {
        return Err(CatalogError::IndexesRequireDocBuild);
    }
    Ok(())
}

/// One record's own rules, the ones both sides check: its id and generation
/// past the reserved zero, its path program within its length bound and
/// through the gauntlet the DDL path runs, and a valid name.
fn validate_index_record(record: &IndexSpec) -> Result<(), CatalogError> {
    if record.id.0 < FIRST_INDEX_ID {
        return Err(CatalogError::InvalidIndexRecord("reserved index id 0"));
    }
    if record.generation < FIRST_INDEX_GENERATION {
        return Err(CatalogError::InvalidIndexRecord("reserved generation 0"));
    }
    if record.program.is_empty() || record.program.len() > INDEX_PROGRAM_MAX {
        return Err(CatalogError::InvalidIndexRecord("path program length out of range"));
    }
    // The one gauntlet (shared with the DDL path): valid M3 bytecode v1,
    // inside the §3.1 indexable-path fence. Doc builds only — count > 0
    // already refused at the count without the feature.
    #[cfg(feature = "doc")]
    crate::index_registry::validate_index_program(&record.program)
        .map_err(CatalogError::InvalidIndexRecord)?;
    if !valid_ns_name(&record.name) {
        return Err(CatalogError::InvalidIndexRecord("invalid index name"));
    }
    Ok(())
}

/// The index counters against their floors, the rule both sides check: ids
/// and generations are issued from one, so a counter below it is corrupt.
fn validate_index_counters(next_id: u32, next_generation: u64) -> Result<(), CatalogError> {
    if next_id < FIRST_INDEX_ID || next_generation < FIRST_INDEX_GENERATION {
        return Err(CatalogError::InvalidIndexRecord("counter below its floor"));
    }
    Ok(())
}

/// A record against the counters of `index` and the records before it, the
/// rule both sides check: its id and generation below their counters (one at
/// or above is one the allocator would issue again; ADR-0015 D2), its id
/// once, and its name once in its namespace.
fn validate_index_identity(
    record: &IndexSpec,
    index: &IndexCatalog,
    before: &[IndexSpec],
) -> Result<(), CatalogError> {
    if record.id.0 >= index.next_id || record.generation >= index.next_generation {
        return Err(CatalogError::InvalidIndexRecord("counter regressed below a record"));
    }
    if before.iter().any(|e| e.id == record.id) {
        return Err(CatalogError::DuplicateIndexId(record.id.0));
    }
    if before.iter().any(|e| e.ns == record.ns && e.name == record.name) {
        return Err(CatalogError::InvalidIndexRecord("duplicate index name in namespace"));
    }
    Ok(())
}

/// One index record's bytes, refused only for what no field can carry (a
/// truncation, an enum byte outside its vocabulary, an encoding this binary
/// does not write): every rule on the values is the section's, which the
/// writer checks too.
fn decode_index_record(r: &mut Cursor<'_>) -> Result<IndexSpec, CatalogError> {
    let id = IndexId(r.u32_le()?);
    let generation = r.u64_le()?;
    let ns = NsId(r.u32_le()?);
    let state = index_state_from_byte(r.u8()?)?;
    let key_type = index_key_type_from_byte(r.u8()?)?;
    let encoding_version = r.u16_le()?;
    if encoding_version != INDEX_KEY_ENCODING_VERSION {
        return Err(CatalogError::UnknownIndexEncodingVersion(encoding_version));
    }
    let program_len = usize::from(r.u16_le()?);
    let program = r.bytes(program_len)?.to_vec();
    let name_len = usize::from(r.u16_le()?);
    let name = r.bytes(name_len)?.to_vec();
    Ok(IndexSpec { id, generation, ns, name, program, key_type, state })
}

fn index_state_to_byte(state: IndexState) -> u8 {
    match state {
        IndexState::Declared => 0,
        IndexState::Backfilling => 1,
        IndexState::Ready => 2,
        IndexState::Dropping => 3,
    }
}

fn index_state_from_byte(b: u8) -> Result<IndexState, CatalogError> {
    Ok(match b {
        0 => IndexState::Declared,
        1 => IndexState::Backfilling,
        2 => IndexState::Ready,
        3 => IndexState::Dropping,
        _ => return Err(CatalogError::InvalidIndexRecord("invalid index state byte")),
    })
}

fn index_key_type_to_byte(key_type: IndexKeyType) -> u8 {
    match key_type {
        IndexKeyType::Utf8 => 0,
        IndexKeyType::I64 => 1,
        IndexKeyType::F64 => 2,
        IndexKeyType::Bool => 3,
    }
}

fn index_key_type_from_byte(b: u8) -> Result<IndexKeyType, CatalogError> {
    Ok(match b {
        0 => IndexKeyType::Utf8,
        1 => IndexKeyType::I64,
        2 => IndexKeyType::F64,
        3 => IndexKeyType::Bool,
        _ => return Err(CatalogError::InvalidIndexRecord("invalid index key-type byte")),
    })
}

fn encode_tier_block(tier: &TierSpec, out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(&tier.mem_budget_bytes.to_le_bytes());
    out.extend_from_slice(&tier.disk_budget_bytes.to_le_bytes());
    // Permille ≤ 999 by `TierSpec::validate`.
    let permille =
        u16::try_from(tier.mutable_permille).expect("permille <= 999 by TierSpec::validate");
    out.extend_from_slice(&permille.to_le_bytes());
    out.extend_from_slice(&tier.maintain_slice_bytes.to_le_bytes());
    out.extend_from_slice(&tier.cold_read_qd.to_le_bytes());
    out.push(tier.compaction_dead_ratio_pct);
    out.extend_from_slice(&tier.compaction_slice_bytes.to_le_bytes());
    out.extend_from_slice(&tier.blob_threshold_bytes.to_le_bytes());
    out.push(match tier.tier_io_mode {
        TierIoMode::Buffered => 0,
        TierIoMode::Direct => 1,
    });
    out.extend_from_slice(&tier.tail_stall_timeout_ms.to_le_bytes());
    debug_assert_eq!(out[start..].len(), TIER_BLOCK_BYTES, "the D6 block size is the contract");
}

fn decode_tier_block(r: &mut Cursor<'_>, mode: NsMode) -> Result<TierSpec, CatalogError> {
    if mode != NsMode::Durable {
        return Err(CatalogError::InvalidTierConfig("tier config requires MODE durable"));
    }
    let mem_budget_bytes = r.u64_le()?;
    let disk_budget_bytes = r.u64_le()?;
    let mutable_permille = u32::from(r.u16_le()?);
    let maintain_slice_bytes = r.u64_le()?;
    let cold_read_qd = r.u16_le()?;
    let compaction_dead_ratio_pct = r.u8()?;
    let compaction_slice_bytes = r.u64_le()?;
    let blob_threshold_bytes = r.u32_le()?;
    let tier_io_mode = match r.u8()? {
        0 => TierIoMode::Buffered,
        1 => TierIoMode::Direct,
        _ => return Err(CatalogError::InvalidTierConfig("invalid tier io mode byte")),
    };
    let tail_stall_timeout_ms = r.u32_le()?;
    let tier = TierSpec {
        mem_budget_bytes,
        disk_budget_bytes,
        mutable_permille,
        maintain_slice_bytes,
        cold_read_qd,
        compaction_dead_ratio_pct,
        compaction_slice_bytes,
        blob_threshold_bytes,
        tier_io_mode,
        tail_stall_timeout_ms,
    };
    // The same range gauntlet the command parser runs (one vocabulary):
    // a persisted block that fails it is corrupt or foreign, fail-stop.
    tier.validate().map_err(CatalogError::InvalidTierConfig)?;
    Ok(tier)
}

fn mode_to_byte(mode: NsMode) -> u8 {
    match mode {
        NsMode::Memory => 0,
        NsMode::Durable => 1,
        NsMode::Topic => 2,
    }
}

fn mode_from_byte(b: u8) -> Result<NsMode, CatalogError> {
    Ok(match b {
        0 => NsMode::Memory,
        1 => NsMode::Durable,
        2 => NsMode::Topic,
        _ => return Err(CatalogError::InvalidMode(b)),
    })
}

/// Durable entries encode their resolved class (`None` → `everysec`, the
/// registry default); every other mode encodes 0 — one value, one encoding.
fn fsync_to_byte(spec: &NsSpec) -> u8 {
    if spec.mode != NsMode::Durable {
        return 0;
    }
    match spec.fsync {
        None | Some(FsyncClass::Everysec) => 1,
        Some(FsyncClass::Always) => 2,
    }
}

fn fsync_from_byte(b: u8, mode: NsMode) -> Result<Option<FsyncClass>, CatalogError> {
    let fsync = match b {
        0 => None,
        1 => Some(FsyncClass::Everysec),
        2 => Some(FsyncClass::Always),
        _ => return Err(CatalogError::InvalidFsync(b)),
    };
    // Encode resolves durable classes, so durable ⇒ fsync ≠ 0 here; a
    // non-durable entry carrying one violates the registry rules.
    if (mode == NsMode::Durable) != fsync.is_some() {
        return Err(CatalogError::InvalidFsync(b));
    }
    Ok(fsync)
}

/// Explicit `EvictionPolicy` ↔ byte map (0 = inherit, else discriminant + 1
/// in `evict.rs` declaration order). No transmutes — the match is the wire
/// contract and the compiler flags new variants.
fn policy_to_byte(policy: Option<EvictionPolicy>) -> u8 {
    match policy {
        None => 0,
        Some(EvictionPolicy::NoEviction) => 1,
        Some(EvictionPolicy::AllKeysLru) => 2,
        Some(EvictionPolicy::VolatileLru) => 3,
        Some(EvictionPolicy::AllKeysRandom) => 4,
        Some(EvictionPolicy::VolatileRandom) => 5,
        Some(EvictionPolicy::VolatileTtl) => 6,
        Some(EvictionPolicy::AllKeysLfu) => 7,
        Some(EvictionPolicy::VolatileLfu) => 8,
    }
}

fn policy_from_byte(b: u8, mode: NsMode) -> Result<Option<EvictionPolicy>, CatalogError> {
    let policy = match b {
        0 => None,
        1 => Some(EvictionPolicy::NoEviction),
        2 => Some(EvictionPolicy::AllKeysLru),
        3 => Some(EvictionPolicy::VolatileLru),
        4 => Some(EvictionPolicy::AllKeysRandom),
        5 => Some(EvictionPolicy::VolatileRandom),
        6 => Some(EvictionPolicy::VolatileTtl),
        7 => Some(EvictionPolicy::AllKeysLfu),
        8 => Some(EvictionPolicy::VolatileLfu),
        _ => return Err(CatalogError::InvalidPolicy(b)),
    };
    if mode == NsMode::Durable && policy.is_some() {
        return Err(CatalogError::InvalidPolicy(b));
    }
    Ok(policy)
}

/// Bounds-checked little-endian reads; every short read is `Truncated`.
struct Cursor<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn bytes(&mut self, len: usize) -> Result<&'a [u8], CatalogError> {
        let end = self.at.checked_add(len).ok_or(CatalogError::Truncated)?;
        let slice = self.buf.get(self.at..end).ok_or(CatalogError::Truncated)?;
        self.at = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, CatalogError> {
        Ok(self.bytes(1)?[0])
    }

    fn u16_le(&mut self) -> Result<u16, CatalogError> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().expect("length checked")))
    }

    fn u32_le(&mut self) -> Result<u32, CatalogError> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().expect("length checked")))
    }

    fn u64_le(&mut self) -> Result<u64, CatalogError> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().expect("length checked")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u32, name: &[u8], mode: NsMode) -> NsSpec {
        NsSpec {
            id: NsId(id),
            name: name.to_vec(),
            mode,
            fsync: None,
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: None,
        }
    }

    /// A v1 payload for the given entries — byte-for-byte the
    /// v0.3.0-alpha encoder's output (no tier byte), kept here so the
    /// upgrade path is pinned against real v1 bytes, not against this
    /// crate's current writer.
    fn encode_v1(cat: &NsCatalog) -> Vec<u8> {
        let mut out = vec![1u8];
        out.extend_from_slice(&cat.next_id.to_le_bytes());
        out.extend_from_slice(&(cat.entries.len() as u32).to_le_bytes());
        for e in &cat.entries {
            out.extend_from_slice(&e.id.0.to_le_bytes());
            out.push(mode_to_byte(e.mode));
            out.push(fsync_to_byte(e));
            out.push(policy_to_byte(e.policy));
            out.extend_from_slice(&e.maxmemory.unwrap_or(u64::MAX).to_le_bytes());
            out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&e.name);
        }
        out
    }

    /// A v2 payload past the writer's id rule: what a writer that broke it
    /// would emit, for the decoder's refusals.
    fn encode_ids_unchecked(cat: &NsCatalog) -> Vec<u8> {
        let mut out = vec![CATALOG_VERSION];
        out.extend_from_slice(&cat.next_id.to_le_bytes());
        out.extend_from_slice(&len_u32(cat.entries.len()).to_le_bytes());
        for e in &cat.entries {
            encode_entry(e, CATALOG_VERSION, &mut out);
        }
        out
    }

    /// The writer checks the id rule its decoder refuses by: an id the
    /// counter did not issue fails at the write, not at the next boot.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "the writer emits each id once, below the counter that issued it")]
    fn the_writer_refuses_an_id_the_counter_did_not_issue() {
        let ahead = vec![entry(17, b"ahead", NsMode::Memory)];
        let _ = NsCatalog { next_id: 17, entries: ahead, ..NsCatalog::empty() }.encode();
    }

    /// The section's size is what it encodes to, and a payload from its
    /// parts is the catalog's own.
    #[test]
    fn a_section_encodes_as_its_catalog_and_counts_its_bytes() {
        let tier = Some(TierSpec::for_budget(3 << 20));
        let tiered = NsSpec { tier, ..entry(17, b"tiered", NsMode::Durable) };
        for entries in [vec![], vec![entry(16, b"cache", NsMode::Memory), tiered]] {
            let section = NsExport::new(20, entries);
            let catalog = section.clone().with_index(IndexCatalog::default());
            let bytes = section.encode_with(&catalog.index, &[]);
            assert_eq!(bytes, catalog.encode());
            assert_eq!(bytes.len(), section.encoded_bytes() + 1, "the version byte aside");
            let dropped = NsCatalog { dropped: vec![18, 19], ..catalog };
            assert_eq!(section.encode_with(&dropped.index, &[18, 19]), dropped.encode());
        }
    }

    #[test]
    fn empty_catalog_round_trips() {
        let cat = NsCatalog {
            next_id: 16,
            entries: Vec::new(),
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        assert_eq!(NsCatalog::decode(&cat.encode()), Ok(cat));
    }

    #[test]
    fn namespace_name_limits_precede_the_u16_field_ceiling() {
        let cat = NsCatalog {
            next_id: 17,
            entries: vec![entry(16, &[b'a'; 128], NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        assert_eq!(NsCatalog::decode(&cat.encode()), Ok(cat.clone()));
        for length in [129, u16::MAX as usize] {
            let mut foreign = cat.clone();
            foreign.entries[0].name = vec![b'a'; length];
            assert_eq!(NsCatalog::decode(&encode_v1(&foreign)), Err(CatalogError::InvalidName));
        }
        assert_eq!(len_u16(u16::MAX as usize), u16::MAX);
        assert!(std::panic::catch_unwind(|| len_u16(u16::MAX as usize + 1)).is_err());
    }

    #[test]
    fn every_mode_fsync_policy_combination_round_trips() {
        let policies = [
            None,
            Some(EvictionPolicy::NoEviction),
            Some(EvictionPolicy::AllKeysLru),
            Some(EvictionPolicy::VolatileLru),
            Some(EvictionPolicy::AllKeysRandom),
            Some(EvictionPolicy::VolatileRandom),
            Some(EvictionPolicy::VolatileTtl),
            Some(EvictionPolicy::AllKeysLfu),
            Some(EvictionPolicy::VolatileLfu),
        ];
        let mut entries = Vec::new();
        let mut id = FIRST_NAMED_NS_ID;
        // Memory: every policy value, alternating budget inherit/explicit.
        for (i, policy) in policies.iter().enumerate() {
            let mut e = entry(id, format!("mem-{i}").as_bytes(), NsMode::Memory);
            e.policy = *policy;
            e.maxmemory = if i % 2 == 0 { None } else { Some(1 << (20 + i)) };
            entries.push(e);
            id += 1;
        }
        // Durable: both classes (no policy — ADR-0015 D5).
        for (i, fsync) in [FsyncClass::Everysec, FsyncClass::Always].into_iter().enumerate() {
            let mut e = entry(id, format!("dur-{i}").as_bytes(), NsMode::Durable);
            e.fsync = Some(fsync);
            entries.push(e);
            id += 1;
        }
        // Topic: format-valid (mode byte 2); the registry rejects it at
        // seed time until M5.
        entries.push(entry(id, b"topic-0", NsMode::Topic));
        let cat = NsCatalog {
            next_id: id + 1,
            entries,
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        assert_eq!(NsCatalog::decode(&cat.encode()), Ok(cat));
    }

    #[test]
    fn durable_fsync_none_encodes_as_resolved_everysec() {
        let cat = NsCatalog {
            next_id: 17,
            entries: vec![entry(16, b"ledger", NsMode::Durable)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let decoded = NsCatalog::decode(&cat.encode()).expect("decode");
        assert_eq!(decoded.entries[0].fsync, Some(FsyncClass::Everysec));
    }

    #[test]
    fn truncation_at_every_prefix_length_errors() {
        let mut e = entry(16, b"ledger", NsMode::Durable);
        e.fsync = Some(FsyncClass::Always);
        let cat = NsCatalog {
            next_id: 18,
            entries: vec![e, entry(17, b"cache", NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let buf = cat.encode();
        assert_eq!(NsCatalog::decode(&buf).as_ref(), Ok(&cat), "the whole payload decodes");
        for cut in 0..buf.len() {
            assert!(NsCatalog::decode(&buf[..cut]).is_err(), "cut at {cut} must not decode");
        }
    }

    #[test]
    fn bad_version_errors() {
        let cat = NsCatalog {
            next_id: 16,
            entries: Vec::new(),
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let mut buf = cat.encode();
        buf[0] = 6;
        assert_eq!(NsCatalog::decode(&buf), Err(CatalogError::UnknownVersion(6)));
        // v3 with no index section is short, not unknown (M4.5-S03);
        // v4 and v5 with neither section likewise (ADR-0100 D1, ADR-0244 D5).
        for version in [3, 4, 5] {
            buf[0] = version;
            assert_eq!(NsCatalog::decode(&buf), Err(CatalogError::Truncated), "v{version}");
        }
    }

    /// M4-S19 (ADR-0062 D6): a tiered entry round-trips its whole tier
    /// block — every field off its default so a swapped pair would show.
    #[test]
    fn tiered_entry_round_trips_every_field() {
        use crate::ns::TierSpec;
        let tier = TierSpec {
            mem_budget_bytes: 96 << 20,
            disk_budget_bytes: 5 << 30,
            mutable_permille: 300,
            maintain_slice_bytes: 2 << 20,
            cold_read_qd: 128,
            compaction_dead_ratio_pct: 60,
            compaction_slice_bytes: 512 << 10,
            blob_threshold_bytes: 8 << 20,
            tier_io_mode: TierIoMode::Buffered,
            tail_stall_timeout_ms: 2_500,
        };
        let mut e = entry(16, b"tiered", NsMode::Durable);
        e.fsync = Some(FsyncClass::Always);
        e.tier = Some(tier);
        let cat = NsCatalog {
            next_id: 18,
            entries: vec![e, entry(17, b"plain", NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let decoded = NsCatalog::decode(&cat.encode()).expect("decode");
        assert_eq!(decoded, cat);
        assert_eq!(decoded.entries[0].tier, Some(tier));
        assert_eq!(decoded.entries[1].tier, None);
    }

    /// The v0.3.0-alpha upgrade path: a v1 payload (no tier byte)
    /// decodes forever, every entry tier-absent.
    #[test]
    fn v1_payloads_decode_with_tier_absent() {
        let mut e = entry(16, b"ledger", NsMode::Durable);
        e.fsync = Some(FsyncClass::Everysec);
        let cat = NsCatalog {
            next_id: 18,
            entries: vec![e, entry(17, b"cache", NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let decoded = NsCatalog::decode(&encode_v1(&cat)).expect("v1 decodes");
        assert_eq!(decoded, cat, "v1 is v2 with every entry tier-absent");
    }

    /// The v2 strictness discipline extends over the tier block:
    /// truncation at every prefix of a tiered entry errors, and the
    /// invalid tier bytes are typed.
    #[test]
    fn tier_block_truncation_and_invalid_bytes_error() {
        use crate::ns::TierSpec;
        let mut e = entry(16, b"tiered", NsMode::Durable);
        e.fsync = Some(FsyncClass::Everysec);
        e.tier = Some(TierSpec::for_budget(64 << 20));
        let cat = NsCatalog {
            next_id: 17,
            entries: vec![e],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let buf = cat.encode();
        for cut in 0..buf.len() {
            assert!(NsCatalog::decode(&buf[..cut]).is_err(), "cut at {cut} must not decode");
        }
        // Entry layout after the 9-byte header: id(4) mode(1) fsync(1)
        // policy(1) maxmemory(8) tier(1) block(46) …
        let tier_at = 9 + 15;
        let mut bad = buf.clone();
        bad[tier_at] = 2;
        assert_eq!(NsCatalog::decode(&bad), Err(CatalogError::InvalidTierByte(2)));
        // Dead-ratio byte sits at block offset 8+8+2+8+2 = 28: the D2
        // clamp holds at decode too (the S16 canary trigger is
        // unrepresentable through persistence, not just through parse).
        let mut bad = buf.clone();
        bad[tier_at + 1 + 28] = 10;
        assert!(matches!(NsCatalog::decode(&bad), Err(CatalogError::InvalidTierConfig(_))));
        // io-mode byte at block offset 8+8+2+8+2+1+8+4 = 41.
        let mut bad = buf;
        bad[tier_at + 1 + 41] = 9;
        assert!(matches!(NsCatalog::decode(&bad), Err(CatalogError::InvalidTierConfig(_))));
    }

    /// Tier on a non-durable entry is a cross-field violation at decode
    /// (the D1 rule holds against hand-crafted bytes, not just the
    /// registry).
    #[test]
    fn tier_on_non_durable_entry_is_rejected() {
        use crate::ns::TierSpec;
        let mut e = entry(16, b"tiered", NsMode::Durable);
        e.fsync = Some(FsyncClass::Everysec);
        e.tier = Some(TierSpec::for_budget(64 << 20));
        let cat = NsCatalog {
            next_id: 17,
            entries: vec![e],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let mut buf = cat.encode();
        // Flip the mode byte to memory; zero the fsync byte to keep the
        // fsync cross-rule satisfied — the tier rule must fire.
        buf[9 + 4] = 0;
        buf[9 + 5] = 0;
        assert_eq!(
            NsCatalog::decode(&buf),
            Err(CatalogError::InvalidTierConfig("tier config requires MODE durable"))
        );
    }

    #[test]
    fn duplicate_ids_are_rejected() {
        let cat = NsCatalog {
            next_id: 18,
            entries: vec![entry(16, b"one", NsMode::Memory), entry(16, b"two", NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let refused = NsCatalog::decode(&encode_ids_unchecked(&cat));
        assert_eq!(refused, Err(CatalogError::DuplicateId(16)));
    }

    /// Boot's counter check (ADR-0148 D4): a live id at or above `next_id`
    /// is one the counter would issue again, so the catalog is refused; the
    /// last issuable id under a spent counter decodes.
    #[test]
    fn an_entry_id_at_or_above_the_counter_is_refused() {
        for (next_id, id) in [(16, 16), (17, 20), (u32::MAX, u32::MAX)] {
            let cat = NsCatalog {
                next_id,
                entries: vec![entry(id, b"ahead", NsMode::Memory)],
                index: IndexCatalog::default(),
                dropped: Vec::new(),
            };
            let refused = CatalogError::IdNotIssued { id, next_id };
            let decoded = NsCatalog::decode(&encode_ids_unchecked(&cat));
            assert_eq!(decoded, Err(refused), "id {id}, next {next_id}");
        }
        let last = NsCatalog {
            next_id: u32::MAX,
            entries: vec![entry(u32::MAX - 1, b"last", NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        assert_eq!(NsCatalog::decode(&last.encode()), Ok(last));
    }

    #[test]
    fn reserved_ids_are_rejected() {
        let cat = NsCatalog {
            next_id: 16,
            entries: vec![entry(3, b"sneaky", NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        assert_eq!(NsCatalog::decode(&cat.encode()), Err(CatalogError::ReservedId(3)));
    }

    /// M4-S27 (ADR-0068 D1): a tiered entry carrying `MAXMEMORY` is
    /// refused by the decoder like it is by the parser — the registry can
    /// never hold it, so bytes claiming it are corrupt or foreign.
    #[test]
    fn tiered_entry_with_maxmemory_is_rejected() {
        let bad = NsSpec {
            maxmemory: Some(1 << 20),
            fsync: Some(FsyncClass::Everysec),
            tier: Some(TierSpec::for_budget(64 << 20)),
            ..entry(16, b"hot", NsMode::Durable)
        };
        let cat = NsCatalog {
            next_id: 17,
            entries: vec![bad],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        assert_eq!(NsCatalog::decode(&cat.encode()), Err(CatalogError::TierOwnsBudget(16)));
    }

    #[test]
    fn invalid_bytes_are_typed_errors() {
        let cat = NsCatalog {
            next_id: 17,
            entries: vec![entry(16, b"cache", NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let buf = cat.encode();
        // Entry layout after the 9-byte header: id(4) mode(1) fsync(1)
        // policy(1) maxmemory(8) name_len(2) name.
        let (mode_at, fsync_at, policy_at) = (13, 14, 15);
        let mut bad = buf.clone();
        bad[mode_at] = 3;
        assert_eq!(NsCatalog::decode(&bad), Err(CatalogError::InvalidMode(3)));
        let mut bad = buf.clone();
        bad[fsync_at] = 9;
        assert_eq!(NsCatalog::decode(&bad), Err(CatalogError::InvalidFsync(9)));
        let mut bad = buf.clone();
        bad[fsync_at] = 1; // everysec on a memory entry
        assert_eq!(NsCatalog::decode(&bad), Err(CatalogError::InvalidFsync(1)));
        let mut bad = buf.clone();
        bad[policy_at] = 9;
        assert_eq!(NsCatalog::decode(&bad), Err(CatalogError::InvalidPolicy(9)));
        // Durable entry rules: fsync = none and policy ≠ inherit both fail.
        let mut bad = buf.clone();
        bad[mode_at] = 1; // durable, fsync byte still 0
        assert_eq!(NsCatalog::decode(&bad), Err(CatalogError::InvalidFsync(0)));
        let mut bad = buf;
        bad[mode_at] = 1;
        bad[fsync_at] = 2;
        bad[policy_at] = 1;
        assert_eq!(NsCatalog::decode(&bad), Err(CatalogError::InvalidPolicy(1)));
    }

    #[test]
    fn invalid_names_are_rejected() {
        let cat = NsCatalog {
            next_id: 17,
            entries: vec![entry(16, b"ok", NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let mut buf = cat.encode();
        let space_at = buf.len() - 2;
        buf[space_at] = b' ';
        assert_eq!(NsCatalog::decode(&buf), Err(CatalogError::InvalidName));
        // Default-name collisions are registry rules and rejected here too.
        let dflt = NsCatalog {
            next_id: 17,
            entries: vec![entry(16, b"db0", NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        assert_eq!(NsCatalog::decode(&dflt.encode()), Err(CatalogError::InvalidName));
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let cat = NsCatalog {
            next_id: 16,
            entries: Vec::new(),
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let mut buf = cat.encode();
        buf.push(0);
        assert_eq!(NsCatalog::decode(&buf), Err(CatalogError::TrailingBytes));
    }

    // ---- M4.5-S03 (ADR-0216 D11): the v3 index section ----

    /// Compiled program bytes for index-record tests (the gauntlet needs
    /// real M3 bytecode, so this block is doc-build scoped like the
    /// feature itself — a slim build refuses index-bearing catalogs
    /// before any record decodes).
    #[cfg(feature = "doc")]
    mod index_section {
        use super::*;
        use crate::index_registry::{FIRST_INDEX_GENERATION, FIRST_INDEX_ID};
        use crate::ns::TierSpec;

        fn program(text: &str) -> Vec<u8> {
            inf_doc::path::compile(text.as_bytes()).expect("valid path").as_bytes().to_vec()
        }

        fn idx(
            id: u32,
            ns: u32,
            name: &[u8],
            state: IndexState,
            key_type: IndexKeyType,
        ) -> IndexSpec {
            IndexSpec {
                id: IndexId(id),
                generation: u64::from(id) * 3,
                ns: NsId(ns),
                name: name.to_vec(),
                program: program("$.price"),
                key_type,
                state,
            }
        }

        /// A v3 payload past the writer's index rules: what a writer that
        /// broke them would emit, for the decoder's refusals.
        fn encode_index_unchecked(cat: &NsCatalog) -> Vec<u8> {
            let mut out = vec![CATALOG_VERSION_V3];
            out.extend_from_slice(&cat.next_id.to_le_bytes());
            out.extend_from_slice(&len_u32(cat.entries.len()).to_le_bytes());
            for e in &cat.entries {
                encode_entry(e, CATALOG_VERSION_V3, &mut out);
            }
            encode_index_section_unchecked(&cat.index, &mut out);
            out
        }

        /// The writer checks each index rule its decoder refuses by but the
        /// namespace rule (the catalog writer's, before its swap): a counter
        /// below its floor, a count above the node cap, a reserved id or
        /// generation, an empty, oversized or fenced-out program, a bad name,
        /// a record at or above a counter, a twin id and a twin name each fail
        /// at the write, not at the next boot. Each row's payload is the
        /// decoder's refusal, so the two sides read one rule.
        #[test]
        #[cfg(debug_assertions)]
        fn the_writer_refuses_index_sections_its_decoder_refuses() {
            const COUNTERS: &str = "the writer's index counters sit at or above their floors";
            const COUNT: &str = "the writer's index count sits within the node cap, in a doc build";
            const RECORD: &str = "the writer emits index records its decoder accepts";
            const IDENTITY: &str =
                "the writer emits each index once, below the counters that issued it";
            let ok = idx(1, 16, b"by-price", IndexState::Ready, IndexKeyType::F64);
            let with = |edit: fn(&mut IndexSpec)| {
                let mut record = ok.clone();
                edit(&mut record);
                vec![record]
            };
            let over_cap = (1..=INDEXES_PER_NODE_MAX + 1)
                .map(|n| {
                    let id = u32::try_from(n).expect("an id below the cap's width");
                    let name = format!("by-{n}");
                    idx(id, 16, name.as_bytes(), IndexState::Ready, IndexKeyType::F64)
                })
                .collect();
            let section = |next_id: u32, next_generation: u64, entries: Vec<IndexSpec>| NsCatalog {
                next_id: 17,
                entries: vec![entry(16, b"docs", NsMode::Memory)],
                index: IndexCatalog { next_id, next_generation, entries },
                dropped: Vec::new(),
            };
            let twin_id = IndexSpec { name: b"other".to_vec(), ..ok.clone() };
            let twin_name = IndexSpec { id: IndexId(2), generation: 6, ..ok.clone() };
            let oversized = |r: &mut IndexSpec| {
                r.program = program(&format!("$.{}", "a".repeat(INDEX_PROGRAM_MAX - 5)));
            };
            let rows = [
                ("id counter at zero", section(0, 9, Vec::new()), COUNTERS),
                ("generation counter at zero", section(9, 0, Vec::new()), COUNTERS),
                ("count above the cap", section(100, 1_000, over_cap), COUNT),
                ("reserved id", section(9, 9, with(|r| r.id = IndexId(0))), RECORD),
                ("reserved generation", section(9, 9, with(|r| r.generation = 0)), RECORD),
                ("empty program", section(9, 9, with(|r| r.program.clear())), RECORD),
                ("program above its bound", section(9, 9, with(oversized)), RECORD),
                ("fenced program", section(9, 9, with(|r| r.program = program("$..a"))), RECORD),
                ("invalid name", section(9, 9, with(|r| r.name = b"a b".to_vec())), RECORD),
                ("id at its counter", section(1, 9, vec![ok.clone()]), IDENTITY),
                ("generation at its counter", section(9, 3, vec![ok.clone()]), IDENTITY),
                ("twin id", section(9, 9, vec![ok.clone(), twin_id]), IDENTITY),
                ("twin name", section(9, 9, vec![ok.clone(), twin_name]), IDENTITY),
            ];
            for (row, cat, expected) in rows {
                assert!(NsCatalog::decode(&encode_index_unchecked(&cat)).is_err(), "{row}");
                let panic = std::panic::catch_unwind(|| cat.encode()).expect_err(row);
                let text = panic
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                assert_eq!(text, expected, "{row}");
            }
            let _ = section(9, 9, vec![ok]).encode();
        }

        #[test]
        fn index_program_limit_round_trips_at_equality_and_refuses_above() {
            let mut spec = idx(1, 0, &[b'n'; 128], IndexState::Ready, IndexKeyType::Utf8);
            spec.program = program(&format!("$.{}", "a".repeat(INDEX_PROGRAM_MAX - 6)));
            assert_eq!(spec.program.len(), INDEX_PROGRAM_MAX);
            let mut cat = NsCatalog {
                next_id: 16,
                entries: Vec::new(),
                dropped: Vec::new(),
                index: IndexCatalog { next_id: 2, next_generation: 4, entries: vec![spec] },
            };
            assert_eq!(NsCatalog::decode(&cat.encode()), Ok(cat.clone()));
            cat.index.entries[0].program =
                program(&format!("$.{}", "a".repeat(INDEX_PROGRAM_MAX - 5)));
            assert_eq!(cat.index.entries[0].program.len(), INDEX_PROGRAM_MAX + 1);
            assert_eq!(
                NsCatalog::decode(&encode_index_unchecked(&cat)),
                Err(CatalogError::InvalidIndexRecord("path program length out of range"))
            );
        }

        /// Every state × key-type combination round-trips, targets on a
        /// named namespace and a default db both included.
        #[test]
        fn v3_round_trips_every_state_and_type() {
            let states = [
                IndexState::Declared,
                IndexState::Backfilling,
                IndexState::Ready,
                IndexState::Dropping,
            ];
            let types =
                [IndexKeyType::Utf8, IndexKeyType::I64, IndexKeyType::F64, IndexKeyType::Bool];
            let mut entries = Vec::new();
            for (i, (state, key_type)) in states.into_iter().zip(types).enumerate() {
                let ns = if i % 2 == 0 { 16 } else { 0 }; // named + default db
                let name = format!("by-{i}");
                entries.push(idx(i as u32 + 1, ns, name.as_bytes(), state, key_type));
            }
            let cat = NsCatalog {
                next_id: 17,
                entries: vec![entry(16, b"docs", NsMode::Memory)],
                index: IndexCatalog { next_id: 10, next_generation: 100, entries },
                dropped: Vec::new(),
            };
            let buf = cat.encode();
            assert_eq!(buf[0], 3, "index-bearing catalogs are v3");
            assert_eq!(NsCatalog::decode(&buf), Ok(cat));
        }

        /// The degenerate case is absence (ADR-0216 D11.2): a pristine
        /// index catalog encodes byte-identically to the pre-index v2
        /// writer — never-indexed nodes are downgrade-unaffected.
        #[test]
        fn pristine_index_catalog_stays_v2_byte_identical() {
            let mut e = entry(16, b"ledger", NsMode::Durable);
            e.fsync = Some(FsyncClass::Always);
            let cat = NsCatalog {
                next_id: 18,
                entries: vec![e.clone(), entry(17, b"cache", NsMode::Memory)],
                index: IndexCatalog::default(),
                dropped: Vec::new(),
            };
            let buf = cat.encode();
            assert_eq!(buf[0], 2);
            // The v0.4.0 v2 writer, reproduced field-for-field.
            let mut reference = vec![2u8];
            reference.extend_from_slice(&cat.next_id.to_le_bytes());
            reference.extend_from_slice(&(cat.entries.len() as u32).to_le_bytes());
            for e in &cat.entries {
                reference.extend_from_slice(&e.id.0.to_le_bytes());
                reference.push(mode_to_byte(e.mode));
                reference.push(fsync_to_byte(e));
                reference.push(policy_to_byte(e.policy));
                reference.extend_from_slice(&e.maxmemory.unwrap_or(u64::MAX).to_le_bytes());
                reference.push(0); // tier absent
                reference.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
                reference.extend_from_slice(&e.name);
            }
            assert_eq!(buf, reference, "pristine encode is the v2 writer verbatim");
        }

        /// Moved counters alone force v3 (a created-then-dropped index
        /// must not reset its id space at the next boot).
        #[test]
        fn moved_counters_ride_v3_with_zero_entries() {
            let cat = NsCatalog {
                next_id: 16,
                entries: Vec::new(),
                index: IndexCatalog { next_id: 5, next_generation: 9, entries: Vec::new() },
                dropped: Vec::new(),
            };
            let buf = cat.encode();
            assert_eq!(buf[0], 3);
            let decoded = NsCatalog::decode(&buf).expect("decode");
            assert_eq!(decoded.index.next_id, 5);
            assert_eq!(decoded.index.next_generation, 9);
            assert!(decoded.index.entries.is_empty());
        }

        #[test]
        fn v3_truncation_at_every_prefix_errors() {
            let cat = NsCatalog {
                next_id: 17,
                entries: vec![entry(16, b"docs", NsMode::Memory)],
                index: IndexCatalog {
                    next_id: 2,
                    next_generation: 4,
                    entries: vec![idx(1, 16, b"by-price", IndexState::Ready, IndexKeyType::F64)],
                },
                dropped: Vec::new(),
            };
            let buf = cat.encode();
            for cut in 0..buf.len() {
                assert!(NsCatalog::decode(&buf[..cut]).is_err(), "cut at {cut} must not decode");
            }
        }

        /// v1 and v2 payloads decode index-absent forever.
        #[test]
        fn v1_and_v2_decode_index_pristine() {
            let cat = NsCatalog {
                next_id: 17,
                entries: vec![entry(16, b"cache", NsMode::Memory)],
                index: IndexCatalog::default(),
                dropped: Vec::new(),
            };
            let decoded = NsCatalog::decode(&cat.encode()).expect("v2 decodes");
            assert!(decoded.index.is_pristine());
            let decoded = NsCatalog::decode(&encode_v1(&cat)).expect("v1 decodes");
            assert!(decoded.index.is_pristine());
        }

        /// Cross-field rules: unknown named namespace, tiered target,
        /// duplicate id, duplicate (ns, name), counter regression, and a
        /// fenced-out program are each their own typed refusal.
        #[test]
        fn cross_field_rules_refuse_typed() {
            let base = |index: IndexCatalog| NsCatalog {
                next_id: 18,
                entries: vec![entry(16, b"docs", NsMode::Memory), {
                    let mut t = entry(17, b"cold", NsMode::Durable);
                    t.fsync = Some(FsyncClass::Everysec);
                    t.tier = Some(TierSpec::for_budget(64 << 20));
                    t
                }],
                index,
                dropped: Vec::new(),
            };
            let with = |entries: Vec<IndexSpec>| IndexCatalog {
                next_id: 100,
                next_generation: 100,
                entries,
            };
            let ok = idx(1, 16, b"by-price", IndexState::Ready, IndexKeyType::F64);
            NsCatalog::decode(&base(with(vec![ok.clone()])).encode()).expect("baseline decodes");
            // Unknown named namespace.
            let unknown = IndexSpec { ns: NsId(99), ..ok.clone() };
            assert_eq!(
                NsCatalog::decode(&base(with(vec![unknown])).encode()),
                Err(CatalogError::IndexUnknownNamespace(99))
            );
            // Tiered target (ADR-0072 D8a).
            let tiered = IndexSpec { ns: NsId(17), ..ok.clone() };
            assert_eq!(
                NsCatalog::decode(&base(with(vec![tiered])).encode()),
                Err(CatalogError::IndexOnTieredNamespace(17))
            );
            // Duplicate id / duplicate (ns, name).
            let twin_id = IndexSpec { name: b"other".to_vec(), ..ok.clone() };
            assert_eq!(
                NsCatalog::decode(&encode_index_unchecked(&base(with(vec![ok.clone(), twin_id])))),
                Err(CatalogError::DuplicateIndexId(1))
            );
            let twin_name = IndexSpec { id: IndexId(2), ..ok.clone() };
            let twins = base(with(vec![ok.clone(), twin_name]));
            assert_eq!(
                NsCatalog::decode(&encode_index_unchecked(&twins)),
                Err(CatalogError::InvalidIndexRecord("duplicate index name in namespace"))
            );
            // Counter regression: a record at/above its allocator.
            let regressed =
                IndexCatalog { next_id: 1, next_generation: 100, entries: vec![ok.clone()] };
            assert_eq!(
                NsCatalog::decode(&encode_index_unchecked(&base(regressed))),
                Err(CatalogError::InvalidIndexRecord("counter regressed below a record"))
            );
            // A fenced-out program (the shared gauntlet at the trust
            // boundary): recursive descent can never have registered.
            let fenced = IndexSpec { program: program("$..a"), ..ok };
            assert!(matches!(
                NsCatalog::decode(&encode_index_unchecked(&base(with(vec![fenced])))),
                Err(CatalogError::InvalidIndexRecord(_))
            ));
        }

        /// Byte-level mutations: state, key type, and encoding version
        /// each refuse typed at their exact offset.
        #[test]
        fn invalid_index_bytes_are_typed_errors() {
            let cat = NsCatalog {
                next_id: 17,
                entries: vec![entry(16, b"docs", NsMode::Memory)],
                index: IndexCatalog {
                    next_id: 2,
                    next_generation: 4,
                    entries: vec![idx(1, 16, b"by-price", IndexState::Ready, IndexKeyType::F64)],
                },
                dropped: Vec::new(),
            };
            let buf = cat.encode();
            // Section layout after the 9-byte header + one memory entry
            // (id 4 · mode 1 · fsync 1 · policy 1 · maxmemory 8 · tier 1
            // · name_len 2 · name 4 = 22 bytes): next_index_id(4)
            // next_generation(8) count(4), then the record: id(4)
            // generation(8) ns(4) state(1) key_type(1)
            // encoding_version(2) ...
            let section_at = 9 + 22;
            let record_at = section_at + 16;
            let (state_at, type_at, encver_at) = (record_at + 16, record_at + 17, record_at + 18);
            let mut bad = buf.clone();
            bad[state_at] = 9;
            assert_eq!(
                NsCatalog::decode(&bad),
                Err(CatalogError::InvalidIndexRecord("invalid index state byte"))
            );
            let mut bad = buf.clone();
            bad[type_at] = 7;
            assert_eq!(
                NsCatalog::decode(&bad),
                Err(CatalogError::InvalidIndexRecord("invalid index key-type byte"))
            );
            let mut bad = buf;
            bad[encver_at] = 2;
            assert_eq!(NsCatalog::decode(&bad), Err(CatalogError::UnknownIndexEncodingVersion(2)));
        }

        /// Reserved id/generation zero, the counter floors and the node cap
        /// refuse typed.
        #[test]
        fn reserved_values_and_cap_refuse_typed() {
            let ok = idx(1, 16, b"by-price", IndexState::Ready, IndexKeyType::F64);
            let base = |index: IndexCatalog| NsCatalog {
                next_id: 17,
                entries: vec![entry(16, b"docs", NsMode::Memory)],
                index,
                dropped: Vec::new(),
            };
            let section = |entries| IndexCatalog { next_id: 100, next_generation: 1_000, entries };
            let zero_id = IndexSpec { id: IndexId(0), ..ok.clone() };
            assert_eq!(
                NsCatalog::decode(&encode_index_unchecked(&base(section(vec![zero_id])))),
                Err(CatalogError::InvalidIndexRecord("reserved index id 0"))
            );
            let zero_generation = IndexSpec { generation: 0, ..ok };
            assert_eq!(
                NsCatalog::decode(&encode_index_unchecked(&base(section(vec![zero_generation])))),
                Err(CatalogError::InvalidIndexRecord("reserved generation 0"))
            );
            // The node cap, at equality and one above it.
            let records = |count: usize| {
                (1..=count)
                    .map(|n| {
                        let id = u32::try_from(n).expect("an id below the cap's width");
                        let name = format!("by-{n}");
                        idx(id, 16, name.as_bytes(), IndexState::Ready, IndexKeyType::F64)
                    })
                    .collect()
            };
            let at_cap = base(section(records(INDEXES_PER_NODE_MAX)));
            assert_eq!(NsCatalog::decode(&at_cap.encode()), Ok(at_cap));
            assert_eq!(
                NsCatalog::decode(&encode_index_unchecked(&base(section(records(
                    INDEXES_PER_NODE_MAX + 1
                ))))),
                Err(CatalogError::InvalidIndexRecord("index count above the node cap"))
            );
            // Counter floors.
            let floor = base(IndexCatalog {
                next_id: 0,
                next_generation: FIRST_INDEX_GENERATION,
                entries: Vec::new(),
            });
            assert_eq!(
                NsCatalog::decode(&encode_index_unchecked(&floor)),
                Err(CatalogError::InvalidIndexRecord("counter below its floor"))
            );
            let _ = FIRST_INDEX_ID; // floor constant referenced by the rule above
        }

        /// The namespaces every pinned payload holds: a memory entry with its
        /// pressure knobs, a durable one and a tiered one.
        fn pinned_entries() -> Vec<NsSpec> {
            let mut cache = entry(16, b"cache", NsMode::Memory);
            cache.policy = Some(EvictionPolicy::AllKeysLru);
            cache.maxmemory = Some(1 << 20);
            let mut ledger = entry(17, b"ledger", NsMode::Durable);
            ledger.fsync = Some(FsyncClass::Always);
            let mut cold = entry(18, b"cold", NsMode::Durable);
            cold.fsync = Some(FsyncClass::Everysec);
            cold.tier = Some(TierSpec {
                mem_budget_bytes: 96 << 20,
                disk_budget_bytes: 5 << 30,
                mutable_permille: 300,
                maintain_slice_bytes: 2 << 20,
                cold_read_qd: 128,
                compaction_dead_ratio_pct: 60,
                compaction_slice_bytes: 512 << 10,
                blob_threshold_bytes: 8 << 20,
                tier_io_mode: TierIoMode::Buffered,
                tail_stall_timeout_ms: 2_500,
            });
            vec![cache, ledger, cold]
        }

        /// A v2, a v3 and a v4 catalog, each with the bytes the writer of a
        /// catalog that sets no path entry limit emits for it, pinned.
        fn pinned_catalogs() -> [(NsCatalog, &'static str); 3] {
            let ready = idx(3, 17, b"by-price", IndexState::Ready, IndexKeyType::F64);
            let used = IndexCatalog { next_id: 4, next_generation: 10, entries: vec![ready] };
            let catalog = |index: IndexCatalog, dropped: Vec<u32>| NsCatalog {
                next_id: 21,
                entries: pinned_entries(),
                index,
                dropped,
            };
            [
                (catalog(IndexCatalog::default(), Vec::new()), PINNED_V2),
                (catalog(used.clone(), Vec::new()), PINNED_V3),
                (catalog(used, vec![19, 20]), PINNED_V4),
            ]
        }

        const PINNED_V2: &str = concat!(
            "021500000003000000100000000000020000100000000000000500636163686511000000",
            "010200ffffffffffffffff0006006c656467657212000000010100ffffffffffffffff01",
            "000000060000000000000040010000002c01000020000000000080003c00000800000000",
            "000000800000c40900000400636f6c64",
        );
        const PINNED_V3: &str = concat!(
            "031500000003000000100000000000020000100000000000000500636163686511000000",
            "010200ffffffffffffffff0006006c656467657212000000010100ffffffffffffffff01",
            "000000060000000000000040010000002c01000020000000000080003c00000800000000",
            "000000800000c40900000400636f6c64040000000a000000000000000100000003000000",
            "090000000000000011000000020201000a0001000102057072696365080062792d707269",
            "6365",
        );
        const PINNED_V4: &str = concat!(
            "041500000003000000100000000000020000100000000000000500636163686511000000",
            "010200ffffffffffffffff0006006c656467657212000000010100ffffffffffffffff01",
            "000000060000000000000040010000002c01000020000000000080003c00000800000000",
            "000000800000c40900000400636f6c64040000000a000000000000000100000003000000",
            "090000000000000011000000020201000a0001000102057072696365080062792d707269",
            "6365020000001300000014000000",
        );

        fn hex(bytes: &[u8]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect()
        }

        fn unhex(text: &str) -> Vec<u8> {
            let digit = |c: u8| (c as char).to_digit(16).expect("a hex digit") as u8;
            text.as_bytes().chunks(2).map(|pair| digit(pair[0]) << 4 | digit(pair[1])).collect()
        }

        /// ADR-0244 D5: a catalog that sets no path entry limit is written
        /// byte for byte as before the limit existed. Each pinned payload
        /// decodes to its catalog and encodes back to its own bytes.
        #[test]
        fn catalogs_without_a_path_limit_keep_their_pinned_bytes() {
            for (catalog, pinned) in pinned_catalogs() {
                let written = hex(&catalog.encode());
                assert_eq!(written, pinned, "the writer's bytes for {:?}", catalog.dropped);
                let bytes = unhex(pinned);
                let decoded = NsCatalog::decode(&bytes).expect("a pinned payload decodes");
                assert_eq!(decoded, catalog);
                assert_eq!(decoded.encode(), bytes, "re-encoded byte for byte");
            }
        }
    }

    #[test]
    fn maxmemory_sentinel_is_inherit() {
        let mut e = entry(16, b"cap", NsMode::Memory);
        e.maxmemory = Some(4096);
        let cat = NsCatalog {
            next_id: 17,
            entries: vec![e],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let decoded = NsCatalog::decode(&cat.encode()).expect("decode");
        assert_eq!(decoded.entries[0].maxmemory, Some(4096));
        let mut e = entry(16, b"cap", NsMode::Memory);
        e.maxmemory = None;
        let cat = NsCatalog {
            next_id: 17,
            entries: vec![e],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let decoded = NsCatalog::decode(&cat.encode()).expect("decode");
        assert_eq!(decoded.entries[0].maxmemory, None);
    }
    // ---- ADR-0100 D1: the v4 drop-tombstone section ----

    #[test]
    fn dropped_tombstones_round_trip_as_v4_with_a_pristine_index() {
        let cat = NsCatalog {
            next_id: 20,
            entries: vec![entry(17, b"live", NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped: vec![16, 18, 19],
        };
        let buf = cat.encode();
        assert_eq!(buf[0], CATALOG_VERSION_V4, "a live tombstone pivots the writer to v4");
        assert_eq!(NsCatalog::decode(&buf), Ok(cat));
    }

    #[test]
    fn an_empty_tombstone_set_keeps_the_v2_or_v3_bytes() {
        let mut cat = NsCatalog {
            next_id: 17,
            entries: vec![entry(16, b"live", NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        assert_eq!(cat.encode()[0], CATALOG_VERSION, "pristine, tombstone-free: v2");
        cat.index.next_id = FIRST_INDEX_ID + 1;
        assert_eq!(cat.encode()[0], CATALOG_VERSION_V3, "used index, tombstone-free: v3");
        assert_eq!(NsCatalog::decode(&cat.encode()), Ok(cat));
    }

    #[test]
    fn every_tombstone_rule_is_typed() {
        let base = |dropped: Vec<u32>| NsCatalog {
            next_id: 19,
            entries: vec![entry(17, b"live", NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped,
        };
        // Encode the section by hand so the writer's debug assert does
        // not short-circuit the decoder's verdict.
        let raw = |dropped: &[u32]| {
            let mut buf = base(Vec::new()).encode();
            assert_eq!(buf[0], CATALOG_VERSION);
            buf[0] = CATALOG_VERSION_V4;
            encode_index_section(&IndexCatalog::default(), &mut buf);
            buf.extend_from_slice(&(dropped.len() as u32).to_le_bytes());
            for id in dropped {
                buf.extend_from_slice(&id.to_le_bytes());
            }
            buf
        };
        assert_eq!(NsCatalog::decode(&raw(&[16, 18])), Ok(base(vec![16, 18])));
        assert_eq!(NsCatalog::decode(&raw(&[15])), Err(CatalogError::InvalidDroppedId(15)));
        assert_eq!(NsCatalog::decode(&raw(&[18, 16])), Err(CatalogError::InvalidDroppedId(16)));
        assert_eq!(NsCatalog::decode(&raw(&[16, 16])), Err(CatalogError::InvalidDroppedId(16)));
        assert_eq!(NsCatalog::decode(&raw(&[19])), Err(CatalogError::InvalidDroppedId(19)));
        assert_eq!(
            NsCatalog::decode(&raw(&[17])),
            Err(CatalogError::InvalidDroppedId(17)),
            "a tombstone never names a live entry"
        );
        let mut truncated = raw(&[16, 18]);
        truncated.truncate(truncated.len() - 2);
        assert_eq!(NsCatalog::decode(&truncated), Err(CatalogError::Truncated));
        let mut over = raw(&[]);
        let at = over.len() - 4;
        over[at..].copy_from_slice(&((DROPPED_IDS_MAX as u32) + 1).to_le_bytes());
        assert_eq!(NsCatalog::decode(&over), Err(CatalogError::InvalidDroppedId(u32::MAX)));
    }

    // ---- ADR-0244 D5: the v5 entry's path entry limit ----

    const CEILING: u32 = NS_PATH_ENTRIES_MAX;

    fn limited(id: u32, name: &[u8], value: u32) -> NsSpec {
        let mut spec = entry(id, name, NsMode::Memory);
        spec.path_entries_max = PathEntriesMax::new(u64::from(value));
        assert!(spec.path_entries_max.is_some(), "{value} is in range");
        spec
    }

    /// A catalog of one entry at `value` and one with no limit, pristine and
    /// tombstone-free: v5 all the same, both later sections present.
    fn v5_catalog(value: u32) -> NsCatalog {
        NsCatalog {
            next_id: 18,
            entries: vec![limited(16, b"limited", value), entry(17, b"open", NsMode::Memory)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        }
    }

    /// The bytes of `v5_catalog(CEILING)` with the limited entry's limit field
    /// read as `presence` then `value`'s four bytes.
    fn v5_bytes_with(presence: u8, value: u32) -> Vec<u8> {
        let mut bytes = v5_catalog(CEILING).encode();
        // version, next_id, count; the entry's id, three bytes, maxmemory and
        // its tier byte: the presence byte is next.
        let at = 1 + 4 + 4 + 4 + 3 + 8 + 1;
        assert_eq!(bytes[at], 1, "the limited entry's presence byte");
        bytes[at] = presence;
        bytes[at + 1..at + 5].copy_from_slice(&value.to_le_bytes());
        bytes
    }

    /// A limit at 1 and at the ceiling round-trips as v5, beside an entry
    /// with none; the index and tombstone sections are written though empty,
    /// and the section's size counts the byte and the value.
    #[test]
    fn a_limited_entry_round_trips_as_v5() {
        for value in [1, 2, CEILING - 1, CEILING] {
            let catalog = v5_catalog(value);
            let bytes = catalog.encode();
            assert_eq!(bytes[0], CATALOG_VERSION_V5, "a limited entry pivots the writer");
            assert_eq!(NsCatalog::decode(&bytes), Ok(catalog.clone()), "at {value}");
            // Two presence bytes, one value, a pristine index section and an
            // empty tombstone section past the namespace section.
            let sections = 4 + 8 + 4 + 4;
            assert_eq!(bytes.len(), 1 + section_bytes(&catalog.entries) + sections);
        }
    }

    /// A v5 payload whose every limit is absent decodes, and is written back
    /// as the writer before the limit writes it: v4 with a live tombstone,
    /// else v3 or v2.
    #[test]
    fn a_v5_payload_with_no_limit_is_written_as_before() {
        let mut bytes = v5_bytes_with(0, 0);
        // Drop the absent limit's value bytes: presence 0 carries none.
        let at = 1 + 4 + 4 + 4 + 3 + 8 + 1;
        bytes.drain(at + 1..at + 5);
        let decoded = NsCatalog::decode(&bytes).expect("an absent limit decodes");
        assert!(decoded.entries.iter().all(|e| e.path_entries_max.is_none()));
        assert_eq!(decoded.encode()[0], CATALOG_VERSION, "no limit, no index, no tombstone");
    }

    /// ADR-0244 D5's refusals: a limit of 0, past the ceiling or at
    /// `u32::MAX`, a presence byte of 2, a cut inside the field, and a
    /// version past 5, each typed; the ceiling and 1 decode.
    #[test]
    fn a_v5_limit_out_of_range_is_refused_typed() {
        for value in [0, CEILING + 1, 1 << 31, u32::MAX] {
            assert_eq!(
                NsCatalog::decode(&v5_bytes_with(1, value)),
                Err(CatalogError::InvalidPathEntriesMax { id: 16, value }),
                "a v5 limit of {value} is refused at decode"
            );
        }
        for value in [1, CEILING] {
            assert!(NsCatalog::decode(&v5_bytes_with(1, value)).is_ok(), "{value} decodes");
        }
        for presence in [2, 3, u8::MAX] {
            assert_eq!(
                NsCatalog::decode(&v5_bytes_with(presence, CEILING)),
                Err(CatalogError::InvalidPathLimitByte(presence))
            );
        }
        let whole = v5_catalog(CEILING).encode();
        let at = 1 + 4 + 4 + 4 + 3 + 8 + 1;
        for cut in at..at + 5 {
            assert_eq!(NsCatalog::decode(&whole[..cut]), Err(CatalogError::Truncated), "{cut}");
        }
        let mut six = whole.clone();
        six[0] = 6;
        assert_eq!(NsCatalog::decode(&six), Err(CatalogError::UnknownVersion(6)));
        let text = CatalogError::InvalidPathEntriesMax { id: 16, value: 0 }.to_string();
        assert_eq!(text, "namespace 16: path-entries-max 0 is outside 1 to 4194304");
    }

    /// v1 to v4 carry no limit: every entry decodes with none.
    #[test]
    fn payloads_before_v5_decode_with_no_limit() {
        let catalog = NsCatalog {
            next_id: 18,
            entries: vec![entry(16, b"a", NsMode::Memory), entry(17, b"b", NsMode::Durable)],
            index: IndexCatalog::default(),
            dropped: Vec::new(),
        };
        let v1 = encode_v1(&catalog);
        for bytes in [v1, catalog.encode()] {
            let decoded = NsCatalog::decode(&bytes).expect("decodes");
            assert!(decoded.entries.iter().all(|e| e.path_entries_max.is_none()));
        }
    }

    /// The one constructor's range (ADR-0244 D1): 1 to the ceiling, and
    /// nothing else that the parse, the leg or the decode may hand it.
    #[test]
    fn the_limit_is_one_to_the_ceiling() {
        let ceiling = u64::from(CEILING);
        for value in [1, 2, ceiling - 1, ceiling] {
            assert_eq!(PathEntriesMax::new(value).map(PathEntriesMax::get), Some(value as u32));
        }
        for value in [0, ceiling + 1, 1 << 32, u64::MAX] {
            assert_eq!(PathEntriesMax::new(value), None, "{value} is out of range");
        }
        assert_eq!(PathEntriesMax::CEILING.get(), CEILING);
    }
}
