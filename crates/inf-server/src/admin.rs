//! Server-introspection surface (M1-S03): `HELLO`, `INFO` real sections,
//! `COMMAND` full output, `CONFIG GET/SET`, `CLIENT *`, `DEBUG` subset.
//! Formatting runs on the cell; process gauges come from the supervisor's
//! read-only board. INFO never opens procfs files (ADR-0144 D5).
//!
//! Payloads are documented deviations in the compat matrix (identity
//! fields, registry size, address placeholders); the *shape* — section
//! headers, `key:value` lines, CLIENT LIST field vocabulary — follows Redis
//! so client libraries parse it (the M1-S03 client-smoke AC).

use inf_foundation::time::Nanos;
use inf_store::{
    EvictionPolicy, Keyspace, NsError, NsMode, NsSpec, PathEntriesMax, PressureConfig, StoreMut,
    TierSpec,
};
use inf_wire::{CmdFlags, Protocol, ReplyBuf, RespWriter};

use crate::clients::{format_client_line, valid_client_name};
use crate::config::{ConfigSetError, ValidatedSet};
use crate::exec::{Argv, ConnCx, NodeInfo, arity_error, parse_i64, wall_ms};

mod sections;

pub(crate) use sections::info;

// ---- HELLO -------------------------------------------------------------------

// ---- shared data definitions (behaviour lives in the child modules) ----------

pub(crate) fn hello(argv: &(impl Argv + ?Sized), cx: &mut ConnCx, out: &mut ReplyBuf) {
    let mut requested = cx.proto;
    if argv.len() >= 2 {
        match parse_i64(argv.arg(1)) {
            Ok(2) => requested = Protocol::Resp2,
            Ok(3) => requested = Protocol::Resp3,
            _ => {
                let mut w = RespWriter::new(out, cx.proto);
                w.error("NOPROTO unsupported protocol version");
                return;
            }
        }
    }
    if argv.len() > 2 {
        let mut w = RespWriter::new(out, cx.proto);
        w.error("ERR syntax error in HELLO");
        return;
    }
    cx.proto = requested;
    cx.node.clients.borrow_mut().set_resp(cx.id, if requested == Protocol::Resp3 { 3 } else { 2 });
    let mut w = RespWriter::new(out, cx.proto);
    w.map_header(7);
    w.bulk(b"server");
    w.bulk(b"infinitydb");
    w.bulk(b"version");
    w.bulk(b"0.1.0-alpha.0");
    w.bulk(b"proto");
    w.int(if cx.proto == Protocol::Resp3 { 3 } else { 2 });
    w.bulk(b"id");
    w.int(cx.id as i64);
    w.bulk(b"mode");
    w.bulk(b"standalone");
    w.bulk(b"role");
    w.bulk(b"master");
    w.bulk(b"modules");
    w.array_header(0);
}

// ---- COMMAND -----------------------------------------------------------------

pub(crate) fn command_introspection(argv: &(impl Argv + ?Sized), w: &mut RespWriter<'_>) {
    // ADR-0115: `INTERNAL` rows are not a client surface — absent from
    // every COMMAND form, exactly as Redis hides its internal commands.
    let visible = || inf_wire::COMMANDS.iter().filter(|m| !m.flags.contains(CmdFlags::INTERNAL));
    if argv.len() == 1 {
        w.array_header(visible().count());
        for meta in visible() {
            command_row(meta, w);
        }
        return;
    }
    let sub = argv.arg(1);
    if sub.eq_ignore_ascii_case(b"COUNT") {
        w.int(visible().count() as i64);
    } else if sub.eq_ignore_ascii_case(b"INFO") {
        w.array_header(argv.len() - 2);
        for i in 2..argv.len() {
            match inf_wire::lookup(argv.arg(i)) {
                Some(meta) if !meta.flags.contains(CmdFlags::INTERNAL) => command_row(meta, w),
                // A null bulk, as Redis answers an unknown name (oracle:
                // `COMMAND INFO nosuch` → `$-1`; found by the ADR-0115 lane).
                _ => w.null(),
            }
        }
    } else if sub.eq_ignore_ascii_case(b"DOCS") {
        // Honest empty map until per-command docs exist (deviation entry).
        w.map_header(0);
    } else if sub.eq_ignore_ascii_case(b"GETKEYS") {
        command_getkeys(argv, w);
    } else {
        w.error(&format!(
            "ERR Unknown subcommand or wrong number of arguments for '{}'. Try COMMAND HELP.",
            String::from_utf8_lossy(sub)
        ));
    }
}

fn command_row(meta: &inf_wire::CommandMeta, w: &mut RespWriter<'_>) {
    w.array_header(10);
    w.bulk(meta.name.to_ascii_lowercase().as_bytes());
    w.int(i64::from(meta.arity));
    let mut flags: Vec<&str> = Vec::new();
    if meta.flags.contains(CmdFlags::READONLY) {
        flags.push("readonly");
    }
    if meta.flags.contains(CmdFlags::WRITE) {
        flags.push("write");
    }
    if meta.flags.contains(CmdFlags::DENYOOM) {
        flags.push("denyoom");
    }
    if meta.flags.contains(CmdFlags::ADMIN) {
        flags.push("admin");
    }
    if meta.flags.contains(CmdFlags::FAST) {
        flags.push("fast");
    }
    w.array_header(flags.len());
    for f in flags {
        w.simple(f);
    }
    w.int(i64::from(meta.keys.first));
    w.int(i64::from(meta.keys.last));
    w.int(i64::from(meta.keys.step));
    w.array_header(0); // acl categories
    w.array_header(0); // tips
    w.array_header(0); // key specs
    w.array_header(0); // subcommands
}

fn command_getkeys(argv: &(impl Argv + ?Sized), w: &mut RespWriter<'_>) {
    if argv.len() < 3 {
        return w.error(
            "ERR Unknown subcommand or wrong number of arguments for 'GETKEYS'. Try COMMAND HELP.",
        );
    }
    let Some(meta) =
        inf_wire::lookup(argv.arg(2)).filter(|m| !m.flags.contains(CmdFlags::INTERNAL))
    else {
        return w.error("ERR Invalid command specified");
    };
    if !inf_wire::arity_ok(meta, argv.len() - 2) {
        return w.error("ERR Invalid number of arguments specified for command");
    }
    // The routing truth, subcommand-aware (ADR-0104): `GETKEYS DEBUG OBJECT
    // k` answers `k` where Redis's keyless table says "no key arguments" —
    // the recorded deviation; introspection that hid the key the router
    // reads would misreport the engine.
    let spec = inf_wire::key_spec(meta, (argv.len() > 3).then(|| argv.arg(3)));
    if spec.first == 0 {
        return w.error("ERR The command has no key arguments");
    }
    let argc = argv.len() - 2;
    let last = if spec.last >= 0 {
        spec.last as usize
    } else {
        argc.saturating_sub(spec.last.unsigned_abs() as usize)
    };
    let mut keys: Vec<usize> = Vec::new();
    let mut at = usize::from(spec.first);
    while at <= last && at < argc && spec.step > 0 {
        keys.push(at);
        at += usize::from(spec.step);
    }
    if keys.is_empty() {
        return w.error("ERR The command has no key arguments");
    }
    w.array_header(keys.len());
    for i in keys {
        w.bulk(argv.arg(2 + i));
    }
}

// ---- CONFIG ------------------------------------------------------------------

pub(crate) fn config(
    argv: &(impl Argv + ?Sized),
    ks: &mut Keyspace,
    node: &NodeInfo,
    w: &mut RespWriter<'_>,
) {
    let sub = argv.arg(1);
    if sub.eq_ignore_ascii_case(b"GET") {
        if argv.len() < 3 {
            return w.error(
                "ERR Unknown subcommand or wrong number of arguments for 'GET'. Try CONFIG HELP.",
            );
        }
        let patterns: Vec<&[u8]> = (2..argv.len()).map(|i| argv.arg(i)).collect();
        let cfg = node.config.borrow();
        let hits = cfg.get_matching(&patterns);
        w.map_header(hits.len());
        for (key, value) in hits {
            w.bulk(key.as_bytes());
            w.bulk(value.as_bytes());
        }
    } else if sub.eq_ignore_ascii_case(b"SET") {
        if argv.len() < 4 || !(argv.len() - 2).is_multiple_of(2) {
            return w.error(
                "ERR Unknown subcommand or wrong number of arguments for 'SET'. Try CONFIG HELP.",
            );
        }
        // Validate every pair before applying any (Redis 7 all-or-nothing,
        // oracle-verified on 8.0.5). Review of 2026-08-30 (H1 / F-L17-12,
        // ADR-0098): the pre-fix loop applied while validating, so an
        // error reply left earlier pairs live on this cell only — the
        // plane's "error short-circuits the fan-out" rule depends on an
        // error implying zero local mutation.
        let mut cfg = node.config.borrow_mut();
        let mut validated: Vec<ValidatedSet> = Vec::with_capacity((argv.len() - 2) / 2);
        let mut i = 2;
        while i < argv.len() {
            match cfg.validate(argv.arg(i), argv.arg(i + 1)) {
                Ok(pair) => {
                    // Redis refuses duplicate parameters, case-insensitive,
                    // echoing the second occurrence's raw client spelling
                    // (oracle-measured 8.0.5 — the corpus diff caught the
                    // canonical-name guess).
                    let key = pair.key(&cfg);
                    if validated.iter().any(|p| p.key(&cfg) == key) {
                        drop(cfg);
                        let mut text =
                            b"ERR CONFIG SET failed (possibly related to argument '".to_vec();
                        text.extend_from_slice(argv.arg(i));
                        text.extend_from_slice(b"') - duplicate parameter");
                        return w.error_bytes(&text);
                    }
                    validated.push(pair);
                }
                Err(ConfigSetError::Unknown(key)) => {
                    drop(cfg);
                    return w.error(&format!(
                        "ERR Unknown option or number of arguments for CONFIG SET - '{key}'"
                    ));
                }
                Err(ConfigSetError::Immutable(key)) => {
                    drop(cfg);
                    return w.error(&format!(
                        "ERR CONFIG SET failed (possibly related to argument '{key}') - can't set \
                             immutable config"
                    ));
                }
                Err(ConfigSetError::Invalid { key, value }) => {
                    drop(cfg);
                    return w.error(&format!(
                        "ERR CONFIG SET failed (possibly related to argument '{key}') - invalid \
                             value '{value}'"
                    ));
                }
                // ADR-0123 A1: above the boot capacity, refused whole.
                Err(ConfigSetError::BootCapacity { .. }) => {
                    drop(cfg);
                    return w.error(crate::config::BOOT_CAPACITY_REFUSAL);
                }
            }
            i += 2;
        }
        for pair in validated {
            cfg.apply(pair);
        }
        drop(cfg);
        // hot-per-cell (M1-S03 freeze): the executing cell applies its
        // pressure config immediately; peers apply on the scatter leg, and
        // the MAINTAIN version sweep covers boot-time mutation.
        push_pressure(ks, node);
        w.simple("OK");
    } else if sub.eq_ignore_ascii_case(b"RESETSTAT") {
        ks.reset_stats();
        w.simple("OK");
    } else if sub.eq_ignore_ascii_case(b"REWRITE") {
        w.error("ERR The server is running without a config file");
    } else {
        w.error(&format!(
            "ERR Unknown subcommand or wrong number of arguments for '{}'. Try CONFIG HELP.",
            String::from_utf8_lossy(sub)
        ));
    }
}

