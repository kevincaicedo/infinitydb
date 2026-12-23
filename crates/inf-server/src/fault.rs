//! Named fault points this crate declares (M2-S17, §8.4; registry and
//! cost contract in `inf_foundation::fault`, pattern in ADR-0019 D6:
//! point names are owned by the crate that owns the mechanism —
//! completion routing is the plane's). `scripts/check-fault-points.sh`
//! discovers this inventory and fails CI on any declared-but-unwired or
//! declared-but-untested point.
//!
//! - point — site — documented failure path
//! - ---|---|---
//! - `durable_fsync_eio` — `DurableCell::on_synced` — the fsync completion arrives as a
//!   device-reported EIO instead of `Synced` — the watermark freezes (no ack for the affected batch
//!   can ever fire) and the process fail-stops with
//!   [`EXIT_DURABLE_FAILSTOP`](crate::EXIT_DURABLE_FAILSTOP) (the fsyncgate rule; ADR-0020 D3)
//! - `shadow_twin_read_fail` — `plane::tiered::read_cold_record` — a shadow twin's cold read fails
//!   (M4.5-S37, ADR-0093 D4.3/A3): the reconciler leaves the ticket for the next round, `DBSIZE`'s
//!   drain answers the typed `-ERR DBSIZE: shadow twin … unreadable` (relayed through a scattered
//!   leg), `DEL`'s forced resolution answers its error — never an inexact count, never a removal
//! - `shadow_reconcile_read_fail` — `plane::shadow_pump` (the MAINTAIN reconciler's twin read only)
//!   — the reconciler's cold reads fail while `DBSIZE`'s and `DEL`'s own reads succeed (ADR-0093
//!   D4.3): every open ticket stays open across MAINTAIN rounds — the lever that holds a
//!   **rebuilt**
//!   ticket set open on a real node (a boot pairs cold slots with their one RAM sibling before
//!   serving; the reconciler would otherwise resolve them within its first rounds) so `DEL` meets a
//!   winner carrying several tickets (review of 2026-08-30, F-L07-01, batch 23)
//! - `cold_enqueue_full` — `plane::tiered::read_window` + `plane::tiered::plan_key_fetch` — the
//!   `ColdReads` enqueue refuses `QueueFull`, which no test reaches deterministically without it:
//!   every read command answers the typed `BUSY cold-read queue saturated` — `GET`, `MGET`,
//!   `EXISTS`/`TOUCH`, and a `SCAN` page alike — never a nil, a `:0`, or a silently shorter page
//! - `cold_enqueue_unaddressable` — `plane::tiered::read_window` +
//!   `plane::tiered::plan_key_fetch` — the planned cold-read position is replaced with
//!   `i64::MAX + 1` right before `ColdReads::enqueue`, so the real refusal runs: `enqueue` answers
//!   the permanent `Unrepresentable` (ADR-0167 D3), and a cold `GET` and a `SCAN` page over cold
//!   keys answer the cold I/O error once, never `BUSY`; the refused read changes no cold-read state
//! - `ns_drop_before_meta` — `plane::ns_ddl::program_ns_drop` (after the name resolves and
//!   the units are reserved, just before the catalog request) — the DDL stops with nothing
//!   applied and nothing durable changed: every cell, the origin included, still serves the
//!   namespace, so a checkpoint any cell publishes before the node stops names it — the
//!   on-disk state of a power cut before the answer (ADR-0189 D5): a restart restores the
//!   namespace whole, its tier files intact on every cell
//! - `ns_drop_after_meta` — `plane::ns_ddl::program_ns_drop` (after the writer's answer,
//!   before the origin's apply) — the DDL stops with `META` lacking the namespace and
//!   carrying its tombstone while every cell still serves it — the on-disk state of a power
//!   cut after the answer (ADR-0189 D5): a restart boots, sweeps the residue, and the
//!   namespace is gone
//! - `ns_drop_after_apply` — `plane::ns_ddl::program_ns_drop` (after the origin's apply,
//!   before its first `DROP` leg) — the DDL stops with `META` lacking the namespace, the origin
//!   applied and every peer still serving it, and the node runs on: the drop's notice posts with
//!   no stamp, so its tombstone stays unstamped until the next boot re-stamps it, and a restart
//!   serves the namespace on no cell (crash-matrix row `namespace-gone-after-restart`)
//! - `ns_drop_apply_refused` — `plane::ns_ddl::apply_drop_or_stop` (the origin's own apply of
//!   an accepted drop, in place of the apply) — the origin cannot apply a drop `META` holds, so
//!   it stops the node the same way before any leg (ADR-0189 D4); the restart serves `META`'s
//!   state (crash-matrix row `drop-apply-fail-stop`)
//! - `ns_drop_leg_refused` — `plane::handle_ns_apply` (a peer's `INF.NSFAN DROP` leg, in place
//!   of its apply) — the peer cannot apply a drop `META` holds, so it stops the node with
//!   [`EXIT_DURABLE_FAILSTOP`](crate::EXIT_DURABLE_FAILSTOP) and a stderr line naming the arm
//!   (ADR-0189 D4): a cell left serving the namespace would export it; the restart serves
//!   `META`'s state, the namespace absent on every cell (crash-matrix row `drop-leg-fail-stop`)
//! - `ns_leg_read_refused` — `plane::ns_ddl::fan_drop` (the origin's read of an applied `DROP`
//!   leg) — the origin reads the leg as refused and stops the node the same way (crash-matrix row
//!   `leg-read-fail-stop`)
//! - `ns_create_after_meta` — `plane::program_ns_ddl` (the CREATE branch, after the catalog swap is
//!   durable, before the local apply) — the DDL stops with `META` naming a namespace no cell serves
//!   —
//!   the on-disk state of a power cut after the swap (ADR-0103 D1/D5): a restart seeds the
//!   namespace
//!   from `META` and serves it on every cell; nothing was acked, so nothing was promised
//! - `ns_create_fan_refused` — `plane::handle_ns_apply` (a peer's `INF.NSFAN CREATE` leg, before
//!   its local apply) — the peer refuses the leg with a typed error — the stand-in for any
//!   apply-time refusal on that cell after the swap (the OS refusing the tier ring reservation,
//!   or an admission bound lowered there during the wait): the origin rolls the `CREATE` back
//!   (ADR-0108 D3 in ADR-0189 D5's order) — requests the drop and waits for its answer, then
//!   applies it and fans `DROP` to every peer — and answers the leg's error; no cell serves the
//!   namespace and `META` never names it after the reply
//! - `ns_create_origin_refused` — `plane::ns_ddl::program_ns_create` (after the catalog writer
//!   accepted the `CREATE` and its `META` swap returned, in place of the origin's own
//!   `ns_create`) — the origin's store refuses the apply: the deterministic stand-in for any
//!   refusal of that apply after the swap (ADR-0148 D5); the origin rolls the `CREATE` back as
//!   for a refused peer and answers the store's refusal (crash-matrix row
//!   `origin-refusal-answered`)
//! - `mset_midway_oom` — `exec::mset` + `exec::msetnx` (the apply loops, pairs ≥ 2) — a multi-key
//!   write fails mid-way after applying a prefix (the deterministic stand-in for arena OOM — review
//!   of 2026-08-30, H2/F-L17-11, ADR-0098): the reply is the error, and the durable emission gate
//!   stages the applied prefix anyway — recovery replays exactly the live store, never a silent
//!   rollback of read-visible keys
//! - `ddl_request_held` — `control::ControlHandle::send_request` (a catalog request built and not
//!   yet sent) — the requesting thread waits at the point until the test releases the
//!   [`HoldGate`](inf_foundation::fault::HoldGate) it armed: the stand-in for a sender descheduled
//!   between building its request and enqueuing it, so a test decides the order of two senders on
//!   real threads (the writer numbers requests as it dequeues them; crash-matrix row
//!   `answered-after-own-meta`)
//! - `ns_create_leg_held` — `plane::handle_ns_apply` (a peer's `INF.NSFAN CREATE` leg, before it is
//!   read) — the peer waits there until released: a `CREATE` whose fan is in flight, so a write the
//!   origin acknowledges in the new namespace lands inside the fan (crash-matrix row
//!   `rolled-back-create-keeps-acked-writes`)
//! - `catalog_cut_before_swap` — `control::CatalogWriter::commit` (an acceptance's book moved and
//!   its payload shaped, before the `META` swap; a namespace request, a declaration delta and an
//!   applied readiness batch all pass it) — the writer stops as a power cut there would: the drain
//!   returns the cut as its error, `META` is the old catalog and nothing was answered (on the
//!   control thread the error is the fail-stop); a boot seeds the book from `META`
//!   (crash-matrix row `meta-old-unanswered`)
//! - `catalog_cut_after_swap` — the same function, after the swap returned, before the counters,
//!   the slot and the word — `META` is the new catalog whole and nothing was answered: the
//!   acceptance is durable and unacknowledged (crash-matrix row `meta-new-unanswered`)
//! - `catalog_cut_after_answer` — the same function, after the slot and the word, before the hint
//!   — the verdict stands over a durable payload; the boot derives the hint from it
//!   (crash-matrix row `meta-new-answered`)
//! - `ql_stream_abandoned` — `plane::query`'s merge, once a stub's fetch opened its stream: the
//!   page breaks there, as its progress invariant breaking would, so its stream is cancelled at
//!   the connection's head before the page's line answers (ADR-0237 D8.4; ADR-0229 D5)
//!   (crash-matrix row `stream-cancelled-line-alone`)
//! - `conn_stash_reserve_fail` — a stopped connection's stash, where it grows — the allocator
//!   refuses the bytes received after the stop (ADR-0229 D7): the connection closes unanswered,
//!   counted, and the commands read before the stop run
//!   (crash-matrix row `stash-refused-closes-queue-ran`)
//!
//! The sync-tier seal fsync has its own point (`inf_log::fault::FSYNC_ERR`);
//! this one exists because the reactor tier defers the seal fsync through
//! the driver (ADR-0013 D4) — on a live node, fsync failure is a CQE, and
//! this point is the deterministic stand-in for that CQE.

