//! Typed CONFIG store (M1-S03, milestone §3.2 freeze): a fixed table of
//! known keys, each with a **hot-reload class** — later milestones add keys,
//! never new mechanisms. Values live as their canonical Redis string form
//! (CONFIG GET echoes what Redis would); typed validation runs at SET.
//!
//! Cell-local behind `Rc<NodeInfo>` (no locks — L1). `maxmemory` /
//! `maxmemory-policy` are stored and reported now; the eviction engine
//! (M1-E3) consumes them when it lands — until then they are configuration
//! state, not behavior (kept honest in the compat matrix).

use crate::glob::glob_match;
use crate::limits::PUSH_BYTES_MAX;

/// When a key's new value takes effect (frozen vocabulary).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ReloadClass {
    /// Only readable at runtime; set at boot.
    BootOnly,
    /// Applies node-wide on the next control sweep.
    Hot,
    /// Applies per cell within one MAINTAIN round.
    HotPerCell,
}

/// Validation/normalization rule per key.
#[derive(Copy, Clone, Debug)]
enum Kind {
    /// Byte size with Redis memory units (`100mb` → `104857600`).
    Memory,
    /// Integer within `[min, max]` (Redis's per-key bounds; `ANY_INT`
    /// for keys Redis leaves unbounded).
    Int(i64, i64),
    /// One of a fixed token set (case-insensitive, stored lowercase).
    Enum(&'static [&'static str]),
    /// Free-form string.
    Str,
    /// `client-output-buffer-limit` class triples (M1-S11): SET merges the
    /// given `<class> <hard> <soft> <secs>` groups onto the current value;
    /// GET reports all three classes in canonical order, like Redis.
    OutputBufferLimit,
    /// Connections per node: an integer in Redis's `1..=u32::MAX`, at most
    /// the store's boot capacity (ADR-0123 A1).
    Clients,
}

#[derive(Debug)]
struct Entry {
    key: &'static str,
    class: ReloadClass,
    kind: Kind,
    value: String,
}

/// `CONFIG SET` failure, mapped to Redis error strings by the caller.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ConfigSetError {
    Unknown(String),
    Immutable(String),
    Invalid {
        key: String,
        value: String,
    },
    /// A `maxclients` above the node's boot capacity (ADR-0123 A1): its
    /// slots are fixed at boot, so the value is refused whole and the
    /// caller answers [`BOOT_CAPACITY_REFUSAL`].
    BootCapacity {
        requested: u32,
        capacity: u32,
    },
}

/// The reply to a `CONFIG SET maxclients` above the boot capacity, ADR-0123
/// A1's bytes: a value refused, not a reservation, so no key of the same
/// `CONFIG SET` changes.
pub(crate) const BOOT_CAPACITY_REFUSAL: &str =
    "ERR maxclients exceeds boot capacity; restart with --maxclients";

/// The node's connection capacity, fixed at boot (ADR-0123 A1): the boot
/// value `B` of `--maxclients` and each cell's slot count
/// `C = max(1, B / cells)`. Its one constructor is the check, so a value
/// the embedding, the binary or the simulator hands a cell is one this
/// check passed; every cell of a node gets the same one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BootCapacity {
    maxclients: u32,
    per_cell: u32,
}

/// Why a boot capacity was refused, before any cell is built.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BootCapacityRefused {
    /// `B` is 0: the bound is `1..=u32::MAX`, Redis's.
    Zero,
    /// `C` passes [`CONN_TASKS_MAX`](crate::limits::CONN_TASKS_MAX), the
    /// connection token's slot range.
    PerCellOverCeiling { per_cell: u32, ceiling: u32 },
}

impl core::fmt::Display for BootCapacityRefused {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match *self {
            BootCapacityRefused::Zero => f.write_str("--maxclients is 1..=4294967295, got 0"),
            BootCapacityRefused::PerCellOverCeiling { per_cell, ceiling } => write!(
                f,
                "--maxclients gives each cell {per_cell} connection slots, past the ceiling of \
                 {ceiling} a cell's connection token addresses"
            ),
        }
    }
}

impl std::error::Error for BootCapacityRefused {}

impl BootCapacity {
    /// The boot capacity of a store assembled without one: `B` = 10,000 on
    /// one cell. A store reads only `B`; checked when the crate is built.
    const DEFAULT: BootCapacity = match inf_foundation::CellCount::new(1) {
        Ok(one) => match BootCapacity::new(crate::limits::MAXCLIENTS_BOOT_DEFAULT, one) {
            Ok(capacity) => capacity,
            Err(_) => panic!("the default boot capacity fits one cell"),
        },
        Err(_) => panic!("one cell is a cell count"),
    };