/// Pushes the typed CONFIG store's pressure keys into the keyspace
/// (M1-S03 `hot-per-cell`): `maxmemory` divides by the cell count — cells
/// are symmetric by contiguous slot ranges, so the per-cell share preserves
/// the node bound with zero shared state (L1).
pub(crate) fn push_pressure(ks: &mut Keyspace, node: &NodeInfo) {
    let cfg = node.config.borrow();
    let maxmemory: u64 = cfg.get("maxmemory").and_then(|v| v.parse().ok()).unwrap_or(0);
    let policy = cfg
        .get("maxmemory-policy")
        .and_then(EvictionPolicy::parse)
        .unwrap_or(EvictionPolicy::NoEviction);
    let samples: u32 = cfg.get("maxmemory-samples").and_then(|v| v.parse().ok()).unwrap_or(5);
    // M4-S19 (ADR-0062 D4): the reserved-VA admission bound rides the
    // same hot-per-cell sweep and the same per-cell division argument —
    // cells are symmetric, so the shares preserve the node bound.
    let va_limit: u64 = cfg
        .get("tiered-reserved-va-limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(inf_store::TIERED_VA_LIMIT_DEFAULT);
    // M4.5-S30 (ADR-0085 D6): promotion admission rides the same
    // hot-per-cell sweep — a boolean, so no per-cell division.
    let promote = cfg.get("tiered-promote-on-read").is_none_or(|v| v != "no");
    // M4.5-S37 (ADR-0093 D8): the shadow arm rides the same sweep;
    // absent or anything but `yes` is off (the shipping default).
    let shadow = cfg.get("tiered-shadow-overwrite").is_some_and(|v| v == "yes");
    // ADR-0093 A8: the reconciler runs unless paused (`no`); absent is on.
    let reconcile = cfg.get("tiered-shadow-reconcile").is_none_or(|v| v != "no");
    drop(cfg);
    let cells = u64::from(node.cells.get().max(1));
    // Per-namespace MAXMEMORY shares divide by the same symmetric cell
    // count (M4-S27, ADR-0068 D2) — pushed before the pressure config so
    // the flag recompute inside `set_pressure` sees current shares.
    ks.set_budget_shares(cells);
    // A configured nonzero bound must stay nonzero per cell: `0` is the
    // "no limit" sentinel, so flooring `maxmemory < cells` to 0 would
    // silently turn memory protection OFF on every multi-cell node — the
    // per-namespace fan (`ns_budget_share`) guards with `.max(1)`; this is
    // the same rule applied to the global class.
    let cell_share = |bound: u64| if bound == 0 { 0 } else { (bound / cells).max(1) };
    ks.set_pressure(PressureConfig { limit_bytes: cell_share(maxmemory), policy, samples });
    ks.set_tiered_va_limit(cell_share(va_limit));
    ks.set_tier_promote(promote);
    ks.set_tier_shadow(shadow);
    ks.set_tier_shadow_reconcile(reconcile);
}

// ---- INF.NS (M1-S08) -----------------------------------------------------------

/// `INF.NS CREATE name [MODE memory|durable|topic] [EVICTION policy]
/// [MAXMEMORY bytes] [MEM-BUDGET b] [DISK-BUDGET b] [MUTABLE-FRACTION ‰]
/// [MAINTAIN-SLICE b] [COLD-READ-QD n] [COMPACTION-DEAD-RATIO pct]
/// [COMPACTION-SLICE b] [BLOB-THRESHOLD b] [TIER-IO-MODE direct|buffered]
/// [TAIL-STALL-TIMEOUT ms] | SET name KEY value [KEY value ...] | LIST |
/// INFO name | DROP name` — the namespace registry surface (master plan
/// §4.2; the tiering keys are M4-S19, ADR-0062). Counters in INFO are
/// this cell's slice (same documented scope as `INFO` until the control
/// plane aggregates).
pub(crate) fn inf_ns(
    argv: &(impl Argv + ?Sized),
    ks: &mut Keyspace,
    cx: &mut ConnCx,
    node: &NodeInfo,
    w: &mut RespWriter<'_>,
) {
    let sub = argv.arg(1);
    if sub.eq_ignore_ascii_case(b"CREATE") {
        // On a node, INF.NS CREATE/DROP always ride the pump's DDL program
        // (id allocation + catalog persist — ADR-0015 D2/D3); this arm is
        // the planeless tier (compat candidate, embedded, unit tests):
        // memory-mode only, ids allocated locally, nothing persisted.
        let draft = match parse_ns_create(argv) {
            Ok(draft) => draft,
            Err(msg) => return w.error(&msg),
        };
        if draft.mode != NsMode::Memory {
            return w.error(
                "ERR durable namespaces need the node runtime (planeless tier is memory-only)",
            );
        }
        let id = next_local_ns_id(ks);
        match ks.ns_create(draft.with_id(id), &planeless_census(node)) {
            Ok(()) => w.simple("OK"),
            Err(e) => ns_error(e, w),
        }
    } else if sub.eq_ignore_ascii_case(b"USE") {
        if argv.len() != 3 {
            return arity_error("INF.NS|USE", w);
        }
        let name = argv.arg(2);
        // `USE dbN` is SELECT symmetry: back to the default namespace.
        if let Some(db) = default_db_index(name) {
            cx.db = db as u16;
            cx.ns = crate::exec::ConnNamespace::Default;
            let _ = ks.db_mut(db);
            cx.publish_client_state();
            return w.simple("OK");
        }
        let Some(spec) = ks.ns_get(name) else {
            return w
                .error(&format!("ERR namespace '{}' not found", String::from_utf8_lossy(name)));
        };
        if spec.mode == NsMode::Topic {
            return w.error("ERR topic namespaces are not addressable before M5");
        }
        // M4-S26: the ADR-0062 D8 refusal is lifted — the tiered data
        // plane is wired (exec routing, cold-read suspension, WAL
        // staging with displacement origins, recovery composition).
        // `USE` of a tiered namespace now routes to the tiered arm.
        cx.ns = crate::exec::ConnNamespace::Named(spec.id);
        w.simple("OK")
    } else if sub.eq_ignore_ascii_case(b"SET") {
        // Planeless arm (unit tests, embedded); on a node the pump's DDL
        // program owns SET — hot-reload persists the catalog like any
        // DDL (M4-S19, ADR-0062 D3; memory pressure keys M4-S27,
        // ADR-0068 D3).
        let (name, update) = match parse_ns_set(argv, ks) {
            Ok(parsed) => parsed,
            Err(msg) => return w.error(&msg),
        };
        match apply_ns_set(ks, &name, update) {
            Ok(()) => w.simple("OK"),
            Err(e) => ns_error(e, w),
        }
    } else if sub.eq_ignore_ascii_case(b"DROP") {
        if argv.len() != 3 {
            return arity_error("INF.NS|DROP", w);
        }
        match ks.ns_drop_uncataloged(argv.arg(2)) {
            Ok(_) => w.simple("OK"),
            Err(e) => ns_error(e, w),
        }
    } else if sub.eq_ignore_ascii_case(b"LIST") {
        let named: Vec<Vec<u8>> = ks.ns_iter().map(|spec| spec.name.clone()).collect();
        w.array_header(inf_store::DEFAULT_DBS + named.len());
        for db in 0..inf_store::DEFAULT_DBS {
            w.bulk(format!("db{db}").as_bytes());
        }
        for name in &named {
            w.bulk(name);
        }
    } else if sub.eq_ignore_ascii_case(b"INFO") {
        if argv.len() != 3 {
            return arity_error("INF.NS|INFO", w);
        }
        let name = argv.arg(2);
        // Default namespaces report live per-cell counters; named entries
        // report their registry config (no keys until they are addressable
        // — the recorded M1 limitation).
        if let Some(db) = default_db_index(name) {
            let cfg = node.config.borrow();
            let policy = cfg.get("maxmemory-policy").unwrap_or("noeviction").to_string();
            let maxmemory = cfg.get("maxmemory").unwrap_or("0").to_string();
            drop(cfg);
            let (keys, expires, used) = match ks.db(db) {
                Some(store) => (store.len(), store.stats().ttl_live, store.used_bytes()),
                None => (0, 0, 0),
            };
            w.map_header(6);
            for (k, v) in [
                ("name", String::from_utf8_lossy(name).into_owned()),
                ("mode", "memory".to_string()),
                ("eviction", policy),
                ("maxmemory", maxmemory),
                ("keys", keys.to_string()),
                ("expires", expires.to_string()),
            ] {
                w.bulk(k.as_bytes());
                w.bulk(v.as_bytes());
            }
            let _ = used; // used_bytes joins the map when the control plane aggregates
            return;
        }
        let Some(spec) = ks.ns_get(name) else {
            return w
                .error(&format!("ERR namespace '{}' not found", String::from_utf8_lossy(name)));
        };
        let pairs = ns_info_pairs(spec, ks.ns_store(spec.id));
        w.map_header(pairs.len());
        for (k, v) in pairs {
            w.bulk(k.as_bytes());
            w.bulk(v.as_bytes());
        }
    } else {
        w.error(&format!(
            "ERR Unknown subcommand or wrong number of arguments for '{}'. Try INF.NS \
                 CREATE|SET|USE|LIST|INFO|DROP.",
            String::from_utf8_lossy(sub)
        ));
    }
}

/// A named namespace's `INF.NS INFO` map, in reply order: its registry
/// config, this cell's counters of `store`, the tier block where it is
/// tiered, and its path entry limit last.
fn ns_info_pairs(
    spec: &NsSpec,
    store: Option<&inf_store::CellStore>,
) -> Vec<(&'static str, String)> {
    let policy = spec.policy.map_or("inherit", EvictionPolicy::name).to_string();
    let maxmemory = spec.maxmemory.map_or("inherit".to_string(), |b| b.to_string());
    let fsync = spec.fsync.map_or("-", |f| match f {
        inf_store::FsyncClass::Everysec => "everysec",
        inf_store::FsyncClass::Always => "always",
    });
    // Named namespaces are addressable since M2-S08: live per-cell
    // counters (same documented cell-slice scope as `INFO`).
    let (keys, expires) = match store {
        Some(store) => (store.len(), store.stats().ttl_live),
        None => (0, 0),
    };
    let mut pairs = vec![
        ("name", String::from_utf8_lossy(&spec.name).into_owned()),
        ("id", spec.id.0.to_string()),
        ("mode", spec.mode.name().to_string()),
        ("fsync", fsync.to_string()),
        ("eviction", policy),
        ("maxmemory", maxmemory),
        ("keys", keys.to_string()),
        ("expires", expires.to_string()),
    ];
    // The tier block, key-for-key (M4-S19 — the ADR-0062 D2 table
    // read back; `INFO tiering` carries the live counters).
    if let Some(tier) = &spec.tier {
        pairs.push(("mem-budget", tier.mem_budget_bytes.to_string()));
        pairs.push(("disk-budget", tier.disk_budget_bytes.to_string()));
        pairs.push(("mutable-fraction", tier.mutable_permille.to_string()));
        pairs.push(("maintain-slice", tier.maintain_slice_bytes.to_string()));
        pairs.push(("cold-read-qd", tier.cold_read_qd.to_string()));
        pairs.push(("compaction-dead-ratio", tier.compaction_dead_ratio_pct.to_string()));
        pairs.push(("compaction-slice", tier.compaction_slice_bytes.to_string()));
        pairs.push(("blob-threshold", tier.blob_threshold_bytes.to_string()));
        pairs.push((
            "tier-io-mode",
            match tier.tier_io_mode {
                inf_log::fs::TierIoMode::Direct => "direct".to_string(),
                inf_log::fs::TierIoMode::Buffered => "buffered".to_string(),
            },
        ));
        pairs.push(("tail-stall-timeout", tier.tail_stall_timeout_ms.to_string()));
        // Derived from two of the keys above, for the operator who lowers
        // one: the longest record, header and key with it, that stays inline
        // under them (ADR-0257 D1).
        pairs.push(("inline-record-max", tier.record_len_max().bytes().to_string()));
    }
    // Last, and only where the `CREATE` set it: every other namespace's
    // map is unchanged (ADR-0244 D6).
    if let Some(limit) = spec.path_entries_max {
        pairs.push(("path-entries-max", limit.get().to_string()));
    }
    pairs
}

/// What one `INF.NS SET` call updates — decided by the target namespace's
/// shape (M4-S19 tiered keys; M4-S27 memory pressure keys, ADR-0068 D3).
pub(crate) enum NsSetUpdate {
    Tier(TierSpec),
    /// Final states for a memory namespace's pressure knobs (`None` =
    /// inherit the node config), seeded from the current spec so an
    /// unmentioned key passes through unchanged.
    MemoryPressure {
        policy: Option<EvictionPolicy>,
        maxmemory: Option<u64>,
    },
}

/// Applies a parsed `INF.NS SET` update — shared by the planeless arm and
/// the pump's DDL program (which fans and persists around it).
pub(crate) fn apply_ns_set(
    ks: &mut Keyspace,
    name: &[u8],
    update: NsSetUpdate,
) -> Result<(), NsError> {
    match update {
        NsSetUpdate::Tier(tier) => ks.ns_set_tier(name, tier),
        NsSetUpdate::MemoryPressure { policy, maxmemory } => {
            ks.ns_set_memory(name, policy, maxmemory)
        }
    }
}

/// Parses `INF.NS SET name KEY value [KEY value ...]` against the
/// namespace's current spec. Tiered namespaces take the ADR-0062 D3 tier
/// keys: Hot keys apply as overrides; CreateOnly keys (`TIER-IO-MODE`,
/// `COLD-READ-QD`) refuse typed — a hot-reload that would be a silent
/// no-op is worse than a refusal — and `MAXMEMORY`/`EVICTION` refuse with
/// the one-budget-authority error (ADR-0068 D1). Memory namespaces take
/// exactly `MAXMEMORY`/`EVICTION` (Hot — ADR-0068 D3; the value `inherit`
/// returns a knob to the node config, as `INF.NS INFO` displays it).
/// Durable namespaces refuse both key families typed. All-or-nothing: the
/// first invalid pair fails the call before anything mutates.
pub(crate) fn parse_ns_set(
    argv: &(impl Argv + ?Sized),
    ks: &Keyspace,
) -> Result<(Vec<u8>, NsSetUpdate), String> {
    if argv.len() < 5 || !(argv.len() - 3).is_multiple_of(2) {
        return Err("ERR wrong number of arguments for 'INF.NS|SET'".to_string());
    }
    let name = argv.arg(2).to_vec();
    let spec = ks
        .ns_get(&name)
        .ok_or_else(|| format!("ERR namespace '{}' not found", String::from_utf8_lossy(&name)))?;
    // One scan before any arm, so a namespace of every mode refuses the
    // limit alike: it is fixed at `CREATE` for the namespace's life
    // (ADR-0244 D4). The planted canary skips it, and each arm answers its
    // own line.
    let keys = (3..argv.len()).step_by(2).map(|at| argv.arg(at));
    if !cfg!(inf_canary_ns_limit_settable)
        && keys.into_iter().any(|key| key.eq_ignore_ascii_case(PATH_ENTRIES_MAX_KEY))
    {
        return Err(create_only("PATH-ENTRIES-MAX", "ADR-0244 D4"));
    }
    if let Some(current) = spec.tier {
        let update = parse_ns_set_tier(argv, current)?;
        return Ok((name, update));
    }
    if spec.mode == NsMode::Memory {
        let update = parse_ns_set_memory(argv, spec)?;
        return Ok((name, update));
    }
    // Durable, non-tiered: neither key family reloads (ADR-0068 D3).
    Err("ERR durable namespaces do not evict (ADR-0015 D5/ADR-0068) — \
         MAXMEMORY/EVICTION hot-reload applies to MODE memory namespaces"
        .to_string())
}

/// The tiered half of `INF.NS SET` (M4-S19, ADR-0062 D3).
fn parse_ns_set_tier(
    argv: &(impl Argv + ?Sized),
    current: TierSpec,
) -> Result<NsSetUpdate, String> {
    let mut tier = Some(current);
    let mut i = 3;
    while i < argv.len() {
        let opt = argv.arg(i);
        let value = argv.arg(i + 1);
        if opt.eq_ignore_ascii_case(b"TIER-IO-MODE") || opt.eq_ignore_ascii_case(b"COLD-READ-QD") {
            let key = String::from_utf8_lossy(opt).to_uppercase();
            return Err(create_only(&key, "ADR-0062 D3"));
        }
        if opt.eq_ignore_ascii_case(b"MAXMEMORY") || opt.eq_ignore_ascii_case(b"EVICTION") {
            return Err(format!(
                "ERR {} does not apply to tiered namespaces — MEM-BUDGET is their one budget \
                 authority (ADR-0062/ADR-0068)",
                String::from_utf8_lossy(opt).to_uppercase()
            ));
        }
        if parse_tier_key(&mut tier, opt, value)?.is_none() {
            return Err("ERR syntax error".to_string());
        }
        i += 2;
    }
    Ok(NsSetUpdate::Tier(tier.expect("seeded from the current spec")))
}

/// The memory half of `INF.NS SET` (M4-S27, ADR-0068 D3): only the two
/// Hot pressure keys; a tier key here answers the create-time refusal.
fn parse_ns_set_memory(argv: &(impl Argv + ?Sized), spec: &NsSpec) -> Result<NsSetUpdate, String> {
    let (mut policy, mut maxmemory) = (spec.policy, spec.maxmemory);
    let mut i = 3;
    while i < argv.len() {
        let opt = argv.arg(i);
        let value = argv.arg(i + 1);
        if opt.eq_ignore_ascii_case(b"EVICTION") {
            policy = if value.eq_ignore_ascii_case(b"inherit") {
                None
            } else {
                Some(
                    core::str::from_utf8(value)
                        .ok()
                        .and_then(|v| EvictionPolicy::parse(&v.to_lowercase()))
                        .ok_or("ERR unknown eviction policy")?,
                )
            };
        } else if opt.eq_ignore_ascii_case(b"MAXMEMORY") {
            maxmemory = if value.eq_ignore_ascii_case(b"inherit") {
                None
            } else {
                match core::str::from_utf8(value)
                    .ok()
                    .and_then(crate::config::parse_memory)
                    .ok_or("ERR invalid MAXMEMORY value")?
                {
                    // 0 = no per-namespace budget, matching the node key's
                    // `maxmemory 0` vocabulary.
                    0 => None,
                    bytes => Some(bytes),
                }
            };
        } else {
            return Err("ERR not a tiered namespace — tiering is set at CREATE with MEM-BUDGET \
                        (drop and recreate to add it, ADR-0062 D3); memory namespaces hot-reload \
                        MAXMEMORY and EVICTION only (ADR-0068 D3)"
                .to_string());
        }
        i += 2;
    }
    Ok(NsSetUpdate::MemoryPressure { policy, maxmemory })
}

/// `dbN` for N in 0..16.
fn default_db_index(name: &[u8]) -> Option<usize> {
    let rest = name.strip_prefix(b"db")?;
    let n: usize = core::str::from_utf8(rest).ok()?.parse().ok()?;
    (!rest.is_empty() && rest.len() <= 2 && n < inf_store::DEFAULT_DBS).then_some(n)
}

pub(crate) fn ns_error(e: NsError, w: &mut RespWriter<'_>) {
    match e {
        NsError::Exists => w.error("ERR namespace already exists"),
        NsError::Unknown => w.error("ERR namespace not found"),
        NsError::ModeNotSupported(mode) => w.error(&format!(
            "ERR namespace mode '{}' is not yet supported (topic namespaces arrive with M5)",
            mode.name()
        )),
        NsError::DefaultImmutable => {
            w.error("ERR db0..db15 are reserved default namespaces (SELECT)")
        }
        NsError::InvalidName => {
            w.error("ERR invalid namespace name (1..128 bytes of [a-zA-Z0-9_.-])")
        }
        NsError::FsyncRequiresDurable => {
            w.error("ERR FSYNC applies to MODE durable namespaces only")
        }
        NsError::EvictionNotAllowedDurable => w.error(
            "ERR durable namespaces do not evict (M2, ADR-0015); EVICTION applies to MODE memory",
        ),
        NsError::MaxmemoryNotAllowedTiered => w.error(
            "ERR MAXMEMORY/EVICTION do not apply to tiered namespaces — MEM-BUDGET is their one \
             budget authority (ADR-0062/ADR-0068)",
        ),
        NsError::PressureKeysNotHotDurable => w.error(
            "ERR durable namespaces do not evict (ADR-0015 D5/ADR-0068) — MAXMEMORY/EVICTION \
             hot-reload applies to MODE memory namespaces",
        ),
        NsError::TierRequiresDurable => w.error(
            "ERR tiering keys (MEM-BUDGET ...) apply to MODE durable namespaces only (ADR-0062)",
        ),
        NsError::InvalidTierConfig(reason) => w.error(&format!("ERR {reason}")),
        NsError::TierVaLimitExceeded { requested_bytes, admitted_bytes, limit_bytes } => {
            w.error(&format!(
                "ERR tiered namespace would exceed the node's reserved-VA limit \
                 (requested {requested_bytes}, admitted {admitted_bytes}, limit {limit_bytes} \
                 bytes per cell — CONFIG SET tiered-reserved-va-limit, ADR-0062 D4)"
            ))
        }
        NsError::NotTiered => w.error(
            "ERR not a tiered namespace — tiering is set at CREATE with MEM-BUDGET \
             (drop and recreate to add it, ADR-0062 D3)",
        ),
        NsError::Cataloged => {
            w.error("ERR internal: the node's namespaces change only through the catalog writer")
        }
        NsError::Uncataloged => {
            w.error("ERR internal: this keyspace has no catalog writer to answer a namespace DDL")
        }
    }
}

/// A parsed `INF.NS CREATE` before id assignment (the id comes from the
/// node allocator on the pump path, or locally on the planeless tier).
pub(crate) struct NsSpecDraft {
    pub name: Vec<u8>,
    pub mode: NsMode,
    pub fsync: Option<inf_store::FsyncClass>,
    pub policy: Option<EvictionPolicy>,
    pub maxmemory: Option<u64>,
    pub tier: Option<TierSpec>,
    /// `PATH-ENTRIES-MAX` (ADR-0244 D2): in range by its type, `None` where
    /// the `CREATE` named none.
    pub path_entries_max: Option<PathEntriesMax>,
}

impl NsSpecDraft {
    pub(crate) fn with_id(self, id: u32) -> NsSpec {
        NsSpec {
            id: inf_store::NsId(id),
            name: self.name,
            mode: self.mode,
            fsync: self.fsync,
            policy: self.policy,
            maxmemory: self.maxmemory,
            tier: self.tier,
            path_entries_max: self.path_entries_max,
        }
    }
}

/// The `INF.NS` key of a namespace's path entry limit (ADR-0244 D2).
const PATH_ENTRIES_MAX_KEY: &[u8] = b"PATH-ENTRIES-MAX";

/// `PATH-ENTRIES-MAX`'s value: decimal text read as every integer key reads
/// its own, then the one range check (ADR-0244 D2, D6).
fn parse_path_entries_max(value: &[u8]) -> Result<PathEntriesMax, String> {
    core::str::from_utf8(value)
        .ok()
        .and_then(|text| text.parse::<u64>().ok())
        .and_then(PathEntriesMax::new)
        .ok_or_else(|| {
            format!("ERR invalid PATH-ENTRIES-MAX value (1 to {})", inf_store::NS_PATH_ENTRIES_MAX)
        })
}

/// The refusal of a key `INF.NS SET` cannot change, the decision that makes
/// it create-only named (ADR-0062 D3, ADR-0244 D4): one spelling for the
/// class.
fn create_only(key: &str, decision: &str) -> String {
    format!("ERR {key} is create-only ({decision} — drop and recreate to change it)")
}

/// Parses `INF.NS CREATE name [MODE m] [FSYNC always|everysec]
/// [EVICTION p] [MAXMEMORY b] [PATH-ENTRIES-MAX n] [<tier keys> ...]` — shared by the
/// planeless arm and the pump's DDL program (registry rules validate
/// after id assignment). Tier keys (M4-S19, ADR-0062 D1/D2) accumulate
/// into a [`TierSpec`]; `MEM-BUDGET` is the tiered discriminator, so a
/// tier key without it fails typed at the end of the loop.
pub(crate) fn parse_ns_create(argv: &(impl Argv + ?Sized)) -> Result<NsSpecDraft, String> {
    if argv.len() < 3 {
        return Err("ERR wrong number of arguments for 'INF.NS|CREATE'".to_string());
    }
    let mut draft = NsSpecDraft {
        name: argv.arg(2).to_vec(),
        mode: NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    };
    let mut saw_mem_budget = false;
    let mut saw_blob_threshold = false;
    let mut i = 3;
    while i < argv.len() {
        let opt = argv.arg(i);
        if i + 1 >= argv.len() {
            return Err("ERR syntax error".to_string());
        }
        let value = argv.arg(i + 1);
        if opt.eq_ignore_ascii_case(b"MODE") {
            draft.mode = core::str::from_utf8(value)
                .ok()
                .and_then(|v| NsMode::parse(&v.to_lowercase()))
                .ok_or("ERR unknown namespace mode (memory|durable|topic)")?;
        } else if opt.eq_ignore_ascii_case(b"FSYNC") {
            draft.fsync = Some(match value.to_ascii_lowercase().as_slice() {
                b"always" => inf_store::FsyncClass::Always,
                b"everysec" => inf_store::FsyncClass::Everysec,
                _ => return Err("ERR unknown FSYNC class (always|everysec)".to_string()),
            });
        } else if opt.eq_ignore_ascii_case(b"EVICTION") {
            draft.policy = Some(
                core::str::from_utf8(value)
                    .ok()
                    .and_then(|v| EvictionPolicy::parse(&v.to_lowercase()))
                    .ok_or("ERR unknown eviction policy")?,
            );
        } else if opt.eq_ignore_ascii_case(b"MAXMEMORY") {
            draft.maxmemory = Some(
                core::str::from_utf8(value)
                    .ok()
                    .and_then(crate::config::parse_memory)
                    .ok_or("ERR invalid MAXMEMORY value")?,
            );
        } else if opt.eq_ignore_ascii_case(PATH_ENTRIES_MAX_KEY) {
            // A key given twice holds its last value; each is checked as it
            // is read (ADR-0244 D2).
            draft.path_entries_max = Some(parse_path_entries_max(value)?);
        } else if let Some(applied) = parse_tier_key(&mut draft.tier, opt, value)? {
            saw_mem_budget |= applied == TierKey::MemBudget;
            saw_blob_threshold |= applied == TierKey::BlobThreshold;
        } else {
            return Err("ERR syntax error".to_string());
        }
        i += 2;
    }
    if draft.tier.is_some() && !saw_mem_budget {
        return Err("ERR tiering keys require MEM-BUDGET (the tiered discriminator — \
                    ADR-0062 D1)"
            .to_string());
    }
    // ADR-0102 D2: an absent BLOB-THRESHOLD derives from the ring the
    // budget reserves (the accumulator started at budget 0, so the
    // derivation must run once every key is in); an explicit one is
    // honoured or refused by the gauntlet, never clamped.
    if !saw_blob_threshold && let Some(tier) = draft.tier.as_mut() {
        *tier = tier.with_default_blob_threshold();
    }
    Ok(draft)
}

/// Which tier key [`parse_tier_key`] applied — the two the parser's
/// post-loop rules key on.
#[derive(Copy, Clone, PartialEq, Eq)]
enum TierKey {
    MemBudget,
    BlobThreshold,
    Other,
}

/// One tier key applied onto an accumulating [`TierSpec`] (ADR-0062 D2
/// vocabulary; ranges validate at registration through
/// `TierSpec::validate` — one gauntlet, not two). Returns `Ok(None)` for
/// a non-tier key, `Ok(Some(which))` when applied.
fn parse_tier_key(
    tier: &mut Option<TierSpec>,
    opt: &[u8],
    value: &[u8],
) -> Result<Option<TierKey>, String> {
    let memory = |value: &[u8], key: &str| {
        core::str::from_utf8(value)
            .ok()
            .and_then(crate::config::parse_memory)
            .ok_or(format!("ERR invalid {key} value"))
    };
    let int = |value: &[u8], key: &str| {
        core::str::from_utf8(value)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or(format!("ERR invalid {key} value"))
    };
    let key = opt.to_ascii_uppercase();
    let spec = match key.as_slice() {
        b"MEM-BUDGET"
        | b"DISK-BUDGET"
        | b"MUTABLE-FRACTION"
        | b"MAINTAIN-SLICE"
        | b"COLD-READ-QD"
        | b"COMPACTION-DEAD-RATIO"
        | b"COMPACTION-SLICE"
        | b"BLOB-THRESHOLD"
        | b"TIER-IO-MODE"
        | b"TAIL-STALL-TIMEOUT" => tier.get_or_insert_with(|| TierSpec::for_budget(0)),
        _ => return Ok(None),
    };
    match key.as_slice() {
        b"MEM-BUDGET" => {
            spec.mem_budget_bytes = memory(value, "MEM-BUDGET")?;
            return Ok(Some(TierKey::MemBudget));
        }
        b"DISK-BUDGET" => spec.disk_budget_bytes = memory(value, "DISK-BUDGET")?,
        b"MUTABLE-FRACTION" => {
            spec.mutable_permille = u32::try_from(int(value, "MUTABLE-FRACTION")?)
                .map_err(|_| "ERR invalid MUTABLE-FRACTION value")?;
        }
        b"MAINTAIN-SLICE" => spec.maintain_slice_bytes = memory(value, "MAINTAIN-SLICE")?,
        b"COLD-READ-QD" => {
            spec.cold_read_qd = u16::try_from(int(value, "COLD-READ-QD")?)
                .map_err(|_| "ERR invalid COLD-READ-QD value")?;
        }
        b"COMPACTION-DEAD-RATIO" => {
            spec.compaction_dead_ratio_pct = u8::try_from(int(value, "COMPACTION-DEAD-RATIO")?)
                .map_err(|_| "ERR invalid COMPACTION-DEAD-RATIO value")?;
        }
        b"COMPACTION-SLICE" => spec.compaction_slice_bytes = memory(value, "COMPACTION-SLICE")?,
        b"BLOB-THRESHOLD" => {
            spec.blob_threshold_bytes = u32::try_from(memory(value, "BLOB-THRESHOLD")?)
                .map_err(|_| "ERR invalid BLOB-THRESHOLD value")?;
            return Ok(Some(TierKey::BlobThreshold));
        }
        b"TIER-IO-MODE" => {
            spec.tier_io_mode = match value.to_ascii_lowercase().as_slice() {
                b"direct" => inf_log::fs::TierIoMode::Direct,
                b"buffered" => inf_log::fs::TierIoMode::Buffered,
                _ => return Err("ERR unknown TIER-IO-MODE (direct|buffered)".to_string()),
            };
        }
        b"TAIL-STALL-TIMEOUT" => {
            spec.tail_stall_timeout_ms = u32::try_from(int(value, "TAIL-STALL-TIMEOUT")?)
                .map_err(|_| "ERR invalid TAIL-STALL-TIMEOUT value")?;
        }
        _ => unreachable!("membership matched above"),
    }
    Ok(Some(TierKey::Other))
}

/// Planeless-tier id allocation: past the registered maximum, floor 16.
/// (Node ids come from the control allocator; this tier never persists.)
fn next_local_ns_id(ks: &Keyspace) -> u32 {
    ks.ns_iter().map(|s| s.id.0 + 1).max().unwrap_or(inf_store::FIRST_NAMED_NS_ID)
}

/// The cap census a planeless `CREATE` builds on (ADR-0163 D2): the cell's,
/// which a plane attaches to `node` at its construction; on a host with no
/// plane, one this host builds once, on its first create, and attaches there,
/// never marked. Every table of the keyspace then lands on one census, though
/// a planeless create is memory-only and registers nothing.
fn planeless_census(node: &NodeInfo) -> std::rc::Rc<inf_foundation::bounded::CapCensus> {
    let mut attached = node.cap_census.borrow_mut();
    let census = attached.get_or_insert_with(|| {
        inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(node.cell.get())).0
    });
    std::rc::Rc::clone(census)
}

