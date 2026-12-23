//! Frozen tripwire counter names (milestone M0 §3.2, master plan §16).
//!
//! These are the always-on architecture health metrics — the instruments
//! that would have caught Vortex's batch=1.0 in week one. Names and
//! semantics are frozen at M0 exit; renaming one requires an ADR because
//! gate reports, CI checks, and dashboards key on these strings.

/// SQEs per io_uring submit (gate: ≥ 16 under pipelined load — L3).
pub const SQES_PER_SUBMIT: &str = "sqes_per_submit";
/// CQEs harvested per reap call.
pub const CQES_PER_REAP: &str = "cqes_per_reap";
/// Commands executed per reactor-loop iteration.
pub const CMDS_PER_ITER: &str = "cmds_per_iter";
/// Fabric messages moved per published batch.
pub const FABRIC_MSGS_PER_BATCH: &str = "fabric_msgs_per_batch";
/// p99.9 of reactor-loop iteration active time, microseconds (gate: < 500):
/// timed from the driver's return, so the driver entry is excluded.
pub const LOOP_ITER_P999_US: &str = "loop_iter_p999_us";

/// Memory attribution domains (L5). `sum(domains)` folds
/// [`ATTRIBUTION_DOMAINS`]: a Linux test fails when its growth over one
/// document load differs from RSS's by more than 10%, and the gate campaigns'
/// attribution rows compare the same sum with RSS.
pub const RECORDS_LIVE_BYTES: &str = "records_live_bytes";
pub const RECORDS_SLACK_BYTES: &str = "records_slack_bytes";
pub const INDEX_BYTES: &str = "index_bytes";
pub const WHEEL_BYTES: &str = "wheel_bytes";
pub const EVICT_BYTES: &str = "evict_bytes";
pub const DOC_TAPE_BYTES: &str = "doc_tape_bytes";
pub const DOC_ARENA_BYTES: &str = "doc_arena_bytes";
pub const DOC_RESIDENT_BYTES: &str = "doc_resident_bytes";
pub const DOC_INTERN_BYTES: &str = "doc_intern_bytes";
pub const DOC_SLACK_BYTES: &str = "doc_slack_bytes";
pub const DOC_SCRATCH_BYTES: &str = "doc_scratch_bytes";
pub const DOC_PATH_CACHE_BYTES: &str = "doc_path_cache_bytes";
pub const WIRE_BUFFERS_BYTES: &str = "wire_buffers_bytes";
pub const CONN_STATE_BYTES: &str = "conn_state_bytes";
/// A cell's `INF.QL` leg frame, reserved with its plane: the frame's
/// capacity and its freeze stacks.
pub const QUERY_LEG_FRAME_BYTES: &str = "query_leg_frame_bytes";
/// A cell's `INF.QL` statement cache: its slab and buckets by capacity,
/// and each resident entry's text and compiled value.
pub const QUERY_STATEMENT_CACHE_BYTES: &str = "query_statement_cache_bytes";
/// The leg replies a cell's `INF.QL` statements hold now, by capacity, each
/// held as its receiver until its page is written.
pub const QUERY_GATHER_HELD_BYTES: &str = "query_gather_held_bytes";
/// The most one `INF.QL` statement has held on its cell, by capacity: a
/// high-water, never resident bytes, so no attribution domain.
pub const QUERY_GATHER_HELD_BYTES_MAX: &str = "query_gather_held_bytes_max";
/// The `.SCAN` legs parked on a cell's pace, by the bytes each holds until
/// it walks (at most its parked-set cap of legs).
pub const SCAN_PARKED_BYTES: &str = "scan_parked_bytes";
pub const PROCESS_RSS: &str = "process_rss";

/// Whose bytes an attribution domain's INFO field counts, so a fold over
/// the cells' INFO counts each once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Population {
    /// One cell's own bytes: summed over the cells.
    CellSum,
    /// The node's one copy, which every cell's INFO repeats: read once.
    NodeOnce,
}

/// The memory attribution domains that `sum(domains)` compares with RSS
/// (L5), by their INFO field names, each with its population: the one list
/// every attribution fold reads. A field a leg does not render reads as 0,
/// so the whole list is safe on every leg (the tiering terms count only
/// where a tiered namespace exists). `tiering_reserved_bytes` is absent:
/// reserved address space is not resident, and counting it would lower a
/// divergence with bytes RSS never saw.
pub const ATTRIBUTION_DOMAINS: &[(&str, Population)] = &[
    ("records_resident_bytes", Population::CellSum),
    (INDEX_BYTES, Population::CellSum),
    (WHEEL_BYTES, Population::CellSum),
    (EVICT_BYTES, Population::CellSum),
    (DOC_RESIDENT_BYTES, Population::CellSum),
    (DOC_SCRATCH_BYTES, Population::CellSum),
    (DOC_PATH_CACHE_BYTES, Population::CellSum),
    (WIRE_BUFFERS_BYTES, Population::CellSum),
    (CONN_STATE_BYTES, Population::CellSum),
    (QUERY_LEG_FRAME_BYTES, Population::CellSum),
    // Canary: the statement cache's row dropped from the fold.
    #[cfg(not(inf_canary_ql_cache_domain_unlisted))]
    (QUERY_STATEMENT_CACHE_BYTES, Population::CellSum),
    (QUERY_GATHER_HELD_BYTES, Population::CellSum),
    (SCAN_PARKED_BYTES, Population::CellSum),
    ("pubsub_state_bytes", Population::CellSum),
    ("log_staging_bytes", Population::CellSum),
    ("ckpt_buffer_bytes", Population::CellSum),
    ("tiering_committed_bytes", Population::CellSum),
    ("tiering_index_bytes", Population::CellSum),
    // The catalog writer's retained namespace section, one a node.
    ("used_memory_catalog_ns_retained", Population::NodeOnce),
];

/// All tripwire counter names, for report generators and scrape validation.
pub const ALL: &[&str] = &[
    SQES_PER_SUBMIT,
    CQES_PER_REAP,
    CMDS_PER_ITER,
    FABRIC_MSGS_PER_BATCH,
    LOOP_ITER_P999_US,
    RECORDS_LIVE_BYTES,
    RECORDS_SLACK_BYTES,
    INDEX_BYTES,
    WHEEL_BYTES,
    EVICT_BYTES,
    DOC_TAPE_BYTES,
    DOC_ARENA_BYTES,
    DOC_RESIDENT_BYTES,
    DOC_INTERN_BYTES,
    DOC_SLACK_BYTES,
    DOC_SCRATCH_BYTES,
    DOC_PATH_CACHE_BYTES,
    WIRE_BUFFERS_BYTES,
    CONN_STATE_BYTES,
    QUERY_LEG_FRAME_BYTES,
    QUERY_STATEMENT_CACHE_BYTES,
    QUERY_GATHER_HELD_BYTES,
    QUERY_GATHER_HELD_BYTES_MAX,
    SCAN_PARKED_BYTES,
    PROCESS_RSS,
];