    /// `B` = `maxclients` for a node of `cells`, checked: `B` in
    /// `1..=u32::MAX` and `C = max(1, B / cells)` at most
    /// [`CONN_TASKS_MAX`](crate::limits::CONN_TASKS_MAX).
    ///
    /// # Errors
    /// [`BootCapacityRefused`], before anything is built.
    pub const fn new(
        maxclients: u32,
        cells: inf_foundation::CellCount,
    ) -> Result<BootCapacity, BootCapacityRefused> {
        if maxclients == 0 {
            return Err(BootCapacityRefused::Zero);
        }
        // `cells` is nonzero by its type; below it each cell keeps one slot.
        let share = maxclients / cells.get() as u32;
        let per_cell = if share == 0 { 1 } else { share };
        let ceiling = crate::limits::CONN_TASKS_MAX;
        if per_cell > ceiling {
            return Err(BootCapacityRefused::PerCellOverCeiling { per_cell, ceiling });
        }
        Ok(BootCapacity { maxclients, per_cell })
    }

    /// `B`: the node value `CONFIG SET maxclients` may not pass.
    #[must_use]
    pub const fn maxclients(self) -> u32 {
        self.maxclients
    }

    /// `C`: the connection slots each cell holds.
    #[must_use]
    pub const fn per_cell(self) -> u32 {
        self.per_cell
    }

    /// A `maxclients` value already inside Redis's `1..=u32::MAX`, against
    /// `B`: above it, [`ConfigSetError::BootCapacity`].
    fn admits(self, value: i64) -> Result<(), ConfigSetError> {
        if value <= i64::from(self.maxclients) {
            return Ok(());
        }
        // Inside `1..=u32::MAX`, so the narrowing is exact.
        let requested = u32::try_from(value).unwrap_or(u32::MAX);
        Err(ConfigSetError::BootCapacity { requested, capacity: self.maxclients })
    }
}

/// A validated, normalized pair ready for [`ConfigStore::apply`] — the
/// typestate that makes applying an unvalidated pair unrepresentable
/// (ADR-0098). Holds the entry's table index, so it must be applied to
/// the store that validated it within the same borrow scope.
#[derive(Debug)]
pub struct ValidatedSet {
    index: usize,
    normalized: String,
}

impl ValidatedSet {
    /// The canonical (lowercase, `'static`) key name — the duplicate-pair
    /// detector's identity (Redis refuses duplicates; measured 8.0.5).
    pub fn key(&self, store: &ConfigStore) -> &'static str {
        store.entries[self.index].key
    }
}

/// All eight Redis eviction policies (M1-E3 consumes the selection).
pub const MAXMEMORY_POLICIES: &[&str] = &[
    "noeviction",
    "allkeys-lru",
    "volatile-lru",
    "allkeys-random",
    "volatile-random",
    "volatile-ttl",
    "allkeys-lfu",
    "volatile-lfu",
];

/// `Kind::Int` bounds for the keys Redis leaves unbounded.
const ANY_INT: (i64, i64) = (i64::MIN, i64::MAX);

/// Databases per keyspace — the one owner of "16" (review 2026-08-30 L17
/// E6(b)): `SELECT`/`COPY … DB` bound their index by it, the `databases`
/// row admits exactly it, and the fabric `Apply` packing asserts at
/// compile time that it fits the cmd byte's 4-bit db field.
pub const DATABASES: u16 = 16;
/// Redis's `0..=INT_MAX` bound (`timeout`, `tcp-keepalive`).
const NON_NEGATIVE_I32: (i64, i64) = (0, i32::MAX as i64);

/// The M1 key subset. Defaults mirror Redis 8 so `CONFIG GET` byte-diffs.
#[derive(Debug)]
pub struct ConfigStore {
    entries: Vec<Entry>,
    /// The node's boot capacity (ADR-0123 A1): a `Kind::Clients` value above
    /// its `B` is refused whole. 10,000 until
    /// [`ConfigStore::with_boot_capacity`].
    boot: BootCapacity,
    #[cfg(feature = "doc")]
    path_cache_capacity: inf_doc::limits::ProgramCacheCapacity,
    /// Bumped on every successful SET — the plane's MAINTAIN sweep compares
    /// it to push `hot-per-cell` keys (eviction pressure) without re-parsing
    /// the table each iteration (M1-E3).
    version: u64,
    /// The first generation of the plane's fabric gate holders, so the
    /// simulator's near-wrap leg reaches the key's generation field
    /// (`fault-points` only).
    #[cfg(feature = "fault-points")]
    gate_first_generation: Option<u32>,
}