// ---- CLIENT ------------------------------------------------------------------

pub(crate) fn client(argv: &(impl Argv + ?Sized), cx: &mut ConnCx, now: Nanos, out: &mut ReplyBuf) {
    let proto = cx.proto;
    let mut w = RespWriter::new(out, proto);
    let sub = argv.arg(1);
    if sub.eq_ignore_ascii_case(b"ID") {
        w.int(cx.id as i64);
    } else if sub.eq_ignore_ascii_case(b"GETNAME") {
        let clients = cx.node.clients.borrow();
        let name = clients.get(cx.id).map(|c| c.name.clone()).unwrap_or_default();
        if name.is_empty() {
            // No name is a null reply, not an empty bulk (Redis 8,
            // oracle-pinned).
            w.null();
        } else {
            w.bulk(&name);
        }
    } else if sub.eq_ignore_ascii_case(b"SETNAME") {
        if argv.len() != 3 {
            return arity_error("CLIENT|SETNAME", &mut w);
        }
        let name = argv.arg(2);
        if !valid_client_name(name) {
            return w
                .error("ERR Client names cannot contain spaces, newlines or special characters.");
        }
        cx.node.clients.borrow_mut().set_name(cx.id, name);
        w.simple("OK");
    } else if sub.eq_ignore_ascii_case(b"LIST") {
        let mut id_filter: Option<Vec<u64>> = None;
        if argv.len() > 2 {
            if !argv.arg(2).eq_ignore_ascii_case(b"ID") || argv.len() < 4 {
                return w.error("ERR syntax error");
            }
            let mut ids = Vec::new();
            for i in 3..argv.len() {
                match parse_i64(argv.arg(i)) {
                    Ok(id) if id >= 0 => ids.push(id as u64),
                    _ => return w.error("ERR Invalid client ID"),
                }
            }
            id_filter = Some(ids);
        }
        let text = render_client_lines(cx, now, id_filter.as_deref());
        w.bulk(text.as_bytes());
    } else if sub.eq_ignore_ascii_case(b"INFO") {
        let text = render_client_lines(cx, now, Some(&[cx.id]));
        w.bulk(text.trim_end_matches('\n').as_bytes());
    } else if sub.eq_ignore_ascii_case(b"KILL") {
        // M1 surface: the `ID <id>` filter form (the address forms predate
        // ids and need peername capture — documented as not-yet).
        if argv.len() == 4 && argv.arg(2).eq_ignore_ascii_case(b"ID") {
            let Ok(id) = parse_i64(argv.arg(3)) else {
                return w.error("ERR client-id should be greater than 0");
            };
            if id <= 0 {
                return w.error("ERR client-id should be greater than 0");
            }
            let killed = cx.node.clients.borrow_mut().request_kill(id as u64);
            w.int(i64::from(killed));
        } else {
            w.error("ERR syntax error in CLIENT KILL (InfinityDB M1 supports the ID filter form)");
        }
    } else {
        w.error(&format!(
            "ERR Unknown subcommand or wrong number of arguments for '{}'. Try CLIENT HELP.",
            String::from_utf8_lossy(sub)
        ));
    }
}