pub const DURABLE_FSYNC_EIO: &str = "durable_fsync_eio";
pub const SHADOW_TWIN_READ_FAIL: &str = "shadow_twin_read_fail";
pub const SHADOW_RECONCILE_READ_FAIL: &str = "shadow_reconcile_read_fail";
pub const COLD_ENQUEUE_FULL: &str = "cold_enqueue_full";
pub const COLD_ENQUEUE_UNADDRESSABLE: &str = "cold_enqueue_unaddressable";
pub const MSET_MIDWAY_OOM: &str = "mset_midway_oom";
pub const NS_DROP_BEFORE_META: &str = "ns_drop_before_meta";
pub const NS_DROP_AFTER_META: &str = "ns_drop_after_meta";
pub const NS_DROP_AFTER_APPLY: &str = "ns_drop_after_apply";
pub const NS_DROP_APPLY_REFUSED: &str = "ns_drop_apply_refused";
pub const NS_DROP_LEG_REFUSED: &str = "ns_drop_leg_refused";
pub const NS_LEG_READ_REFUSED: &str = "ns_leg_read_refused";
pub const NS_CREATE_AFTER_META: &str = "ns_create_after_meta";
pub const NS_CREATE_FAN_REFUSED: &str = "ns_create_fan_refused";
pub const NS_CREATE_ORIGIN_REFUSED: &str = "ns_create_origin_refused";
pub const DDL_REQUEST_HELD: &str = "ddl_request_held";
pub const NS_CREATE_LEG_HELD: &str = "ns_create_leg_held";
pub const CATALOG_CUT_BEFORE_SWAP: &str = "catalog_cut_before_swap";
pub const CATALOG_CUT_AFTER_SWAP: &str = "catalog_cut_after_swap";
pub const CATALOG_CUT_AFTER_ANSWER: &str = "catalog_cut_after_answer";
pub const QL_STREAM_ABANDONED: &str = "ql_stream_abandoned";
/// A stream's receiver is refused its memory, at its open or as its last chunk
/// leaves the output (ADR-0229 D8).
pub const REPLY_RECEIVER_REFUSED: &str = "reply_receiver_refused";
pub const CONN_STASH_RESERVE_FAIL: &str = "conn_stash_reserve_fail";

/// Inventory for the CI coverage check.
pub const ALL: &[&str] = &[
    DURABLE_FSYNC_EIO,
    SHADOW_TWIN_READ_FAIL,
    SHADOW_RECONCILE_READ_FAIL,
    COLD_ENQUEUE_FULL,
    COLD_ENQUEUE_UNADDRESSABLE,
    MSET_MIDWAY_OOM,
    NS_DROP_BEFORE_META,
    NS_DROP_AFTER_META,
    NS_DROP_AFTER_APPLY,
    NS_DROP_APPLY_REFUSED,
    NS_DROP_LEG_REFUSED,
    NS_LEG_READ_REFUSED,
    NS_CREATE_AFTER_META,
    NS_CREATE_FAN_REFUSED,
    NS_CREATE_ORIGIN_REFUSED,
    DDL_REQUEST_HELD,
    NS_CREATE_LEG_HELD,
    CATALOG_CUT_BEFORE_SWAP,
    CATALOG_CUT_AFTER_SWAP,
    CATALOG_CUT_AFTER_ANSWER,
    QL_STREAM_ABANDONED,
    REPLY_RECEIVER_REFUSED,
    CONN_STASH_RESERVE_FAIL,
];