impl Default for ConfigStore {
    fn default() -> ConfigStore {
        let e = |key, class, kind, value: &str| Entry { key, class, kind, value: value.into() };
        let mut entries = vec![
            e("appendonly", ReloadClass::BootOnly, Kind::Enum(&["no", "yes"]), "no"),
            e(
                "client-output-buffer-limit",
                ReloadClass::HotPerCell,
                Kind::OutputBufferLimit,
                "normal 0 0 0 slave 268435456 67108864 60 pubsub 33554432 8388608 60",
            ),
            // Exactly `DATABASES`: the fabric db field's capacity (L17 E6b).
            e(
                "databases",
                ReloadClass::BootOnly,
                Kind::Int(i64::from(DATABASES), i64::from(DATABASES)),
                "16",
            ),
            // ADR-0123 D1: the node bound, divided per cell like
            // `maxmemory`; the accept path refuses past the share.
            // ADR-0123 A1: at most the boot capacity; the default is the
            // boot default.
            e("maxclients", ReloadClass::HotPerCell, Kind::Clients, "10000"),
            e("maxmemory", ReloadClass::HotPerCell, Kind::Memory, "0"),
            e(
                "maxmemory-policy",
                ReloadClass::HotPerCell,
                Kind::Enum(MAXMEMORY_POLICIES),
                "noeviction",
            ),
            e("maxmemory-samples", ReloadClass::HotPerCell, Kind::Int(ANY_INT.0, ANY_INT.1), "5"),
            // ADR-0122: the parser's bulk cap — the record bound by
            // default (16 MiB; Redis 512 MiB), floored at Redis's
            // 1 MiB, pushed to every live parser on the MAINTAIN sweep.
            e("proto-max-bulk-len", ReloadClass::HotPerCell, Kind::Memory, "16777216"),
            e("save", ReloadClass::Hot, Kind::Str, "3600 1 300 100 60 10000"),
            // ADR-0123 D3: set on sockets accepted after the change.
            e(
                "tcp-keepalive",
                ReloadClass::HotPerCell,
                Kind::Int(NON_NEGATIVE_I32.0, NON_NEGATIVE_I32.1),
                "300",
            ),
            // M4.5-S30 (ADR-0085 D6): read-driven promotion
            // admission. `no` is fully inert (the pre-S30 read
            // path) — the same-binary A/B arm and the escape hatch
            // for scan-heavy namespaces until the reserved per-ns
            // `TIER-PROMOTE` key earns its catalog bump.
            e("tiered-promote-on-read", ReloadClass::HotPerCell, Kind::Enum(&["no", "yes"]), "yes"),
            // M4.5-S37 (ADR-0093 D8): shadow-slot reconciliation for
            // cold overwrites — the same-binary A/B arm, default off
            // until the reference-box campaign decides; `no` is inert
            // for new writes and open tickets keep reconciling.
            e("tiered-shadow-overwrite", ReloadClass::HotPerCell, Kind::Enum(&["no", "yes"]), "no"),
            // M4.5-S37 (ADR-0093 A8, review of 2026-08-28): pauses
            // the shadow reconciler (no MAINTAIN reads, no settles)
            // so open tickets stay open — the DST's lever for the
            // open-ticket rows (`DBSIZE`'s drain, `SCAN`'s twin, the
            // `Ticketed` refusal, `DEL`'s forced resolution) and an
            // operator's pause; the pin cap and the ticket cap bound
            // what a paused reconciler can hold. `DBSIZE` and `DEL`
            // keep their own reads.
            e(
                "tiered-shadow-reconcile",
                ReloadClass::HotPerCell,
                Kind::Enum(&["yes", "no"]),
                "yes",
            ),
            // M4-S19 (ADR-0062 D4): the node bound on aggregate
            // reserved tiered-Region VA — an explicit bounded
            // default, never an inferred host maximum. Divided per
            // cell like `maxmemory`; admission-only (lowering it
            // never evicts standing reservations).
            e("tiered-reserved-va-limit", ReloadClass::HotPerCell, Kind::Memory, "274877906944"),
            // ADR-0193 D1, D3: a connection the server owes nothing,
            // unsubscribed, closes once idle this many seconds, judged
            // at the MAINTAIN sweep; 0 = off.
            e(
                "timeout",
                ReloadClass::HotPerCell,
                Kind::Int(NON_NEGATIVE_I32.0, NON_NEGATIVE_I32.1),
                "0",
            ),
        ];
        #[cfg(feature = "doc")]
        entries.push(e(
            "doc-path-cache-size",
            ReloadClass::BootOnly,
            Kind::Int(0, i64::from(inf_doc::limits::PROGRAM_CACHE_ENTRIES_MAX)),
            &inf_doc::limits::PROGRAM_CACHE_DEFAULT_ENTRIES.to_string(),
        ));
        entries.sort_unstable_by_key(|entry| entry.key);
        ConfigStore {
            entries,
            boot: BootCapacity::DEFAULT,
            version: 0,
            #[cfg(feature = "fault-points")]
            gate_first_generation: None,
            #[cfg(feature = "doc")]
            path_cache_capacity: inf_doc::limits::ProgramCacheCapacity::default(),
        }
    }
}

impl ConfigStore {
    /// Assemble boot configuration from the owning cache's checked capacity.
    /// The CONFIG SET entry remains immutable after assembly (ADR-0146 D2).
    #[cfg(feature = "doc")]
    pub fn with_path_cache_capacity(capacity: inf_doc::limits::ProgramCacheCapacity) -> Self {
        let mut config = Self { path_cache_capacity: capacity, ..Self::default() };
        for entry in &mut config.entries {
            if entry.key == "doc-path-cache-size" {
                entry.value = capacity.entries().to_string();
            }
        }
        config
    }