fn render_client_lines(cx: &ConnCx, now: Nanos, ids: Option<&[u64]>) -> String {
    let clients = cx.node.clients.borrow();
    let mut text = String::new();
    for (id, info) in clients.iter() {
        if ids.is_some_and(|wanted| !wanted.contains(&id)) {
            continue;
        }
        let age = now.as_millis().saturating_sub(info.created_ms) / 1000;
        text.push_str(&format_client_line(id, info, age, "client"));
        text.push('\n');
    }
    text
}

// ---- DEBUG -------------------------------------------------------------------

pub(crate) fn debug(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    now: Nanos,
    w: &mut RespWriter<'_>,
) {
    let sub = argv.arg(1);
    if sub.eq_ignore_ascii_case(b"SLEEP") {
        // The reply is immediate at the exec layer; the PLANE stalls its
        // connection processing for the parsed duration (one cell blocks,
        // not the server — the documented deviation; fabric service
        // continues for deadlock safety). See `exec::stall_request`.
        if argv.len() != 3 {
            return w.error("ERR wrong number of arguments for 'debug|sleep' command");
        }
        let valid = core::str::from_utf8(argv.arg(2))
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .is_some_and(|secs| secs.is_finite() && secs >= 0.0);
        if !valid {
            return w.error("ERR value is not a valid float");
        }
        w.simple("OK");
    } else if sub.eq_ignore_ascii_case(b"JMAP") {
        w.simple("OK");
    } else if sub.eq_ignore_ascii_case(b"SET-ACTIVE-EXPIRE") {
        // Accepted for test-suite compatibility; the wheel stays active
        // (recorded deviation — lazy expiry alone still upholds visibility).
        w.simple("OK");
    } else if sub.eq_ignore_ascii_case(b"OBJECT") {
        if argv.len() != 3 {
            return w.error("ERR wrong number of arguments for 'debug|object' command");
        }
        let key = argv.arg(2);
        let Some((encoding, _)) = store.object_encoding(key, now) else {
            return w.error("ERR no such key");
        };
        // DEBUG OBJECT is string-only introspection today; a document key
        // reports length 0 rather than erroring (documented deviation —
        // the S11 matrix pins the JSON arms elsewhere).
        let len = store.strlen(key, now).unwrap_or(0);
        w.simple(&format!(
            "Value at:0x0 refcount:1 encoding:{} serializedlength:{} lru:0 lru_seconds_idle:0",
            encoding.name(),
            len
        ));
    } else {
        w.error(&format!(
            "ERR unknown subcommand or wrong number of arguments for '{}'. Try DEBUG HELP.",
            String::from_utf8_lossy(sub)
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable::boot::BootReport;
    use crate::exec::execute;
    use inf_store::{EvictionPolicy, SetExpire, SetOptions, StoreConfig};
    use inf_wire::{ConnParser, Parsed, ParserLimits, ReplyStream};

    fn run(cx: &mut ConnCx, store: &mut Keyspace, parts: &[&[u8]]) -> Vec<u8> {
        let mut wire = format!("*{}\r\n", parts.len()).into_bytes();
        for p in parts {
            wire.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
            wire.extend_from_slice(p);
            wire.extend_from_slice(b"\r\n");
        }
        let mut parser = ConnParser::new(ParserLimits::default());
        let mut iter = parser.feed(&wire);
        let Some(Parsed::Command(argv)) = iter.next() else { panic!("one command") };
        let mut out = ReplyStream::new(Vec::new());
        execute(&argv, store, cx, Nanos(1), out.open());
        out.into_vec()
    }

    /// Review 2026-09-01 (INFINITYD_BIN compat lane): the per-cell fan of
    /// a configured nonzero bound must never floor to the `0` "no limit"
    /// sentinel — `maxmemory 1` on a 4-cell node turned memory
    /// protection OFF on every cell while the single-cell path (and the
    /// redis oracle) refused writes with -OOM. Red pre-fix.
    #[test]
    fn nonzero_maxmemory_never_fans_to_the_unlimited_sentinel() {
        let (node, _) = NodeInfo::try_default().expect("fixture cache allocation");
        node.cells.set(4);
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        for (configured, per_cell) in [(1u64, 1u64), (2, 1), (5, 1), (100, 25), (0, 0)] {
            node.config
                .borrow_mut()
                .set(b"maxmemory", configured.to_string().as_bytes())
                .expect("valid maxmemory");
            push_pressure(&mut ks, &node);
            assert_eq!(ks.pressure().limit_bytes, per_cell, "maxmemory {configured} on 4 cells");
        }
    }

    #[test]
    fn config_get_set_roundtrip() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(
            run(&mut cx, &mut store, &[b"CONFIG", b"GET", b"maxmemory"]),
            b"*2\r\n$9\r\nmaxmemory\r\n$1\r\n0\r\n"
        );
        assert_eq!(
            run(&mut cx, &mut store, &[b"CONFIG", b"SET", b"maxmemory", b"100mb"]),
            b"+OK\r\n"
        );
        assert_eq!(
            run(&mut cx, &mut store, &[b"CONFIG", b"GET", b"maxmemory"]),
            b"*2\r\n$9\r\nmaxmemory\r\n$9\r\n104857600\r\n"
        );
        let reply = run(&mut cx, &mut store, &[b"CONFIG", b"SET", b"databases", b"32"]);
        assert!(reply.starts_with(b"-ERR CONFIG SET failed"), "{reply:?}");
    }

    /// A node fixes its connection capacity at boot (ADR-0123 A1): its
    /// slots, tasks and gate holders are reserved for `--maxclients`, so a
    /// hot raise above the boot value is refused whole with A1's text and
    /// changes nothing, the second key of the same `CONFIG SET` included.
    /// The node here booted at the default, 10,000.
    #[test]
    fn config_set_maxclients_above_the_boot_capacity_is_refused_whole() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let reply = run(
            &mut cx,
            &mut store,
            &[b"CONFIG", b"SET", b"maxclients", b"10001", b"maxmemory", b"100mb"],
        );
        assert_eq!(
            reply,
            b"-ERR maxclients exceeds boot capacity; restart with --maxclients\r\n",
            "a raise above the boot capacity answered {:?}",
            String::from_utf8_lossy(&reply)
        );
        assert_eq!(
            run(&mut cx, &mut store, &[b"CONFIG", b"GET", b"maxclients"]),
            b"*2\r\n$10\r\nmaxclients\r\n$5\r\n10000\r\n",
            "the refused raise changed maxclients"
        );
        assert_eq!(
            run(&mut cx, &mut store, &[b"CONFIG", b"GET", b"maxmemory"]),
            b"*2\r\n$9\r\nmaxmemory\r\n$1\r\n0\r\n",
            "the refused CONFIG SET applied its second key"
        );
    }

    /// Review of 2026-08-30 (H1 / F-L17-12, ADR-0098): `CONFIG SET` is
    /// all-or-nothing (Redis 7 multi-pair semantics, oracle-verified
    /// 2026-09-01 on redis-server 8.0.5) — an erroring pair leaves every
    /// other pair unapplied. Pre-fix the loop applied while validating,
    /// so `maxmemory` here stuck at 104857600 while the reply was `-ERR`.
    #[test]
    fn config_set_error_applies_nothing() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        // Valid pair, then an immutable pair.
        let reply = run(
            &mut cx,
            &mut store,
            &[b"CONFIG", b"SET", b"maxmemory", b"100mb", b"databases", b"32"],
        );
        assert!(reply.starts_with(b"-ERR CONFIG SET failed"), "{reply:?}");
        assert_eq!(
            cx.node.config.borrow().get("maxmemory"),
            Some("0"),
            "a valid earlier pair must not apply when a later pair fails"
        );
        // Valid pair, then an invalid value.
        let reply = run(
            &mut cx,
            &mut store,
            &[b"CONFIG", b"SET", b"timeout", b"7", b"maxmemory-policy", b"bogus"],
        );
        assert!(reply.starts_with(b"-ERR CONFIG SET failed"), "{reply:?}");
        assert_eq!(cx.node.config.borrow().get("timeout"), Some("0"));
        // Valid pair, then an unknown key (the Unknown error shape wins).
        let reply = run(&mut cx, &mut store, &[b"CONFIG", b"SET", b"timeout", b"7", b"nope", b"1"]);
        assert!(reply.starts_with(b"-ERR Unknown option"), "{reply:?}");
        assert_eq!(cx.node.config.borrow().get("timeout"), Some("0"));
        // Duplicate parameter (case-insensitive) is refused with nothing
        // applied, echoing the second occurrence's raw spelling — both
        // measured on redis-server 8.0.5 (the compat corpus byte-diffs
        // the uppercase-echo shape too).
        let reply = run(
            &mut cx,
            &mut store,
            &[b"CONFIG", b"SET", b"MAXMEMORY", b"1mb", b"maxmemory", b"2mb"],
        );
        assert_eq!(
            reply,
            b"-ERR CONFIG SET failed (possibly related to argument 'maxmemory') - duplicate \
                 parameter\r\n"
        );
        assert_eq!(cx.node.config.borrow().get("maxmemory"), Some("0"));
        let reply = run(
            &mut cx,
            &mut store,
            &[b"CONFIG", b"SET", b"maxmemory", b"1mb", b"MAXMEMORY", b"2mb"],
        );
        assert_eq!(
            reply,
            b"-ERR CONFIG SET failed (possibly related to argument 'MAXMEMORY') - duplicate \
                 parameter\r\n"
        );
        assert_eq!(cx.node.config.borrow().get("maxmemory"), Some("0"));
        // A fully valid multi-pair command still applies whole.
        let reply =
            run(&mut cx, &mut store, &[b"CONFIG", b"SET", b"maxmemory", b"4mb", b"timeout", b"9"]);
        assert_eq!(reply, b"+OK\r\n");
        assert_eq!(cx.node.config.borrow().get("maxmemory"), Some("4194304"));
        assert_eq!(cx.node.config.borrow().get("timeout"), Some("9"));
    }

    /// Batch 45 (review 2026-08-30, F-L15-06): one `INFO` reply names every
    /// field once. Pre-fix nine attribution names rendered twice — the
    /// node fold in `# Memory`, this cell's slice in `# Tripwires` — and a
    /// flat-map parser (every client library, `inf-bench`'s own scrape)
    /// kept whichever section came last.
    #[test]
    fn info_all_names_every_field_once() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(run(&mut cx, &mut store, &[b"SET", b"k", b"v"]), b"+OK\r\n");
        let all = String::from_utf8(run(&mut cx, &mut store, &[b"INFO"])).expect("ascii");
        let mut seen = std::collections::BTreeMap::<&str, usize>::new();
        for line in all.lines().skip(1) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (name, _) = line.split_once(':').unwrap_or_else(|| panic!("no ':' in {line:?}"));
            *seen.entry(name).or_default() += 1;
        }
        let twice: Vec<&str> = seen.iter().filter(|(_, n)| **n > 1).map(|(k, _)| *k).collect();
        assert!(twice.is_empty(), "INFO names a field more than once: {twice:?}");
        // Both scopes are disclosed beside the numbers they qualify.
        assert!(all.contains("memory_scope:"), "{all}");
        assert!(all.contains("tripwire_scope:cell\r\n"), "{all}");
    }

    #[test]
    fn info_loop_histogram_is_explicit_and_does_not_duplicate_tripwire_fields() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let ordinary = run(&mut cx, &mut store, &[b"INFO"]);
        assert!(!String::from_utf8_lossy(&ordinary).contains("loop_histogram_"));
        let pending = run(&mut cx, &mut store, &[b"INFO", b"loophist"]);
        assert!(String::from_utf8_lossy(&pending).contains("loop_histogram_pending:1"));
        let mut histogram = inf_foundation::LogHistogram::new();
        histogram.record(1000);
        cx.node.loop_snapshot.capture_if_requested(&histogram, [1, 16, 0, 1, 0, 0]);
        let combined = run(&mut cx, &mut store, &[b"INFO", b"all", b"loophist"]);
        let text = String::from_utf8(combined).unwrap();
        let mut fields = std::collections::BTreeSet::new();
        for line in text.lines().skip(1).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let name = line.split_once(':').unwrap().0;
            assert!(fields.insert(name), "duplicate field {name}");
        }
        assert!(text.contains("loop_histogram_samples:1\r\n"));
        assert!(text.contains("loop_histogram_submits:1\r\n"));
    }

    /// ADR-0243 D2: the node's boot is durable once every cell's barriers have
    /// returned, and the two numbers are the greatest of a cell's. A node with
    /// no durable plane owes none.
    #[test]
    fn info_persistence_folds_the_cells_boot_barriers() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut shows = |cx: &mut ConnCx, want: [u64; 3]| {
            let text = run(cx, &mut store, &[b"INFO", b"persistence"]);
            let text = String::from_utf8(text).expect("ascii");
            let names = ["boot_durable:", "boot_durable_ms:", "boot_run_segments:"];
            let read = names.map(|name| {
                let value = text.lines().find_map(|line| line.strip_prefix(name));
                value.unwrap_or_else(|| panic!("no {name} in {text}")).parse::<u64>()
            });
            assert_eq!(read, want.map(Ok));
        };
        shows(&mut cx, [1, 0, 0]);
        let board = std::sync::Arc::new(crate::control::RecoveryBoard::new(2, 0));
        *cx.node.recovery_board.borrow_mut() = Some(std::sync::Arc::clone(&board));
        shows(&mut cx, [0, 0, 0]);
        let cell = |durable, ms, run_segments| BootReport { durable, ms, run_segments };
        board.slot(0).publish_boot(cell(true, 7, 1));
        shows(&mut cx, [0, 7, 1]);
        board.slot(1).publish_boot(cell(false, 3, 4));
        shows(&mut cx, [0, 7, 4]);
        board.slot(1).publish_boot(cell(true, 9, 4));
        shows(&mut cx, [1, 9, 4]);
    }

    /// The node's `everysec` age is its oldest cell's, subtracted by whoever
    /// answers from the mark that cell published, and the maximum is never
    /// under it. Both lines are there on a node with no board.
    #[test]
    fn info_persistence_folds_the_cells_everysec_ages() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        // The answering cell's clock stands at its origin, Unix 5,000 ms.
        cx.node.wall_anchor.set((0, 5_000));
        let mut shows = |cx: &mut ConnCx, want: [u64; 2]| {
            let text = run(cx, &mut store, &[b"INFO", b"persistence"]);
            let text = String::from_utf8(text).expect("ascii");
            let names = ["everysec_uncovered_age_ms:", "everysec_uncovered_age_ms_max:"];
            let read = names.map(|name| {
                let value = text.lines().find_map(|line| line.strip_prefix(name));
                value.unwrap_or_else(|| panic!("no {name} in {text}")).parse::<u64>()
            });
            assert_eq!(read, want.map(Ok));
        };
        shows(&mut cx, [0, 0]);
        let board = std::sync::Arc::new(crate::control::MemoryBoard::new(3));
        *cx.node.memory_board.borrow_mut() = Some(std::sync::Arc::clone(&board));
        // What a cell says by its own clock, whose origin is another instant.
        let says = |cx: &ConnCx, cell: u16, oldest_unix_ms: Option<u64>, age_ms_max: u64| {
            let answering = (cx.node.cell.replace(cell), cx.node.wall_anchor.get());
            cx.node.wall_anchor.set((0, 4_000));
            let since = |at: u64| inf_foundation::time::Nanos::from_millis(at - 4_000);
            let oldest = oldest_unix_ms.map(since);
            cx.node.publish_everysec_mark(crate::durable::EverysecMark { oldest, age_ms_max });
            cx.node.cell.set(answering.0);
            cx.node.wall_anchor.set(answering.1);
        };
        shows(&mut cx, [0, 0]);
        says(&cx, 1, Some(4_300), 0);
        shows(&mut cx, [700, 700]);
        says(&cx, 2, Some(4_100), 40);
        shows(&mut cx, [900, 900]);
        says(&cx, 2, None, 950);
        shows(&mut cx, [700, 950]);
        // A peer whose clock runs ahead of the answering cell's reads 0.
        says(&cx, 1, Some(5_001), 0);
        shows(&mut cx, [0, 950]);
        // The first millisecond of a clock that starts at 0 is an instant.
        board.slot(1).publish_everysec(Some(0), 0);
        shows(&mut cx, [4_999, 4_999]);
        board.slot(1).publish_everysec(None, 0);
        shows(&mut cx, [0, 950]);
    }

    /// The node's count of discarded frames is its cells' sum, whichever cell
    /// answers, and 0 where nothing is durable.
    #[test]
    fn info_persistence_sums_the_cells_discarded_frames() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut shows = |cx: &mut ConnCx, want: &str| {
            let text = run(cx, &mut store, &[b"INFO", b"persistence"]);
            let text = String::from_utf8(text).expect("ascii");
            let read = text.lines().find_map(|line| line.strip_prefix("boot_frames_discarded:"));
            assert_eq!(read, Some(want), "{text}");
        };
        shows(&mut cx, "0");
        let board = std::sync::Arc::new(crate::control::RecoveryBoard::new(3, 0));
        *cx.node.recovery_board.borrow_mut() = Some(std::sync::Arc::clone(&board));
        for (cell, frames_discarded, sum) in [(1, 2, "2"), (0, 0, "2"), (2, 5, "7")] {
            let tail = crate::control::RecoveredTail { torn_truncated_at: None, frames_discarded };
            let (residue, phases) = (Default::default(), Default::default());
            board.slot(cell).mark_ready(0, tail, residue, phases, 0);
            shows(&mut cx, sum);
        }
    }

    /// Batch 50 (review 2026-08-30, F-L15-10): a section name this build
    /// does not have yields nothing for that name — `INFO nosuchsection`
    /// is an empty body (Redis 8.0.5: `$0\r\n\r\n`), `INFO server
    /// nosuchsection` is `# Server` alone, and `INFO nosuchsection all`
    /// is everything. Pre-fix "nothing selected" meant "everything", so
    /// an argv of only unknown names rendered the whole body.
    #[test]
    fn info_unknown_section_renders_an_empty_body() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let raw = run(&mut cx, &mut store, &[b"INFO", b"nosuchsection"]);
        assert_eq!(raw, b"$0\r\n\r\n", "{:?}", String::from_utf8_lossy(&raw));
        let raw = run(&mut cx, &mut store, &[b"INFO", b"commandstats", b"latencystats"]);
        assert_eq!(raw, b"$0\r\n\r\n", "{:?}", String::from_utf8_lossy(&raw));
        let one = String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"server", b"nosuch"]))
            .expect("ascii");
        assert!(one.contains("# Server"), "{one}");
        assert_eq!(one.matches("\n# ").count(), 1, "only one section: {one}");
        let all = String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"nosuch", b"all"]))
            .expect("ascii");
        for section in ["# Server", "# Memory", "# Keyspace"] {
            assert!(all.contains(section), "`all` beside an unknown name: {all}");
        }
    }

    /// Batch 50 (review 2026-08-30, F-L15-03): `# Keyspace` says which
    /// scope its counts are — `keyspace_scope:cell` on the bare harness
    /// (no board), the node fold with a board. Pre-fix the section
    /// rendered the serving cell's counts with no scope line while
    /// `DBSIZE` folded the node.
    #[test]
    fn info_keyspace_discloses_its_scope() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(run(&mut cx, &mut store, &[b"SET", b"k", b"v"]), b"+OK\r\n");
        let keyspace =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"keyspace"])).expect("ascii");
        assert!(keyspace.contains("db0:keys=1,expires=0,avg_ttl=0\r\n"), "{keyspace}");
        assert!(keyspace.contains("keyspace_scope:cell\r\n"), "no scope line: {keyspace}");
    }

    /// ADR-0122 A2 (batch 50, F-L15-03): with a board, `# Keyspace` is the
    /// node fold — the serving cell's fresh counts plus every peer's last
    /// publication — under `keyspace_scope:node`.
    #[test]
    fn info_keyspace_folds_the_board() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(run(&mut cx, &mut store, &[b"SET", b"k", b"v"]), b"+OK\r\n");
        assert_eq!(run(&mut cx, &mut store, &[b"SETEX", b"t", b"100", b"v"]), b"+OK\r\n");
        let board = std::sync::Arc::new(crate::control::MemoryBoard::new(2));
        let mut peer = crate::control::MemoryGauges::default();
        peer.db_keys[0] = 40;
        peer.db_expires[0] = 3;
        peer.db_keys[5] = 7;
        board.slot(1).publish(peer);
        cx.node.cell.set(0);
        *cx.node.memory_board.borrow_mut() = Some(std::sync::Arc::clone(&board));
        let keyspace =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"keyspace"])).expect("ascii");
        assert!(keyspace.contains("keyspace_scope:node\r\n"), "{keyspace}");
        assert!(keyspace.contains("db0:keys=42,expires=4,avg_ttl=0\r\n"), "{keyspace}");
        assert!(keyspace.contains("db5:keys=7,expires=0,avg_ttl=0\r\n"), "{keyspace}");
        assert!(!keyspace.contains("db1:"), "empty dbs render no line: {keyspace}");
    }

    /// Batch 49 (review 2026-08-30, F-L15-07): `# Tripwires` is wholly cell
    /// scope. `process_rss` — the one process-wide number — renders in
    /// `# Memory` beside `used_memory_rss`, under `memory_scope`, from the
    /// same board sample. Pre-fix it sat inside the cell section, so the
    /// section's own L5 gate (`sum(domains)` vs RSS) read one cell's
    /// domains over the whole process.
    #[test]
    fn info_tripwires_carries_no_process_wide_gauge() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        cx.node.process_board.replace(Some(crate::ProcessBoard::fixture(crate::ProcessSample {
            rss_bytes: 123_456,
            ..crate::ProcessSample::default()
        })));
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let tripwires =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"tripwires"])).expect("ascii");
        assert!(tripwires.contains("tripwire_scope:cell\r\n"), "{tripwires}");
        assert!(
            !tripwires.contains("process_rss:"),
            "a process-wide gauge inside the cell-scope section: {tripwires}"
        );
        let memory =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"memory"])).expect("ascii");
        let field = |name: &str| -> u64 {
            memory
                .lines()
                .find_map(|l| l.strip_prefix(name).and_then(|r| r.strip_prefix(':')))
                .unwrap_or_else(|| panic!("missing {name}: {memory}"))
                .parse()
                .expect("u64")
        };
        assert_eq!(field("process_rss"), 123_456, "{memory}");
        assert_eq!(
            field("process_rss"),
            field("used_memory_rss"),
            "one sample, two names: {memory}"
        );
    }

    /// `# Caps` renders the cell's census: its scope, phase and violation
    /// count, and one line per row with the row's own numbers. A harness
    /// with no census attached renders no section.
    #[test]
    fn info_caps_renders_the_cells_census() {
        use inf_foundation::CellId;
        use inf_foundation::bounded::{
            Cap, CapCensus, CapFill, CappedDeque, Coalesce, Lossy, Merge, Reserve, Reserved,
        };
        struct Mark;
        impl Lossy for Mark {}
        struct Later;
        impl Merge<Mark> for Later {
            fn merge(back: &mut Mark, new: Mark) {
                *back = new;
            }
        }
        const PAIRS: Cap = Cap::entries::<2>("pairs", CapFill::Serving);
        const MARKS: Cap = Cap::entries::<3>("marks", CapFill::Serving);
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let bare = String::from_utf8(run(&mut cx, &mut store, &[b"INFO"])).expect("ascii");
        assert!(!bare.contains("# Caps"), "no census attached: {bare}");
        let (census, serve_mark) = CapCensus::new(CellId(3));
        let mut pairs = CappedDeque::<u8, Reserve>::new(PAIRS, &census).expect("built");
        let mut marks = CappedDeque::<Mark, Coalesce<Later>>::new(MARKS, &census).expect("built");
        for _ in 0..3 {
            if let Reserved::Slot(slot) = pairs.reserve() {
                slot.publish(1);
            }
        }
        for _ in 0..5 {
            marks.push(Mark);
        }
        serve_mark.take();
        cx.node.cap_census.replace(Some(census));
        let caps = String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"caps"])).expect("ascii");
        assert!(caps.contains("# Caps\r\ncaps_scope:cell\r\n"), "{caps}");
        assert!(caps.contains("cap_census_phase:serving\r\n"), "{caps}");
        assert!(caps.contains("cap_assembly_violations:0\r\n"), "{caps}");
        assert!(caps.contains("cap_unsliced_drops:0\r\n"), "{caps}");
        assert!(caps.contains("cap_rows:2\r\n"), "{caps}");
        assert!(
            caps.contains(
                "cap_row_pairs:entries_max=2,fill=serving,high_water=2,crossings=1,\
                 capacity_now=2\r\n"
            ),
            "{caps}"
        );
        assert!(
            caps.contains(
                "cap_row_marks:entries_max=3,fill=serving,high_water=3,crossings=2,\
                 capacity_now=3\r\n"
            ),
            "{caps}"
        );
        let all = String::from_utf8(run(&mut cx, &mut store, &[b"INFO"])).expect("ascii");
        assert!(all.contains("# Caps"), "`INFO` renders every section: {all}");
    }

    #[test]
    fn info_process_gauges_are_zero_before_the_board_and_render_its_values() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let startup =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"cpu", b"memory", b"stats"]))
                .unwrap();
        for field in [
            "used_cpu_sys:0.000000\r\n",
            "used_cpu_user:0.000000\r\n",
            "used_memory_rss:0\r\n",
            "process_rss:0\r\n",
            "stderr_lines_unwritten:0\r\n",
        ] {
            assert!(startup.contains(field), "{startup}");
        }
        cx.node.process_board.replace(Some(crate::ProcessBoard::fixture(crate::ProcessSample {
            rss_bytes: 987_654,
            cpu_sys_us: 1_250_000,
            cpu_user_us: 2_500_000,
            stderr_lines_unwritten: 3,
        })));
        let sampled =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"cpu", b"memory", b"stats"]))
                .unwrap();
        for field in [
            "used_cpu_sys:1.250000\r\n",
            "used_cpu_user:2.500000\r\n",
            "used_memory_rss:987654\r\n",
            "process_rss:987654\r\n",
            "stderr_lines_unwritten:3\r\n",
        ] {
            assert!(sampled.contains(field), "{sampled}");
        }
    }

    /// Batch 45 (review 2026-08-30, F-L15-09): `db`, `sub` and `psub` are
    /// tracked state, so `CLIENT LIST`/`INFO` report them — RESP3 so the
    /// subscribed connection may still be inspected (Redis shape).
    #[test]
    fn client_info_reports_the_selected_db_and_subscription_counts() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let info = |cx: &mut ConnCx, store: &mut Keyspace| -> String {
            let reply = run(cx, store, &[b"CLIENT", b"INFO"]);
            let text = String::from_utf8(reply).expect("ascii");
            let body = text.strip_prefix('$').and_then(|t| t.split_once("\r\n")).expect("bulk").1;
            body.trim_end_matches("\r\n").to_string()
        };
        assert!(run(&mut cx, &mut store, &[b"HELLO", b"3"]).starts_with(b"%"));
        assert!(info(&mut cx, &mut store).contains(" db=0 sub=0 psub=0 "));
        assert_eq!(run(&mut cx, &mut store, &[b"SELECT", b"7"]), b"+OK\r\n");
        run(&mut cx, &mut store, &[b"SUBSCRIBE", b"a", b"b", b"c"]);
        let line = info(&mut cx, &mut store);
        assert!(line.contains(" db=7 sub=3 psub=0 "), "{line}");
        run(&mut cx, &mut store, &[b"PSUBSCRIBE", b"p*"]);
        run(&mut cx, &mut store, &[b"UNSUBSCRIBE", b"a"]);
        let line = info(&mut cx, &mut store);
        assert!(line.contains(" db=7 sub=2 psub=1 "), "{line}");
        assert_eq!(run(&mut cx, &mut store, &[b"INF.NS", b"USE", b"db3"]), b"+OK\r\n");
        let line = info(&mut cx, &mut store);
        assert!(line.contains(" db=3 sub=2 psub=1 "), "{line}");
        run(&mut cx, &mut store, &[b"PUNSUBSCRIBE"]);
        run(&mut cx, &mut store, &[b"UNSUBSCRIBE"]);
        let line = info(&mut cx, &mut store);
        assert!(line.contains(" db=3 sub=0 psub=0 "), "{line}");
    }

    #[test]
    fn client_name_and_kill_flow() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(run(&mut cx, &mut store, &[b"CLIENT", b"ID"]), b":1\r\n");
        // No name yet: null (Redis 8, oracle-pinned), not an empty bulk.
        assert_eq!(run(&mut cx, &mut store, &[b"CLIENT", b"GETNAME"]), b"$-1\r\n");
        assert_eq!(run(&mut cx, &mut store, &[b"CLIENT", b"SETNAME", b"worker-1"]), b"+OK\r\n");
        assert_eq!(run(&mut cx, &mut store, &[b"CLIENT", b"GETNAME"]), b"$8\r\nworker-1\r\n");
        let reply = run(&mut cx, &mut store, &[b"CLIENT", b"SETNAME", b"has space"]);
        assert!(reply.starts_with(b"-ERR Client names"), "{reply:?}");
        // Kill marks the registry; the plane sweeps it.
        assert_eq!(run(&mut cx, &mut store, &[b"CLIENT", b"KILL", b"ID", b"1"]), b":1\r\n");
        assert_eq!(cx.node.clients.borrow_mut().take_kill_requests(), vec![1]);
        assert_eq!(run(&mut cx, &mut store, &[b"CLIENT", b"KILL", b"ID", b"99"]), b":0\r\n");
        let list = run(&mut cx, &mut store, &[b"CLIENT", b"LIST"]);
        let text = String::from_utf8(list).expect("ascii");
        assert!(text.contains("id=1"), "{text}");
        assert!(text.contains("name=worker-1"), "{text}");
        assert!(text.contains("resp=2"), "{text}");
    }

    #[test]
    fn info_sections_filter() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        run(&mut cx, &mut store, &[b"SET", b"k", b"v"]);
        let all = String::from_utf8(run(&mut cx, &mut store, &[b"INFO"])).expect("ascii");
        for section in
            ["# Server", "# Clients", "# Memory", "# Stats", "# Replication", "# Keyspace"]
        {
            assert!(all.contains(section), "missing {section}: {all}");
        }
        assert!(all.contains("db0:keys=1,expires=0"), "{all}");
        let server_only =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"server"])).expect("ascii");
        assert!(server_only.contains("# Server"));
        assert!(!server_only.contains("# Memory"), "{server_only}");
    }

    #[cfg(feature = "doc")]
    #[test]
    fn info_stats_renders_the_maintenance_meters_counters() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let stats =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"stats"])).expect("ascii");
        // ADR-0227 D8: every counter the maintenance meter adds is rendered,
        // the cell's fold.
        for name in [
            "idx_meter_refused",
            "idx_prospect_refused",
            "idx_meter_removal_degraded",
            "idx_prune_counted",
            "idx_kept_struck",
            "idx_death_runs_cut",
            "idx_backfill_queued",
            // And what the last boot's reconciliation did (ADR-0250 D9).
            "idx_sidecar_reconcile_refs",
            "idx_sidecar_rows_removed",
        ] {
            assert!(stats.contains(&format!("\r\n{name}:0\r\n")), "missing {name}: {stats}");
        }
    }

    #[test]
    fn info_exposes_every_document_and_tripwire_domain() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(
            run(&mut cx, &mut store, &[b"JSON.SET", b"doc", b"$", br#"{"pad":"xxxxxxxx"}"#],),
            b"+OK\r\n"
        );
        let memory =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"memory"])).expect("ascii");
        for name in [
            "used_memory_doc_tape",
            "used_memory_doc_arena",
            "used_memory_doc_resident",
            "used_memory_doc_intern",
            "used_memory_doc_slack",
            "used_memory_doc_scratch",
            "used_memory_doc_path_cache",
            "used_memory_idx_tree",
            "used_memory_idx_slack",
            "used_memory_catalog_ns_retained",
            "docs_live",
        ] {
            assert!(memory.contains(&format!("{name}:")), "missing {name}: {memory}");
        }
        let tripwires =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"tripwires"])).expect("ascii");
        for name in inf_foundation::tripwire::ALL {
            let home =
                if *name == inf_foundation::tripwire::PROCESS_RSS { &memory } else { &tripwires };
            assert!(home.contains(&format!("{name}:")), "missing {name}: {home}");
        }
    }

    /// M3-S25 attribution fix: with a memory board wired, the memory
    /// section folds every cell's publication (`memory_scope:node`) — the
    /// serving cell fresh, peers from their last publish. Without one
    /// (bare harness), it renders and labels cell scope.
    #[test]
    fn info_memory_aggregates_across_cells_via_the_board() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(run(&mut cx, &mut store, &[b"SET", b"k", b"v"]), b"+OK\r\n");
        let bare =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"memory"])).expect("ascii");
        assert!(bare.contains("memory_scope:cell"), "{bare}");

        let board = std::sync::Arc::new(crate::control::MemoryBoard::new(2));
        board.slot(1).publish(crate::control::MemoryGauges {
            used_bytes: 1_000,
            docs_live: 41,
            ..Default::default()
        });
        cx.node.cell.set(0);
        *cx.node.memory_board.borrow_mut() = Some(std::sync::Arc::clone(&board));
        let noded =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"memory"])).expect("ascii");
        assert!(noded.contains("memory_scope:node"), "{noded}");
        assert!(noded.contains("docs_live:41"), "peer docs fold into the total: {noded}");
        // The serving cell published its own slot at render time: the
        // totals now exceed the peer's contribution alone.
        assert!(board.totals().used_bytes > 1_000, "serving cell published its slot");
    }

    /// Batch 57 (review 2026-08-30, the L05-02 DX row; ADR-0068 A2):
    /// `# Memory` renders the figure `maxmemory` compares against —
    /// `used_memory_pool`, the pool's logical bytes folded across cells
    /// like `used_memory`. A budgeted namespace's bytes are in
    /// `used_memory` and out of the pool; a peer's publication adds in.
    #[test]
    fn info_memory_renders_the_maxmemory_comparable() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        for i in 0..8u32 {
            let key = format!("db0:{i}");
            assert_eq!(
                run(&mut cx, &mut store, &[b"SET", key.as_bytes(), &[b'v'; 4096]]),
                b"+OK\r\n"
            );
        }
        store
            .ns_create(
                inf_store::NsSpec {
                    id: inf_store::NsId(16),
                    name: b"cache".to_vec(),
                    mode: inf_store::NsMode::Memory,
                    fsync: None,
                    policy: Some(EvictionPolicy::AllKeysRandom),
                    maxmemory: Some(64 << 20),
                    tier: None,
                    path_entries_max: None,
                },
                &census,
            )
            .expect("create");
        let mut cache = store.ns_store_mut(inf_store::NsId(16)).expect("registered");
        for i in 0..64u32 {
            let key = format!("c:{i}");
            cache.set(key.as_bytes(), &[b'v'; 4096], SetOptions::default(), Nanos(1)).expect("set");
        }
        let field = |text: &str, name: &str| -> u64 {
            text.lines()
                .find_map(|l| l.strip_prefix(name).and_then(|r| r.strip_prefix(':')))
                .unwrap_or_else(|| panic!("missing {name}: {text}"))
                .parse()
                .expect("u64")
        };
        let bare =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"memory"])).expect("ascii");
        let pool = field(&bare, "used_memory_pool");
        assert_eq!(pool, store.pool_used_bytes(), "{bare}");
        assert!(pool >= 8 * 4096, "db0 is in the pool: {bare}");
        assert!(pool < 64 * 4096, "the budgeted cache is out of the pool: {bare}");
        assert!(field(&bare, "used_memory") > pool + 64 * 4096, "used_memory keeps it: {bare}");

        let board = std::sync::Arc::new(crate::control::MemoryBoard::new(2));
        board
            .slot(1)
            .publish(crate::control::MemoryGauges { pool_used_bytes: 777, ..Default::default() });
        cx.node.cell.set(0);
        *cx.node.memory_board.borrow_mut() = Some(board);
        let noded =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"memory"])).expect("ascii");
        assert_eq!(field(&noded, "used_memory_pool"), pool + 777, "node fold: {noded}");
    }

    /// Batch 57 (review 2026-08-30, F-L05-03): the M1-S05 `expiry_debt`
    /// backlog renders in `# Stats` as `expiry_debt_ms` — the worst wheel
    /// debt across every store of the serving cell, whether or not the
    /// last slice reached it (pre-fix the figure was plane-internal and
    /// folded only the stores the slice ran).
    #[test]
    fn info_stats_renders_the_expiry_debt() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let idle =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"stats"])).expect("ascii");
        assert!(idle.contains("expiry_debt_ms:0\r\n"), "{idle}");
        // A deadline long past on db3, never ticked: the harness renders at
        // `now = 1 ns`, so arm at 0 ms and read the debt from a later now.
        let opts = SetOptions { expire: SetExpire::At(Nanos(0)), ..SetOptions::default() };
        store.db_mut(3).set(b"stale", b"v", opts, Nanos(0)).expect("set");
        let later = Nanos(5_000 * 1_000_000);
        assert_eq!(store.expiry_lag_ms(later), 5_000);
        let mut out = ReplyStream::new(Vec::new());
        let mut w = RespWriter::new(out.open(), Protocol::Resp2);
        info(&[b"INFO".as_slice(), b"stats"][..], &store, &cx.node, later, &mut w);
        let text = String::from_utf8(out.into_vec()).expect("ascii");
        assert!(text.contains("expiry_debt_ms:5000\r\n"), "{text}");
    }

    /// M4-S03/S13 degenerate-case contract, as an operator sees it: on a
    /// memory-mode node the section renders in full and **every**
    /// `tiering_*` field is identically zero, with no per-namespace line
    /// at all. `inf-bench`'s m4 tripwire reads only the fields its own list
    /// names, so a field outside that list, such as `tiering_write_replans`,
    /// breaks this test and not the gate.
    #[test]
    fn info_tiering_is_all_zero_without_a_tiered_namespace() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        run(&mut cx, &mut store, &[b"SET", b"k", b"v"]);
        let text =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"tiering"])).expect("ascii");
        assert!(text.contains("# Tiering"), "{text}");
        for line in text.lines().filter(|l| l.starts_with("tiering_")) {
            let (name, value) = line.split_once(':').expect("key:value shape");
            assert_eq!(value, "0", "{name} must be identically zero on a memory-mode node");
        }
        for name in [
            "tiering_user_bytes",
            "tiering_wal_bytes",
            "tiering_flush_bytes",
            "tiering_compaction_bytes",
            "tiering_written_bytes",
            // M4-S16: a cell with no tiered namespace has no ratio to
            // report and nothing that cannot answer — both read zero for
            // the same structural reason as the counters.
            "tiering_write_amp_milli_max",
            "tiering_write_amp_undefined_ns",
            // C2′ (review of 2026-08-30): no table, no cold reads to
            // fail — and zero in any healthy tiered run too.
            "tiering_cold_read_errors",
            // F-L06-03: no table, no write to replan.
            "tiering_write_replans",
            // F-L03-04: no table, no walk to trail a checkpoint.
            "tiering_walk_behind",
            // M4-S17 (ADR-0061 D8): no table, no extents — the blob leg
            // reads zero for the same structural reason.
            "tiering_blob_user_bytes",
            "tiering_blob_bytes",
            "tiering_blob_extents_live",
            "tiering_blob_extents_created",
            "tiering_blob_extents_reclaimed",
            "tiering_blob_reclaim_slices",
            "tiering_blob_rmw_ops",
            // M4-S18: the blob ratio aggregates and the reclaim backlog
            // observables — zero without a table, zero at quiescence.
            "tiering_blob_write_amp_milli_max",
            "tiering_blob_write_amp_undefined_ns",
            "tiering_blob_reclaimable",
            "tiering_blob_reclaim_deferred",
            // ADR-0096: no table, no boot sweep — structurally zero.
            "tiering_blob_quarantined",
            "tiering_blob_quarantine_revived",
            // No table, no write or move that waits for room.
            "tiering_room_needs",
            "tiering_stall_seals",
            // No table, no file that a long record holds.
            "tiering_long_kept",
            // No table, no emptied file that waits for a landing.
            "tiering_disk_waiting_bytes",
            // No boot of one gave a stored record an extent.
            "tiering_long_to_extent",
            // Nor one whose dead bytes a crash left uncounted.
            "tiering_measured_bytes",
            "tiering_measure_passed",
            "tiering_measure_disagreed",
            // M4.5-S30 (ADR-0085 D6): no table, no promotion path — the
            // read-promotion observables and the filter's L5 term read
            // zero for the same structural reason.
            "tiering_promotions",
            "tiering_promoted_bytes",
            "tiering_promote_first_touch",
            "tiering_promote_skip_window",
            "tiering_promote_skip_long",
            "tiering_promote_skip_pinned",
            "tiering_promote_skip_disk",
            "tiering_promote_skip_stale",
            "tiering_promote_skip_cap",
            "tiering_promote_filter_bytes",
            // M4.5-S37 (ADR-0093 D8): no table, no tickets.
            "tiering_shadow_enabled",
            "tiering_shadow_reconcile_paused",
            "tiering_shadow_created",
            "tiering_shadow_pending",
            "tiering_shadow_pinned_bytes",
            "tiering_shadow_fallback_pin",
            "tiering_shadow_fallback_fence",
            "tiering_shadow_fallback_ticketed",
            "tiering_shadow_verified_pending",
            "tiering_shadow_dbsize_drains",
            "tiering_shadow_dbsize_fence",
            "tiering_shadow_rebuild_reads",
            "tiering_shadow_scan_twins_emitted",
            "tiering_shadow_bytes",
        ] {
            assert!(text.contains(&format!("{name}:0")), "missing {name}: {text}");
        }
    }

    /// M4-S13: a tiered namespace publishes its watermarks, its budget,
    /// and its four write counters on one `tiering_ns<id>:` line, and the
    /// cell aggregate is the exact sum of those lines.
    #[test]
    fn info_tiering_renders_per_namespace_watermarks_and_write_counters() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        use inf_store::{AddressSpaceConfig, DemotionConfig, KeyHasher, LogicalAddr, NsId};

        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let ns = NsId(17);
        let demote = DemotionConfig::for_budget(1 << 20, 4 << 10);
        assert!(
            store
                .materialize_tiered(
                    ns,
                    AddressSpaceConfig {
                        reserve_bytes: demote.ring_reserve_bytes().expect("valid budget"),
                        page_bytes: 4 << 10,
                        life_origin: LogicalAddr::ZERO,
                    },
                    demote,
                    64,
                    &census,
                )
                .is_ok()
        );
        let table = store.tiered_store_mut(ns).expect("materialized");
        table.insert(b"key", b"value", KeyHasher::default().hash(b"key")).expect("fits");

        let text =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"tiering"])).expect("ascii");
        let line = text
            .lines()
            .find(|l| l.starts_with("tiering_ns17:"))
            .expect("the tiered namespace has a line");
        for field in
            ["head=", "flushed=", "ro_boundary=", "tail=", "committed_bytes=", "budget_bytes="]
        {
            assert!(line.contains(field), "missing {field}: {line}");
        }
        // `key` + `value` = 8 user bytes, charged at the record boundary
        // — not the encoded record length, not the wire bytes.
        assert!(line.contains("user_bytes=8"), "{line}");
        assert!(line.contains("wal_bytes=0"), "no WAL record was staged: {line}");
        assert!(text.contains("tiering_user_bytes:8"), "the aggregate sums the lines: {text}");
        assert!(text.contains("tiering_tables:1"), "{text}");
    }

    /// v0.4.0-alpha instrument fix: with a tiered namespace live, the
    /// RAM-hit percentile fields render **absent**, replaced by a named
    /// disclosure — the loop clock cannot resolve a command that never
    /// suspends, so numbers here would be silent zeros the M4 §7 gate
    /// could "pass" on. On a memory-mode node the fields stay literal
    /// zero (the §3.3 degenerate contract, asserted above).
    #[test]
    fn info_tiering_ram_hit_split_renders_absent_not_zero_when_tiered() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        use inf_store::{AddressSpaceConfig, DemotionConfig, LogicalAddr, NsId};

        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let ns = NsId(23);
        let demote = DemotionConfig::for_budget(1 << 20, 4 << 10);
        assert!(
            store
                .materialize_tiered(
                    ns,
                    AddressSpaceConfig {
                        reserve_bytes: demote.ring_reserve_bytes().expect("valid budget"),
                        page_bytes: 4 << 10,
                        life_origin: LogicalAddr::ZERO,
                    },
                    demote,
                    64,
                    &census,
                )
                .is_ok()
        );
        let text =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"tiering"])).expect("ascii");
        for absent in
            ["tiering_ram_hit_p50_us:", "tiering_ram_hit_p99_us:", "tiering_ram_hit_p999_us:"]
        {
            assert!(!text.contains(absent), "{absent} must be absent, not zero: {text}");
        }
        assert!(text.contains("tiering_ram_hit_split:unmeasured-iteration-clock"), "{text}");
        // The cold half of the split still renders numerically.
        assert!(text.contains("tiering_cold_p99_us:"), "{text}");
        // The appended shaping counters render beside the cold family
        // (v0.4.0-alpha instrument fix: pool-sizing stalls and typed
        // enqueue refusals were invisible in soak artifacts).
        assert!(text.contains("cold_pool_dry:0"), "{text}");
        assert!(text.contains("cold_queue_full:0"), "{text}");
        // The cold host's delivery and identity gauges render beside them.
        for field in [
            "cold_delivery_work:0",
            "cold_delivery_work_turn_max:0",
            "cold_delivery_pending_members:0",
            "cold_delivery_pending_windows:0",
            "cold_delivery_delay_p99_us:0",
            "cold_receipt_foreign:0",
            "cold_link_stale:0",
            "cold_identity_exhausted:0",
            "cold_identity_pairs_used:0",
            "cold_gate_full:0",
        ] {
            assert!(text.contains(field), "{field}: {text}");
        }
    }

    /// v0.4.0-alpha instrument fix: the typed `-BUSY` staging-admission
    /// refusals surface in `INFO persistence` — the late check
    /// stages nothing, so no other counter records them (the
    /// 24 h soak took 31 M with no server-side trace).
    #[test]
    fn info_persistence_renders_admission_busy_refusals() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        cx.node.log_admission_busy.set(31_260_000);
        let text =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"persistence"])).expect("ascii");
        assert!(text.contains("log_admission_busy:31260000"), "{text}");
    }

    /// The checkpoints that disk pressure began show in `INFO persistence`, with
    /// what is left of the pause to the next (ADR-0236 A2.3).
    #[test]
    fn info_persistence_renders_the_pressure_checkpoints() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let stats = crate::ckpt::PressureStats { requests: 7, attempts: 5, aborts: 2, wait_ms: 31 };
        cx.node.ckpt_pressure.set(stats);
        let text =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"persistence"])).expect("ascii");
        let want = "ckpt_pressure_requests:7\r\nckpt_pressure_attempts:5\r\n\
                    ckpt_pressure_aborts:2\r\nckpt_pressure_wait_ms:31\r\n";
        assert!(text.contains(want), "{text}");
    }

    /// v0.4.0-alpha RSS-attribution gauges: the recycle-pool residency
    /// fields render in the tripwires section beside the other
    /// byte-attribution observables.
    #[test]
    fn info_tripwires_renders_recycle_pool_bytes() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        cx.node.reply_pool_bytes.set(4096 * 100);
        cx.node.cmd_pool_bytes.set(4096 * 7);
        cx.node.cold_pool_bytes.set(1 << 24);
        let text =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"tripwires"])).expect("ascii");
        assert!(text.contains("reply_pool_bytes:409600"), "{text}");
        assert!(text.contains("cmd_pool_bytes:28672"), "{text}");
        assert!(text.contains("cold_pool_bytes:16777216"), "{text}");
    }

    /// M4-S16: the per-namespace line carries the write-amplification
    /// ratio in milli-units, the cell aggregate is the **maximum** of
    /// those (never a blend), and a namespace that wrote bytes while
    /// admitting none says `undefined` and is counted rather than
    /// averaged away.
    #[test]
    fn info_tiering_reports_write_amplification_per_namespace() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        use inf_log::{LogGeometry, MutationEffect, StagingRing};
        use inf_store::{AddressSpaceConfig, DemotionConfig, KeyHasher, LogicalAddr, NsId};

        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut ring = StagingRing::new(LogGeometry::default());
        for id in [7u32, 9u32] {
            let ns = NsId(id);
            let demote = DemotionConfig::for_budget(1 << 20, 4 << 10);
            assert!(
                store
                    .materialize_tiered(
                        ns,
                        AddressSpaceConfig {
                            reserve_bytes: demote.ring_reserve_bytes().expect("valid budget"),
                            page_bytes: 4 << 10,
                            life_origin: LogicalAddr::ZERO,
                        },
                        demote,
                        64,
                        &census,
                    )
                    .is_ok()
            );
        }
        // ns 7 admits user bytes and stages their WAL records: a measured
        // ratio. ns 9 stages a delete's WAL record and admits nothing:
        // unbounded, which is the arm a blended average would erase.
        let table = store.tiered_store_mut(NsId(7)).expect("materialized");
        let value = [0x41u8; 64];
        for i in 0..4u32 {
            let key = format!("k{i}");
            let effect =
                MutationEffect::StringSet { ns: NsId(7), key: key.as_bytes(), value: &value };
            table.stage_wal(&mut ring, &effect).expect("frame has room");
            table
                .insert(key.as_bytes(), &value, KeyHasher::default().hash(key.as_bytes()))
                .expect("fits");
        }
        let measured = table.write_accounting();
        let expect_milli =
            measured.write_amplification().milli().expect("user bytes were admitted");
        let table = store.tiered_store_mut(NsId(9)).expect("materialized");
        table
            .stage_wal(&mut ring, &MutationEffect::Delete { ns: NsId(9), key: b"gone" })
            .expect("frame has room");

        let text =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"tiering"])).expect("ascii");
        let ns7 = text.lines().find(|l| l.starts_with("tiering_ns7:")).expect("ns 7 line");
        let ns9 = text.lines().find(|l| l.starts_with("tiering_ns9:")).expect("ns 9 line");
        assert!(expect_milli > 1_000, "WAL bytes exceed user bytes: {expect_milli}");
        assert!(ns7.contains(&format!("write_amp_milli={expect_milli}")), "{ns7}");
        assert!(ns9.contains("write_amp_milli=undefined"), "no denominator: {ns9}");
        assert!(
            text.contains(&format!("tiering_write_amp_milli_max:{expect_milli}")),
            "the aggregate is the worst measured namespace: {text}"
        );
        assert!(
            text.contains("tiering_write_amp_undefined_ns:1"),
            "the unbounded namespace is counted, not averaged: {text}"
        );
    }

    /// ADR-0102 D1/D2 (review of 2026-08-30, H0 / F-L06-01): the parser
    /// derives an absent `BLOB-THRESHOLD` from the ring the budget
    /// reserves (in any key order), honours an explicit one, and the
    /// gauntlet refuses both a sub-floor budget and an over-bound
    /// explicit threshold — typed, at the surface, never a cell panic.
    #[test]
    fn inf_ns_create_derives_the_blob_threshold_and_refuses_the_ring_floor() {
        let tier = |argv: &[&[u8]]| parse_ns_create(argv).expect("parses").tier.expect("tiered");
        // Budget-only: a quarter of the 8 MiB ring.
        let spec = tier(&[b"INF.NS", b"CREATE", b"t", b"MODE", b"durable", b"MEM-BUDGET", b"4mb"]);
        assert_eq!(spec.blob_threshold_bytes, 2 << 20);
        assert!(spec.validate().is_ok());
        // Key order does not matter: the derivation runs after the loop.
        let spec = tier(&[
            b"INF.NS",
            b"CREATE",
            b"t",
            b"MODE",
            b"durable",
            b"MAINTAIN-SLICE",
            b"64kb",
            b"MEM-BUDGET",
            b"4mb",
        ]);
        assert_eq!(spec.ring_bytes(), Some(8 << 20), "4 MiB + 64 KiB rounds up to 8 MiB");
        assert_eq!(spec.blob_threshold_bytes, 2 << 20);
        // A large budget keeps the ADR-0061 default.
        let spec = tier(&[b"INF.NS", b"CREATE", b"t", b"MODE", b"durable", b"MEM-BUDGET", b"64mb"]);
        assert_eq!(spec.blob_threshold_bytes, 1 << 24);
        // Explicit values are kept verbatim — legal or not; the gauntlet
        // decides at registration.
        let spec = tier(&[
            b"INF.NS",
            b"CREATE",
            b"t",
            b"MODE",
            b"durable",
            b"BLOB-THRESHOLD",
            b"64kb",
            b"MEM-BUDGET",
            b"4mb",
        ]);
        assert_eq!(spec.blob_threshold_bytes, 64 << 10);
        assert!(spec.validate().is_ok());
        let spec = tier(&[
            b"INF.NS",
            b"CREATE",
            b"t",
            b"MODE",
            b"durable",
            b"MEM-BUDGET",
            b"4mb",
            b"BLOB-THRESHOLD",
            b"16mb",
        ]);
        assert_eq!(spec.blob_threshold_bytes, 1 << 24);
        let err = spec.validate().expect_err("16 MiB threshold in an 8 MiB ring");
        assert!(err.starts_with("BLOB-THRESHOLD exceeds"), "{err}");
        // The H0 budgets: the floor rule, typed.
        for budget in [&b"64kb"[..], b"256kb", b"512kb", b"1mb", b"2mb"] {
            let spec =
                tier(&[b"INF.NS", b"CREATE", b"t", b"MODE", b"durable", b"MEM-BUDGET", budget]);
            let err = spec.validate().expect_err("sub-floor budget");
            assert!(
                err.starts_with("MEM-BUDGET + MAINTAIN-SLICE must reserve at least 4mb"),
                "{err}"
            );
        }
        assert!(
            tier(&[b"INF.NS", b"CREATE", b"t", b"MODE", b"durable", b"MEM-BUDGET", b"3mb"])
                .validate()
                .is_ok()
        );
    }

    /// M4-S19 (ADR-0062): the `INF.NS` tiering surface — the D1 rule
    /// (tier keys require MODE durable + MEM-BUDGET), the D8 `USE`
    /// refusal, `SET` hot-reload with the CreateOnly refusals, and the
    /// tier block read back through `INF.NS INFO`.
    #[test]
    fn inf_ns_tiering_surface() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        // Tier keys without MEM-BUDGET refuse typed (the discriminator).
        let r = run(
            &mut cx,
            &mut store,
            &[b"INF.NS", b"CREATE", b"t", b"MODE", b"durable", b"DISK-BUDGET", b"1gb"],
        );
        assert!(r.starts_with(b"-ERR tiering keys require MEM-BUDGET"), "{r:?}");
        // MEM-BUDGET on MODE memory hits the D1 registry rule.
        let r = run(&mut cx, &mut store, &[b"INF.NS", b"CREATE", b"t", b"MEM-BUDGET", b"64mb"]);
        assert!(
            r.starts_with(b"-ERR tiering keys (MEM-BUDGET ...) apply to MODE durable"),
            "{r:?}"
        );
        // A tiered durable create parses, then hits the planeless
        // durable refusal — the node runtime owns real creation.
        let r = run(
            &mut cx,
            &mut store,
            &[b"INF.NS", b"CREATE", b"t", b"MODE", b"durable", b"MEM-BUDGET", b"64mb"],
        );
        assert!(r.starts_with(b"-ERR durable namespaces need the node runtime"), "{r:?}");

        // Materialize through the spec path (the node path's effect) and
        // drive the rest of the surface against it.
        let tier = TierSpec::for_budget(8 << 20);
        store
            .ns_create(
                NsSpec {
                    id: inf_store::NsId(16),
                    name: b"tiered".to_vec(),
                    mode: NsMode::Durable,
                    fsync: None,
                    policy: None,
                    maxmemory: None,
                    tier: Some(tier),
                    path_entries_max: None,
                },
                &census,
            )
            .expect("create");
        // M4-S26: the D8 refusal is lifted — USE succeeds; the planeless
        // exec fallback still refuses data commands (plane-resident).
        let r = run(&mut cx, &mut store, &[b"INF.NS", b"USE", b"tiered"]);
        assert_eq!(r, b"+OK\r\n");
        cx.ns = crate::exec::ConnNamespace::Default;
        let r =
            run(&mut cx, &mut store, &[b"INF.NS", b"SET", b"tiered", b"MUTABLE-FRACTION", b"300"]);
        assert_eq!(r, b"+OK\r\n");
        assert_eq!(
            store.tiered_store_mut(inf_store::NsId(16)).expect("table").demotion().mutable_permille,
            300,
            "hot reload reached the table"
        );
        let r =
            run(&mut cx, &mut store, &[b"INF.NS", b"SET", b"tiered", b"TIER-IO-MODE", b"buffered"]);
        assert!(r.starts_with(b"-ERR TIER-IO-MODE is create-only"), "{r:?}");
        let r = run(
            &mut cx,
            &mut store,
            &[b"INF.NS", b"SET", b"tiered", b"COMPACTION-DEAD-RATIO", b"10"],
        );
        assert!(r.starts_with(b"-ERR COMPACTION-DEAD-RATIO is 50..=100"), "{r:?}");
        // INFO reads the whole tier block back, key for key.
        let r = run(&mut cx, &mut store, &[b"INF.NS", b"INFO", b"tiered"]);
        let text = String::from_utf8_lossy(&r);
        for field in [
            "mem-budget",
            "disk-budget",
            "mutable-fraction",
            "cold-read-qd",
            "compaction-dead-ratio",
            "blob-threshold",
            "tier-io-mode",
            "tail-stall-timeout",
            "inline-record-max",
        ] {
            assert!(text.contains(field), "missing {field}: {text}");
        }
        assert!(text.contains("300"), "the reloaded fraction renders: {text}");
        // ADR-0068 D1: the pressure keys refuse on a tiered namespace with
        // the one-budget-authority error, at SET like at CREATE.
        let r = run(&mut cx, &mut store, &[b"INF.NS", b"SET", b"tiered", b"MAXMEMORY", b"1mb"]);
        assert!(r.starts_with(b"-ERR MAXMEMORY does not apply to tiered namespaces"), "{r:?}");
    }

    /// The text `INF.NS CREATE … PATH-ENTRIES-MAX` refuses (ADR-0244 D6).
    const PEM_RANGE: &[u8] = b"-ERR invalid PATH-ENTRIES-MAX value (1 to 4194304)\r\n";

    /// `INF.NS INFO name`'s last pair, if it is `path-entries-max`.
    fn info_limit(cx: &mut ConnCx, ks: &mut Keyspace, name: &[u8]) -> Option<String> {
        let info = String::from_utf8(run(cx, ks, &[b"INF.NS", b"INFO", name])).expect("text");
        let lines: Vec<&str> = info.split("\r\n").collect();
        let at = lines.iter().rposition(|line| *line == "path-entries-max")?;
        assert_eq!(at + 3, lines.len() - 1, "the pair is the map's last: {info:?}");
        Some(lines[at + 2].to_string())
    }

    /// ADR-0244 D2 and D6, the parse: 1 to 4194304 is held, `+5` and `05`
    /// read as 5, a key given twice holds its last value; any other text
    /// answers the range line and creates nothing. `INFO` shows the limit
    /// last where it was set, and nothing where it was not.
    #[test]
    fn inf_ns_create_holds_a_path_entry_limit_in_range() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut ks = Keyspace::new(StoreConfig::default(), &census);
        let ceiling = inf_store::NS_PATH_ENTRIES_MAX;
        let refused: [&[u8]; 11] = [
            b"0",
            b"4194305",
            b"4294967296",
            b"18446744073709551615",
            b"18446744073709551616",
            b"-1",
            b"abc",
            b"",
            b"\xff\xfe",
            b"1.5",
            b" 5",
        ];
        for value in refused {
            let argv: [&[u8]; 5] = [b"INF.NS", b"CREATE", b"lim", b"PATH-ENTRIES-MAX", value];
            let reply = run(&mut cx, &mut ks, &argv);
            assert_eq!(reply, PEM_RANGE, "{value:?} is refused at the parse");
            assert!(ks.ns_get(b"lim").is_none(), "{value:?}: nothing is created");
        }
        // The loop answers its first error: MODE's, before the range's.
        let argv: [&[u8]; 7] =
            [b"INF.NS", b"CREATE", b"lim", b"MODE", b"x", b"PATH-ENTRIES-MAX", b"0"];
        assert!(run(&mut cx, &mut ks, &argv).starts_with(b"-ERR unknown namespace mode"));
        let held = [
            (b"1".as_slice(), 1),
            (b"4194303", ceiling - 1),
            (b"4194304", ceiling),
            (b"+5", 5),
            (b"05", 5),
        ];
        for (at, (value, entries)) in held.into_iter().enumerate() {
            let name = format!("lim{at}");
            let argv = [b"INF.NS", b"CREATE", name.as_bytes(), b"path-entries-max", value];
            assert_eq!(run(&mut cx, &mut ks, &argv), b"+OK\r\n", "{value:?}");
            let spec = ks.ns_get(name.as_bytes()).expect("created");
            assert_eq!(spec.path_entries_max.map(PathEntriesMax::get), Some(entries));
            let shown = info_limit(&mut cx, &mut ks, name.as_bytes());
            assert_eq!(shown, Some(entries.to_string()));
        }
        let twice: [&[u8]; 7] =
            [b"INF.NS", b"CREATE", b"twice", b"PATH-ENTRIES-MAX", b"9", b"PATH-ENTRIES-MAX", b"7"];
        assert_eq!(run(&mut cx, &mut ks, &twice), b"+OK\r\n");
        assert_eq!(info_limit(&mut cx, &mut ks, b"twice"), Some("7".to_string()));
        let twice_refused: [&[u8]; 7] =
            [b"INF.NS", b"CREATE", b"t2", b"PATH-ENTRIES-MAX", b"9", b"PATH-ENTRIES-MAX", b"0"];
        assert_eq!(run(&mut cx, &mut ks, &twice_refused), PEM_RANGE);
        assert_eq!(run(&mut cx, &mut ks, &[b"INF.NS", b"CREATE", b"open"]), b"+OK\r\n");
        assert_eq!(info_limit(&mut cx, &mut ks, b"open"), None, "no key, no pair");
        assert_eq!(ks.ns_get(b"open").expect("created").path_entries_max, None);
    }

    /// ADR-0244 D4: `INF.NS SET` refuses the key at any key position on a
    /// memory, a durable and a tiered namespace alike, with the one
    /// create-only line, and changes nothing.
    #[test]
    fn inf_ns_set_refuses_the_path_entry_limit_on_every_mode() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut ks = Keyspace::new(StoreConfig::default(), &census);
        let argv: [&[u8]; 5] = [b"INF.NS", b"CREATE", b"mem", b"PATH-ENTRIES-MAX", b"64"];
        assert_eq!(run(&mut cx, &mut ks, &argv), b"+OK\r\n");
        let limit = PathEntriesMax::new(64);
        let spec = |id: u32, name: &[u8], fsync, tier| NsSpec {
            id: inf_store::NsId(id),
            name: name.to_vec(),
            mode: NsMode::Durable,
            fsync,
            policy: None,
            maxmemory: None,
            tier,
            path_entries_max: limit,
        };
        let durable = spec(30, b"dur", Some(inf_store::FsyncClass::Everysec), None);
        ks.ns_create(durable, &census).expect("durable");
        let tiered = spec(31, b"tier", None, Some(TierSpec::for_budget(8 << 20)));
        ks.ns_create(tiered, &census).expect("tiered");
        let line = b"-ERR PATH-ENTRIES-MAX is create-only (ADR-0244 D4 \xe2\x80\x94 drop and \
                     recreate to change it)\r\n";
        for name in [b"mem".as_slice(), b"dur", b"tier"] {
            for argv in [
                [b"INF.NS".as_slice(), b"SET", name, b"PATH-ENTRIES-MAX", b"32", b"", b""],
                [b"INF.NS", b"SET", name, b"path-entries-max", b"4194304", b"", b""],
                [b"INF.NS", b"SET", name, b"MAXMEMORY", b"1mb", b"PATH-ENTRIES-MAX", b"1"],
                [b"INF.NS", b"SET", name, b"COLD-READ-QD", b"8", b"PATH-ENTRIES-MAX", b"0"],
            ] {
                let argv = if argv[5].is_empty() { &argv[..5] } else { &argv[..] };
                let reply = run(&mut cx, &mut ks, argv);
                let shown = String::from_utf8_lossy(&reply).into_owned();
                assert_eq!(reply, line, "the create-only line: {argv:?} answered {shown}");
                let held = ks.ns_get(name).expect("registered").path_entries_max;
                assert_eq!(held, limit, "v unchanged");
            }
        }
        // The class's one spelling: TIER-IO-MODE's refusal has its shape.
        let argv: [&[u8]; 5] = [b"INF.NS", b"SET", b"tier", b"TIER-IO-MODE", b"direct"];
        let tier_line = b"-ERR TIER-IO-MODE is create-only (ADR-0062 D3 \xe2\x80\x94 drop and \
                          recreate to change it)\r\n";
        assert_eq!(run(&mut cx, &mut ks, &argv), tier_line);
    }

    /// M4-S27 (ADR-0068 D3): the `INF.NS` memory-pressure surface —
    /// `MAXMEMORY`/`EVICTION` hot-reload on memory namespaces (with the
    /// `inherit`/`0` reset vocabulary `INF.NS INFO` displays), typed
    /// refusals on durable namespaces and for tier keys on memory ones.
    #[test]
    fn inf_ns_memory_pressure_surface() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let r = run(
            &mut cx,
            &mut store,
            &[b"INF.NS", b"CREATE", b"cache", b"EVICTION", b"allkeys-random"],
        );
        assert_eq!(r, b"+OK\r\n");
        let r = run(
            &mut cx,
            &mut store,
            &[b"INF.NS", b"SET", b"cache", b"MAXMEMORY", b"1mb", b"EVICTION", b"allkeys-lru"],
        );
        assert_eq!(r, b"+OK\r\n");
        let r = run(&mut cx, &mut store, &[b"INF.NS", b"INFO", b"cache"]);
        let text = String::from_utf8_lossy(&r).into_owned();
        assert!(text.contains("allkeys-lru"), "{text}");
        assert!(text.contains("1048576"), "{text}");
        let ns = store.ns_get(b"cache").expect("registered").id;
        let _ = store.ns_store_mut(ns);
        assert!(store.ns_free_for_write(ns, Nanos(1)).is_some(), "budget gate armed");
        // `inherit` / `0` return the knobs to the node config.
        let r = run(
            &mut cx,
            &mut store,
            &[b"INF.NS", b"SET", b"cache", b"MAXMEMORY", b"0", b"EVICTION", b"inherit"],
        );
        assert_eq!(r, b"+OK\r\n");
        assert!(store.ns_free_for_write(ns, Nanos(1)).is_none(), "budget gate disarmed");
        let r = run(&mut cx, &mut store, &[b"INF.NS", b"INFO", b"cache"]);
        let text = String::from_utf8_lossy(&r).into_owned();
        assert!(text.contains("inherit"), "{text}");
        // Tier keys on a memory namespace answer the create-time rule.
        let r = run(&mut cx, &mut store, &[b"INF.NS", b"SET", b"cache", b"MEM-BUDGET", b"8mb"]);
        assert!(r.starts_with(b"-ERR not a tiered namespace"), "{r:?}");
        // Durable namespaces refuse both keys typed (planeless memory-only
        // CREATE means the durable entry registers directly).
        store
            .ns_create(
                NsSpec {
                    id: inf_store::NsId(31),
                    name: b"ledger".to_vec(),
                    mode: NsMode::Durable,
                    fsync: None,
                    policy: None,
                    maxmemory: None,
                    tier: None,
                    path_entries_max: None,
                },
                &census,
            )
            .expect("create");
        let r = run(&mut cx, &mut store, &[b"INF.NS", b"SET", b"ledger", b"MAXMEMORY", b"1mb"]);
        assert!(r.starts_with(b"-ERR durable namespaces do not evict"), "{r:?}");
    }

    /// M4-S18 (ADR-0061 D8): the per-namespace line splits the blob leg
    /// out as its own ratio — `blob_bytes / blob_user_bytes`, ≈ 1× by
    /// construction — and the cell aggregate is that ratio's maximum,
    /// never a fold into the record ratio (a byte written once is
    /// counted in exactly one leg).
    #[test]
    fn info_tiering_splits_the_blob_write_amplification_leg() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        use std::path::Path;

        use inf_log::TierIoMode;
        use inf_log::blob::{ExtentId, ExtentWriter};
        use inf_log::fs::mem::MemFs;
        use inf_store::{AddressSpaceConfig, DemotionConfig, KeyHasher, LogicalAddr, NsId};

        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let ns = NsId(21);
        let demote = DemotionConfig::for_budget(1 << 20, 4 << 10);
        assert!(
            store
                .materialize_tiered(
                    ns,
                    AddressSpaceConfig {
                        reserve_bytes: demote.ring_reserve_bytes().expect("valid budget"),
                        page_bytes: 4 << 10,
                        life_origin: LogicalAddr::ZERO,
                    },
                    demote,
                    64,
                    &census,
                )
                .is_ok()
        );
        let fs = MemFs::new();
        let value = vec![0x42u8; 9_000];
        let mut w = ExtentWriter::create(
            &fs,
            Path::new("shard-0"),
            ExtentId(1),
            0,
            ns,
            value.len() as u64,
            TierIoMode::Buffered,
        )
        .expect("create extent");
        w.append_chunk(&value).expect("chunk");
        let sealed = w.finish().expect("finish");
        let table = store.tiered_store_mut(ns).expect("materialized");
        table.note_blob_bytes(sealed.device_bytes());
        table
            .insert_extent(b"blob-key", KeyHasher::default().hash(b"blob-key"), &sealed)
            .expect("fits");
        let expect_milli = table
            .write_accounting()
            .blob_write_amplification()
            .milli()
            .expect("blob bytes were admitted");
        assert!(expect_milli > 1_000, "device bytes exceed value bytes: {expect_milli}");

        let text =
            String::from_utf8(run(&mut cx, &mut store, &[b"INFO", b"tiering"])).expect("ascii");
        let line = text.lines().find(|l| l.starts_with("tiering_ns21:")).expect("ns line");
        assert!(line.contains("blob_user_bytes=9000"), "{line}");
        assert!(line.contains(&format!("blob_write_amp_milli={expect_milli}")), "{line}");
        assert!(
            text.contains(&format!("tiering_blob_write_amp_milli_max:{expect_milli}")),
            "the aggregate is the worst blob namespace: {text}"
        );
        assert!(
            text.contains("tiering_blob_write_amp_undefined_ns:0"),
            "a namespace with blob activity has a denominator: {text}"
        );
    }

    #[test]
    fn command_introspection_shapes() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let count = run(&mut cx, &mut store, &[b"COMMAND", b"COUNT"]);
        // ADR-0115: the three INTERNAL rows are not a client surface.
        let visible = inf_wire::COMMANDS.iter().filter(|m| !m.flags.contains(CmdFlags::INTERNAL));
        assert_eq!(count, format!(":{}\r\n", visible.count()).into_bytes());
        assert_eq!(count, format!(":{}\r\n", inf_wire::COMMANDS.len() - 3).into_bytes());
        let getkeys = run(
            &mut cx,
            &mut store,
            &[b"COMMAND", b"GETKEYS", b"MSET", b"k1", b"v1", b"k2", b"v2"],
        );
        assert_eq!(getkeys, b"*2\r\n$2\r\nk1\r\n$2\r\nk2\r\n");
        let nokeys = run(&mut cx, &mut store, &[b"COMMAND", b"GETKEYS", b"PING"]);
        assert!(nokeys.starts_with(b"-ERR The command has no key arguments"), "{nokeys:?}");
        // ADR-0104: the subcommand-scoped row is the routing truth GETKEYS
        // reports (Redis's keyless DEBUG row is the recorded deviation);
        // the keyless DEBUG subcommands stay keyless.
        let debug_object =
            run(&mut cx, &mut store, &[b"COMMAND", b"GETKEYS", b"DEBUG", b"OBJECT", b"k"]);
        assert_eq!(debug_object, b"*1\r\n$1\r\nk\r\n");
        let debug_sleep =
            run(&mut cx, &mut store, &[b"COMMAND", b"GETKEYS", b"DEBUG", b"SLEEP", b"0.5"]);
        assert!(
            debug_sleep.starts_with(b"-ERR The command has no key arguments"),
            "{debug_sleep:?}"
        );
    }
    /// Review 2026-08-30 F-L15-02 (batch 51, ADR-0124 D5): `run_id` is a
    /// node identity — 40 hex digits, the same value before and after a
    /// `RANDOMKEY` (pre-fix it was the RANDOMKEY RNG cursor, 32 digits),
    /// Batch 61: `process_id` renders the pid assembly set — the identity
    /// a harness checks its spawned child against (a foreign node on the
    /// same port answers `PING` just as well).
    #[test]
    fn process_id_renders_the_assembled_pid() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        cx.node.process_id.set(424_242);
        let reply = run(&mut cx, &mut store, &[b"INFO", b"server"]);
        let text = String::from_utf8(reply).expect("ascii");
        assert!(text.contains("\r\nprocess_id:424242\r\n"), "{text}");
    }

    /// and `master_replid` renders the same identity.
    #[test]
    fn run_id_survives_randomkey() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let field = |cx: &mut ConnCx, store: &mut Keyspace, section: &[u8], name: &str| {
            let reply = run(cx, store, &[b"INFO", section]);
            let text = String::from_utf8(reply).expect("ascii");
            text.lines()
                .find_map(|l| l.strip_prefix(&format!("{name}:")))
                .unwrap_or_else(|| panic!("{name} missing: {text}"))
                .trim()
                .to_string()
        };
        let before = field(&mut cx, &mut store, b"server", "run_id");
        assert_eq!(run(&mut cx, &mut store, &[b"SET", b"k", b"v"]), b"+OK\r\n");
        for _ in 0..3 {
            assert_eq!(run(&mut cx, &mut store, &[b"RANDOMKEY"]), b"$1\r\nk\r\n");
        }
        let after = field(&mut cx, &mut store, b"server", "run_id");
        assert_eq!(after, before, "run_id moved with the RANDOMKEY stream");
        assert_eq!(before.len(), 40, "run_id is 40 hex digits like Redis: {before}");
        assert!(before.bytes().all(|b| b.is_ascii_hexdigit()), "{before}");
        let replid = field(&mut cx, &mut store, b"replication", "master_replid");
        assert_eq!(replid, before, "master_replid is the same identity");
    }
}