    /// `C` for one of `cells` cells: `max(1, B / cells)`, the connection
    /// slots, and `conn` tasks, each cell holds from boot (ADR-0123 A1,
    /// ADR-0177 D2). `cells` is the node's checked count, never 0.
    pub(crate) fn boot_share(&self, cells: u16) -> u32 {
        (self.boot.maxclients() / u32::from(cells.max(1))).max(1)
    }

    /// The plane's fabric gate built with every holder slot free at
    /// `generation` (`fault-points` only): the near-wrap leg's gate.
    #[cfg(feature = "fault-points")]
    #[must_use]
    pub fn with_gate_first_generation(mut self, generation: u32) -> Self {
        self.gate_first_generation = Some(generation);
        self
    }

    #[cfg(feature = "fault-points")]
    pub(crate) fn gate_first_generation(&self) -> Option<u32> {
        self.gate_first_generation
    }

    /// Assemble boot configuration with the node's boot capacity (ADR-0123
    /// A1): `maxclients` starts at `B` and may not be set above it.
    #[must_use]
    pub fn with_boot_capacity(mut self, capacity: BootCapacity) -> Self {
        self.boot = capacity;
        let value = capacity.maxclients().to_string();
        for entry in &mut self.entries {
            if matches!(entry.kind, Kind::Clients) {
                entry.value.clone_from(&value);
            }
        }
        self
    }

    #[cfg(feature = "doc")]
    pub(crate) fn path_cache_capacity(&self) -> inf_doc::limits::ProgramCacheCapacity {
        self.path_cache_capacity
    }

    /// Keys matching any of `patterns` (nocase glob, Redis CONFIG GET),
    /// deduplicated, in table (alphabetical) order.
    pub fn get_matching(&self, patterns: &[&[u8]]) -> Vec<(&'static str, &str)> {
        self.entries
            .iter()
            .filter(|e| patterns.iter().any(|p| glob_match(p, e.key.as_bytes(), true)))
            .map(|e| (e.key, e.value.as_str()))
            .collect()
    }

    /// Direct read (engine consumers — eviction reads `maxmemory*`).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.iter().find(|e| e.key == key).map(|e| e.value.as_str())
    }

    /// Validates one pair without mutating anything — the validate half of
    /// the all-or-nothing split (review of 2026-08-30, H1 / F-L17-12,
    /// ADR-0098): a multi-pair `CONFIG SET` runs every pair through here
    /// before [`ConfigStore::apply`] touches the first, so an error reply
    /// implies zero mutation (Redis 7 semantics, oracle-verified).
    pub fn validate(&self, key: &[u8], value: &[u8]) -> Result<ValidatedSet, ConfigSetError> {
        let key_str = String::from_utf8_lossy(key).to_lowercase();
        let Some((index, entry)) = self.entries.iter().enumerate().find(|(_, e)| e.key == key_str)
        else {
            return Err(ConfigSetError::Unknown(key_str));
        };
        if entry.class == ReloadClass::BootOnly {
            return Err(ConfigSetError::Immutable(key_str));
        }
        let text = String::from_utf8_lossy(value).to_string();
        let normalized = match entry.kind {
            Kind::Memory => parse_memory(&text)
                .filter(|&bytes| {
                    entry.key != "proto-max-bulk-len" || bytes >= PROTO_MAX_BULK_LEN_FLOOR
                })
                .map(|b| b.to_string())
                .ok_or_else(|| ConfigSetError::Invalid {
                    key: key_str.clone(),
                    value: text.clone(),
                })?,
            Kind::Int(min, max) => text
                .parse::<i64>()
                .ok()
                .filter(|v| (min..=max).contains(v))
                .map(|v| v.to_string())
                .ok_or_else(|| ConfigSetError::Invalid {
                    key: key_str.clone(),
                    value: text.clone(),
                })?,
            Kind::Clients => {
                let value = text
                    .parse::<i64>()
                    .ok()
                    .filter(|v| (1..=i64::from(u32::MAX)).contains(v))
                    .ok_or_else(|| ConfigSetError::Invalid {
                        key: key_str.clone(),
                        value: text.clone(),
                    })?;
                self.boot.admits(value)?;
                value.to_string()
            }
            Kind::Enum(tokens) => {
                let lower = text.to_lowercase();
                if !tokens.contains(&lower.as_str()) {
                    return Err(ConfigSetError::Invalid { key: key_str, value: text });
                }
                lower
            }
            Kind::Str => text,
            Kind::OutputBufferLimit => merge_output_buffer_limit(&entry.value, &text)
                .ok_or(ConfigSetError::Invalid { key: key_str, value: text })?,
        };
        Ok(ValidatedSet { index, normalized })
    }

    /// Applies a validated pair. Infallible by construction — validation
    /// already resolved the entry and normalized the value.
    pub fn apply(&mut self, set: ValidatedSet) -> ReloadClass {
        let entry = &mut self.entries[set.index];
        entry.value = set.normalized;
        self.version += 1;
        entry.class
    }

    /// Validates and stores one pair. The caller maps errors to Redis
    /// reply strings. Multi-pair callers must use the split directly.
    pub fn set(&mut self, key: &[u8], value: &[u8]) -> Result<ReloadClass, ConfigSetError> {
        let validated = self.validate(key, value)?;
        Ok(self.apply(validated))
    }

    /// Monotone mutation counter (see the field note).
    #[inline]
    pub fn version(&self) -> u64 {
        self.version
    }
}

/// Redis's floor for `proto-max-bulk-len` (1 MiB): below it the value is
/// refused, as Redis refuses it.
pub const PROTO_MAX_BULK_LEN_FLOOR: u64 = 1024 * 1024;

/// The parser limits `proto-max-bulk-len` names (ADR-0122): applied at
/// accept and pushed to every live parser of the cell on the MAINTAIN
/// config sweep. The value was validated at SET, so a parse failure is
/// the declared default, never a wider cap.
pub fn parser_limits(cfg: &ConfigStore) -> inf_wire::ParserLimits {
    let cap = cfg
        .get("proto-max-bulk-len")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(inf_wire::DEFAULT_MAX_BULK_BYTES);
    inf_wire::ParserLimits::for_bulk_cap(cap)
}

/// `client-output-buffer-limit` value as `(class_index, [hard, soft,
/// secs])` groups. Classes: 0 = normal, 1 = slave (replica normalizes), 2 =
/// pubsub.
fn parse_output_buffer_groups(text: &str) -> Option<Vec<(usize, [u64; 3])>> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() || !tokens.len().is_multiple_of(4) {
        return None;
    }
    let mut groups = Vec::with_capacity(tokens.len() / 4);
    for chunk in tokens.chunks(4) {
        let class = match chunk[0].to_lowercase().as_str() {
            "normal" => 0,
            "slave" | "replica" => 1,
            "pubsub" => 2,
            _ => return None,
        };
        let hard = parse_memory(chunk[1])?;
        let soft = parse_memory(chunk[2])?;
        let secs: u64 = chunk[3].parse().ok()?;
        groups.push((class, [hard, soft, secs]));
    }
    Some(groups)
}

/// Merge-and-normalize for `CONFIG SET client-output-buffer-limit` (the
/// Redis semantics: only the named classes change).
fn merge_output_buffer_limit(current: &str, update: &str) -> Option<String> {
    let mut values = [[0u64; 3]; 3];
    for (class, v) in parse_output_buffer_groups(current)? {
        values[class] = v;
    }
    for (class, v) in parse_output_buffer_groups(update)? {
        values[class] = v;
    }
    let rendered: Vec<String> = ["normal", "slave", "pubsub"]
        .iter()
        .zip(values)
        .map(|(name, [hard, soft, secs])| format!("{name} {hard} {soft} {secs}"))
        .collect();
    Some(rendered.join(" "))
}

/// An output-buffer class triple `(hard, soft, soft_s)` for the plane's
/// output-cap enforcement (M1-S11; the `normal` class since ADR-0123
/// D4). A limit of zero bytes is off; zero seconds are the least wait.
/// Classes: 0 = normal, 2 = pubsub.
pub(crate) fn output_limit(cfg: &ConfigStore, class: usize) -> (u64, u64, u64) {
    let Some(text) = cfg.get("client-output-buffer-limit") else { return (0, 0, 0) };
    let Some(groups) = parse_output_buffer_groups(text) else { return (0, 0, 0) };
    groups
        .iter()
        .rev()
        .find(|(c, _)| *c == class)
        .map_or((0, 0, 0), |(_, [hard, soft, secs])| (*hard, *soft, *secs))
}

/// The limit a subscriber is judged by: its class's own, or
/// [`PUSH_BYTES_MAX`] where the class sets neither limit, as no other rule
/// paces a message (ADR-0249 D10).
fn subscriber_limit(class: (u64, u64, u64)) -> (u64, u64, u64) {
    // Canary: a class with no limit is not judged.
    if class.0 == 0 && class.1 == 0 && !cfg!(inf_canary_reply_push_bytes_max_unread) {
        return (PUSH_BYTES_MAX, 0, 0);
    }
    class
}

/// The connection knobs the plane caches from the config store (ADR-0123
/// D5): read at assembly and on every version-compared MAINTAIN sweep.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnKnobs {
    /// This cell's `maxclients` share: `max(1, maxclients / cells)` — the
    /// `push_pressure` division (cells are symmetric).
    pub maxclients_share: usize,
    /// `timeout` in milliseconds; 0 = off.
    pub timeout_ms: u64,
    /// `tcp-keepalive` seconds; 0 = off.
    pub keepalive_secs: u32,
    /// `client-output-buffer-limit normal` and `pubsub`.
    pub cob_normal: (u64, u64, u64),
    pub cob_pubsub: (u64, u64, u64),
}

pub(crate) fn conn_knobs(cfg: &ConfigStore, cells: u16) -> ConnKnobs {
    let int = |key: &str, default: u64| {
        cfg.get(key).and_then(|v| v.parse::<u64>().ok()).unwrap_or(default)
    };
    let cells = u64::from(cells.max(1));
    let maxclients = int("maxclients", 10_000);
    ConnKnobs {
        maxclients_share: usize::try_from((maxclients / cells).max(1)).unwrap_or(usize::MAX),
        timeout_ms: int("timeout", 0).saturating_mul(1000),
        keepalive_secs: u32::try_from(int("tcp-keepalive", 300)).unwrap_or(u32::MAX),
        cob_normal: output_limit(cfg, 0),
        cob_pubsub: subscriber_limit(output_limit(cfg, 2)),
    }
}

/// Redis memory-unit grammar: bare bytes, or `k/kb/m/mb/g/gb` suffixes
/// (decimal vs binary multipliers, case-insensitive).
pub(crate) fn parse_memory(text: &str) -> Option<u64> {
    let lower = text.to_lowercase();
    let (digits, mult) = match lower {
        _ if lower.ends_with("kb") => (&lower[..lower.len() - 2], 1024),
        _ if lower.ends_with("mb") => (&lower[..lower.len() - 2], 1024 * 1024),
        _ if lower.ends_with("gb") => (&lower[..lower.len() - 2], 1024 * 1024 * 1024),
        _ if lower.ends_with('k') => (&lower[..lower.len() - 1], 1000),
        _ if lower.ends_with('m') => (&lower[..lower.len() - 1], 1_000_000),
        _ if lower.ends_with('g') => (&lower[..lower.len() - 1], 1_000_000_000),
        _ if lower.ends_with('b') => (&lower[..lower.len() - 1], 1),
        _ => (lower.as_str(), 1),
    };
    digits.parse::<u64>().ok()?.checked_mul(mult)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "doc")]
    #[test]
    fn boot_cache_capacity_and_config_text_share_one_checked_value() {
        for requested in [0, 1024, usize::from(inf_doc::limits::PROGRAM_CACHE_ENTRIES_MAX)] {
            let capacity = inf_doc::limits::ProgramCacheCapacity::try_from(requested).unwrap();
            let mut config = ConfigStore::with_path_cache_capacity(capacity);
            assert_eq!(config.path_cache_capacity(), capacity);
            assert_eq!(config.get("doc-path-cache-size"), Some(requested.to_string().as_str()));
            assert_eq!(config.version(), 0);
            assert!(matches!(
                config.set(b"doc-path-cache-size", b"0"),
                Err(ConfigSetError::Immutable(_))
            ));
            assert_eq!(config.path_cache_capacity(), capacity);
            assert_eq!(config.version(), 0);
        }
    }

    #[test]
    fn defaults_match_redis_shapes() {
        let cfg = ConfigStore::default();
        assert_eq!(cfg.get("maxmemory"), Some("0"));
        assert_eq!(cfg.get("maxmemory-policy"), Some("noeviction"));
        assert_eq!(cfg.get("databases"), Some("16"));
    }

    /// Review 2026-08-30 L17 E6(b): `db` rides 4 bits of the fabric
    /// `Apply` cmd byte, so the `databases` row admits exactly the value
    /// that field can carry — one owner (`DATABASES`) for SELECT/COPY,
    /// the row and the packing, never a literal that a boot-time setter
    /// could outgrow into a silent mis-route.
    #[test]
    fn databases_row_admits_only_the_fabric_field_capacity() {
        let cfg = ConfigStore::default();
        let entry = cfg.entries.iter().find(|e| e.key == "databases").expect("row");
        assert!(
            matches!(entry.kind, Kind::Int(lo, hi) if lo == i64::from(DATABASES) && hi == lo),
            "databases admits {:?}, the fabric field carries exactly {DATABASES}",
            entry.kind
        );
        assert_eq!(cfg.get("databases").and_then(|v| v.parse::<u16>().ok()), Some(DATABASES));
    }

    #[test]
    fn set_validates_and_normalizes() {
        let mut cfg = ConfigStore::default();
        assert_eq!(cfg.set(b"maxmemory", b"100mb"), Ok(ReloadClass::HotPerCell));
        assert_eq!(cfg.get("maxmemory"), Some("104857600"));
        assert_eq!(cfg.set(b"MAXMEMORY-POLICY", b"ALLKEYS-LFU"), Ok(ReloadClass::HotPerCell));
        assert_eq!(cfg.get("maxmemory-policy"), Some("allkeys-lfu"));
        assert!(matches!(
            cfg.set(b"maxmemory-policy", b"bogus"),
            Err(ConfigSetError::Invalid { .. })
        ));
        assert!(matches!(cfg.set(b"databases", b"32"), Err(ConfigSetError::Immutable(_))));
        assert!(matches!(cfg.set(b"nope", b"1"), Err(ConfigSetError::Unknown(_))));
    }

    /// ADR-0098: `validate` mutates nothing (value, version), and
    /// `apply(validate(..))` lands exactly where `set` does.
    #[test]
    fn validate_is_pure_and_apply_completes_it() {
        let mut cfg = ConfigStore::default();
        let v = cfg.validate(b"maxmemory", b"100mb").expect("valid");
        assert_eq!(v.key(&cfg), "maxmemory");
        assert_eq!(cfg.get("maxmemory"), Some("0"), "validate must not mutate");
        assert_eq!(cfg.version(), 0, "validate must not bump the version");
        assert!(cfg.validate(b"maxmemory", b"nope").is_err());
        assert!(cfg.validate(b"databases", b"32").is_err());
        assert_eq!(cfg.version(), 0);
        assert_eq!(cfg.apply(v), ReloadClass::HotPerCell);
        assert_eq!(cfg.get("maxmemory"), Some("104857600"));
        assert_eq!(cfg.version(), 1);
    }

    /// Batch 45 (review 2026-08-30, F-L15-04): `CONFIG GET proto-max-bulk-len`
    /// answers the cap the parser enforces — the declared default and the
    /// wire default are one number.
    #[test]
    fn proto_max_bulk_len_default_is_the_cap_the_parser_enforces() {
        let mut cfg = ConfigStore::default();
        let declared: usize =
            cfg.get("proto-max-bulk-len").expect("declared").parse().expect("an integer");
        assert_eq!(declared, inf_wire::ParserLimits::default().max_bulk_bytes);
        assert_eq!(parser_limits(&cfg), inf_wire::ParserLimits::default());
        // A set value is the cap the next accept and the sweep apply.
        assert_eq!(cfg.set(b"proto-max-bulk-len", b"4mb"), Ok(ReloadClass::HotPerCell));
        assert_eq!(parser_limits(&cfg).max_bulk_bytes, 4 << 20);
        assert_eq!(parser_limits(&cfg).max_frame_bytes, (4 << 20) + (64 << 10));
        // Redis's floor: 1 MiB.
        assert_eq!(cfg.set(b"proto-max-bulk-len", b"1mb"), Ok(ReloadClass::HotPerCell));
        assert!(matches!(
            cfg.set(b"proto-max-bulk-len", b"1048575"),
            Err(ConfigSetError::Invalid { .. })
        ));
        assert_eq!(cfg.get("proto-max-bulk-len"), Some("1048576"));
    }

    /// Batch 50 (review 2026-08-30, F-L15-05): `maxclients` is settable at
    /// runtime as in Redis (hot per cell — the accept path reads its
    /// share), and the three integer keys the node now applies carry
    /// Redis's bounds: `maxclients` 1..=4294967295, `timeout` and
    /// `tcp-keepalive` 0..=2147483647. Pre-fix `maxclients` was
    /// `BootOnly` and every integer was accepted.
    #[test]
    fn applied_integer_keys_are_hot_and_bounded_like_redis() {
        let mut cfg = ConfigStore::default();
        assert_eq!(cfg.set(b"maxclients", b"5"), Ok(ReloadClass::HotPerCell));
        assert_eq!(cfg.get("maxclients"), Some("5"));
        assert!(matches!(cfg.set(b"maxclients", b"0"), Err(ConfigSetError::Invalid { .. })));
        assert!(matches!(cfg.set(b"maxclients", b"-1"), Err(ConfigSetError::Invalid { .. })));
        assert_eq!(cfg.get("maxclients"), Some("5"), "a refused value mutates nothing");
        assert_eq!(cfg.set(b"timeout", b"0"), Ok(ReloadClass::HotPerCell));
        assert_eq!(cfg.set(b"timeout", b"2147483647"), Ok(ReloadClass::HotPerCell));
        assert!(matches!(cfg.set(b"timeout", b"-1"), Err(ConfigSetError::Invalid { .. })));
        assert!(matches!(cfg.set(b"timeout", b"2147483648"), Err(ConfigSetError::Invalid { .. })));
        assert_eq!(cfg.set(b"tcp-keepalive", b"0"), Ok(ReloadClass::HotPerCell));
        assert!(matches!(cfg.set(b"tcp-keepalive", b"-1"), Err(ConfigSetError::Invalid { .. })));
    }

    /// ADR-0123 A1: `maxclients` is hot within the boot capacity. At `B`
    /// and below it applies; at `B + 1` and `u32::MAX` it is refused with
    /// both values named and nothing changes; the default capacity is
    /// 10,000.
    #[test]
    fn maxclients_is_hot_within_the_boot_capacity() {
        let cells = inf_foundation::CellCount::new(2).expect("two cells");
        let capacity = BootCapacity::new(100, cells).expect("fits");
        assert_eq!((capacity.maxclients(), capacity.per_cell()), (100, 50));
        let mut cfg = ConfigStore::default().with_boot_capacity(capacity);
        assert_eq!(cfg.get("maxclients"), Some("100"), "the boot value is the first value");
        assert_eq!(cfg.set(b"maxclients", b"1"), Ok(ReloadClass::HotPerCell));
        assert_eq!(cfg.set(b"maxclients", b"100"), Ok(ReloadClass::HotPerCell));
        let version = cfg.version();
        for (above, requested) in [(&b"101"[..], 101), (b"4294967295", u32::MAX)] {
            assert_eq!(
                cfg.set(b"maxclients", above),
                Err(ConfigSetError::BootCapacity { requested, capacity: 100 })
            );
        }
        assert_eq!(cfg.get("maxclients"), Some("100"));
        assert_eq!(cfg.version(), version, "a refused raise bumps no version");
        assert!(matches!(cfg.set(b"maxclients", b"0"), Err(ConfigSetError::Invalid { .. })));
        let mut default = ConfigStore::default();
        assert_eq!(default.set(b"maxclients", b"10000"), Ok(ReloadClass::HotPerCell));
        assert!(matches!(
            default.set(b"maxclients", b"10001"),
            Err(ConfigSetError::BootCapacity { requested: 10_001, capacity: 10_000 })
        ));
    }

    /// ADR-0123 A1's boot check: `B` 0 is refused; `C = max(1, B / cells)`,
    /// so `B < cells` gives each cell one slot; a `C` of the ceiling builds
    /// and one past it is refused.
    #[test]
    fn a_boot_capacity_is_checked_at_zero_below_the_cells_and_at_the_ceiling() {
        let one = inf_foundation::CellCount::new(1).expect("one cell");
        let three = inf_foundation::CellCount::new(3).expect("three cells");
        assert_eq!(BootCapacity::new(0, one), Err(BootCapacityRefused::Zero));
        let below = BootCapacity::new(2, three).expect("B below the cells");
        assert_eq!((below.maxclients(), below.per_cell()), (2, 1));
        let ceiling = crate::limits::CONN_TASKS_MAX;
        assert_eq!(BootCapacity::new(ceiling, one).map(BootCapacity::per_cell), Ok(ceiling));
        assert_eq!(
            BootCapacity::new(ceiling + 1, one),
            Err(BootCapacityRefused::PerCellOverCeiling { per_cell: ceiling + 1, ceiling })
        );
        assert!(BootCapacity::new(u32::MAX, three).is_err(), "C = 1,431,655,765");
    }

    /// ADR-0123 D1/D4/D5: the plane's cached knobs — the per-cell
    /// `maxclients` share never floors to zero, `timeout` is milliseconds,
    /// and the `normal` class reads independently of `pubsub`.
    #[test]
    fn conn_knobs_divide_maxclients_and_read_both_output_classes() {
        let mut cfg = ConfigStore::default();
        let k = conn_knobs(&cfg, 4);
        assert_eq!(k.maxclients_share, 2_500);
        assert_eq!(k.timeout_ms, 0);
        assert_eq!(k.keepalive_secs, 300);
        assert_eq!(k.cob_normal, (0, 0, 0));
        assert_eq!(k.cob_pubsub, (33_554_432, 8_388_608, 60));
        cfg.set(b"maxclients", b"3").expect("hot");
        cfg.set(b"timeout", b"7").expect("hot");
        cfg.set(b"client-output-buffer-limit", b"normal 64mb 16mb 10").expect("hot");
        let k = conn_knobs(&cfg, 4);
        assert_eq!(k.maxclients_share, 1, "a configured bound never floors to zero");
        assert_eq!(k.timeout_ms, 7_000);
        assert_eq!(k.cob_normal, (64 << 20, 16 << 20, 10));
        assert_eq!(k.cob_pubsub, (33_554_432, 8_388_608, 60));
    }

    /// ADR-0249 D10: a `pubsub` class with neither limit is judged by [`PUSH_BYTES_MAX`], one with
    /// either by its own, and `normal` with none by none. `CONFIG GET` answers what was set.
    #[test]
    fn a_subscriber_class_with_no_limit_has_the_engines() {
        let judged = |class: &[u8]| {
            let mut cfg = ConfigStore::default();
            cfg.set(b"client-output-buffer-limit", class).expect("hot");
            (conn_knobs(&cfg, 1), cfg.get("client-output-buffer-limit").map(str::to_owned))
        };
        for (class, pubsub) in [
            (&b"pubsub 0 0 0"[..], (PUSH_BYTES_MAX, 0, 0)),
            (b"pubsub 0 0 60", (PUSH_BYTES_MAX, 0, 0)),
            (b"pubsub 0 8mb 0", (0, 8 << 20, 0)),
            (b"pubsub 64mb 0 0", (64 << 20, 0, 0)),
        ] {
            let (knobs, _) = judged(class);
            assert_eq!(
                (knobs.cob_normal, knobs.cob_pubsub),
                ((0, 0, 0), pubsub),
                "push-bytes-max-unread"
            );
        }
        let (_, answered) = judged(b"pubsub 0 0 0");
        assert!(answered.is_some_and(|classes| classes.ends_with("pubsub 0 0 0")));
    }

    #[test]
    fn glob_get_is_nocase_and_multi_pattern() {
        let cfg = ConfigStore::default();
        let hits = cfg.get_matching(&[b"MaxMemory*"]);
        assert_eq!(
            hits.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
            vec!["maxmemory", "maxmemory-policy", "maxmemory-samples"]
        );
        let multi = cfg.get_matching(&[b"save", b"timeout"]);
        assert_eq!(multi.len(), 2);
    }
}
