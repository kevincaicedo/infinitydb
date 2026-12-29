//! Compat-matrix generator (M1-S13): `docs/compat-matrix.md` is rendered
//! from the command registry (`inf-wire`) plus the oracle-diff corpus
//! ([`MATRIX`]) — **generated, never hand-edited** (the milestone §3.2
//! freeze: `command → {status, since, deviations[], tests[]}`).
//!
//! The per-command status *declaration* lives in [`DECLARED`] and is the L8
//! compatibility claim; [`rows`] mechanically enforces it against the
//! corpus: a `full` command must have at least one byte-compared case, and
//! the registry and the declaration table must agree exactly. The staleness
//! test (`tests/matrix_artifact.rs`) fails CI whenever the committed
//! artifact diverges from this render — the release pipeline inherits that
//! refusal (M1-S13 AC).
//!
//! Status vocabulary (the decision rule, applied per command):
//! - `full` — behavior-contract equivalent to Redis 8; any recorded
//!   deviations are representational (ordering, identity payloads, opaque
//!   cursors/art).
//! - `partial` — a semantic difference exists (atomicity windows, precision,
//!   missing subcommands or filter forms) and is documented.
//! - `stub` — accepted but intentionally inert (none in the M1 surface).
//! - `extension` — InfinityDB `INF.*` surface, unknown to Redis.
//! - `internal` — fabric program primitives, not a client surface.

// nextest-stall-default: this file creates and writes no namespace; it names the
// tiering keys only in the text of the compatibility matrix it renders.

use inf_wire::{COMMANDS, CmdFlags};

use crate::candidate::Candidate;
use crate::json_oracle::{
    DEVIATIONS as JSON_DEVIATIONS, JSON_CASES, METER_REFUSED_CASE, Protocol as JsonProtocol,
    REDIS_STACK_DIGEST, REDIS_STACK_IMAGE, REDISJSON_MODULE_VERSION,
};
use crate::matrix::{Check, MATRIX};
use crate::resp::encode_command;

/// Declared compatibility level (see the module-level decision rule).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Status {
    Full,
    Partial,
    Stub,
    Extension,
    Internal,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Status::Full => "full",
            Status::Partial => "partial",
            Status::Stub => "stub",
            Status::Extension => "extension",
            Status::Internal => "internal",
        }
    }
}

/// One declared command: the human judgment the generator enforces.
pub struct Declared {
    pub name: &'static str,
    pub status: Status,
    pub since: &'static str,
    pub note: &'static str,
}

const fn d(
    name: &'static str,
    status: Status,
    since: &'static str,
    note: &'static str,
) -> Declared {
    Declared { name, status, since, note }
}

/// The compatibility declaration, one row per registry command (enforced
/// 1:1 against `inf_wire::COMMANDS` by [`rows`]). A command-table row takes
/// [`TABLE_ROW`]'s.
pub static DECLARED: &[Declared] = &[
    d("PING", Status::Full, "M0", ""),
    d("ECHO", Status::Full, "M0", ""),
    d(
        "HELLO",
        Status::Partial,
        "M0",
        "the reply's identity fields (server, version, id) are InfinityDB's own, so no \
         handshake case byte-compares (its one compared case is the subscriber-mode refusal, \
         an error path); the protocol switch is proven by the RESP3-keyed cases that follow it",
    ),
    d(
        "QUIT",
        Status::Partial,
        "M1",
        "replies +OK once the replies before it are sent, then closes the connection; not in \
             the byte-diff corpus, because closing tears down the shared oracle connection, and \
             compared with Redis by the real-node lanes on connections of their own. Every \
             command a connection read before its peer ended the stream runs, whatever the \
             connection's state when it is parsed. While the peer can read, each is answered, and \
             the connection closes once the replies are sent; Redis frees the client when it \
             reads the end of the stream, dropping the replies its socket had not taken, a \
             `QUIT`'s `+OK` among them, and its `CLIENT LIST` row, so this server sends more and \
             lists the client longer. If the peer is gone (a reset or a failed write), the \
             commands it sent run and are not answered. Nothing after a `QUIT`, inline or queued, \
             runs. After a `QUIT`, a protocol error or the end of the stream no published message \
             is written. A subscriber counts as a receiver until the server reads its end of \
             stream or closes it, so one marked by `QUIT` counts while its stream is open, as \
             Redis's does. After a `QUIT` with input behind it Redis may reset the connection, \
             when it closes with that input unread; this server may end it with a FIN. After a \
             write error this server runs the commands it had read; Redis may not (ADR-0196 D6, \
             A1.6)",
    ),
    d("GET", Status::Full, "M0", ""),
    d(
        "SET",
        Status::Full,
        "M0",
        "deadlines ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111); bulk values \
             are bounded by `proto-max-bulk-len` (default 16 MiB — the record bound; Redis 512 \
             MiB): a longer one is a protocol error that closes the connection, as in Redis past \
             its own cap (ADR-0122)",
    ),
    d("SETNX", Status::Full, "M0", ""),
    d(
        "SETEX",
        Status::Full,
        "M0",
        "deadlines ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111)",
    ),
    d(
        "PSETEX",
        Status::Full,
        "M0",
        "deadlines ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111)",
    ),
    d("GETSET", Status::Full, "M0", ""),
    d(
        "GETDEL",
        Status::Partial,
        "M0",
        "on a tiered namespace with shadow tickets (`tiered-shadow-overwrite yes`, or tickets \
         rebuilt at boot) the reply can be a value the delete did not remove: a same-length \
         `SET` during the delete's cold read rewrites the record in place",
    ),
    d("DEL", Status::Full, "M0", ""),
    d("EXISTS", Status::Full, "M0", ""),
    d("TYPE", Status::Full, "M0", "only the string type exists until M3"),
    d("INCR", Status::Full, "M0", ""),
    d("DECR", Status::Full, "M0", ""),
    d("INCRBY", Status::Full, "M0", ""),
    d("DECRBY", Status::Full, "M0", ""),
    d(
        "APPEND",
        Status::Full,
        "M0",
        "bulk values are bounded by `proto-max-bulk-len` (default 16 MiB — the record bound; \
             Redis 512 MiB): a longer one is a protocol error that closes the connection, as in \
             Redis past its own cap (ADR-0122); on a tiered namespace the grown value is bounded \
             by the namespace's BLOB-MAX (1 GiB default), refused typed before it is built, and on \
             a node of more than one cell, past 128 connections of one cell whose `APPEND` or \
             `SETRANGE` waits for a blob at the key's cell, the next is answered `-TRYAGAIN too \
             many blob writes wait at this key's cell` and changes nothing (ADR-0255)",
    ),
    d("STRLEN", Status::Full, "M0", ""),
    d(
        "EXPIRE",
        Status::Full,
        "M0",
        "TTLs ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111)",
    ),
    d("PEXPIRE", Status::Full, "M0", "same u40 clamp"),
    d("TTL", Status::Full, "M0", "a clamped deadline reads as the u40 bound (ADR-0111)"),
    d("PTTL", Status::Full, "M0", "a clamped deadline reads as the u40 bound (ADR-0111)"),
    d("PERSIST", Status::Full, "M0", ""),
    d(
        "INFO",
        Status::Partial,
        "M0",
        "sections + field vocabulary present; every name appears once per reply — `# Memory` and \
             `# Keyspace` are the node fold (`memory_scope`/`keyspace_scope`, the attribution \
             family under `used_memory_*`, `used_memory_pool` = the figure `maxmemory` compares \
             against (ADR-0068 A2), the process-wide `process_rss`, the tiered budgets' sum \
             against this process's memory under `tiering_budget_*`; `# Keyspace` lags a peer's \
             publish by ≤ one period, `DBSIZE` is exact), `# Stats` carries `expiry_debt_ms` (the \
             worst wheel debt across every store) and two pub/sub sums, the same fold under \
             `pubsub_sums_scope`, and the node's `stderr_lines_unwritten` (lines said and not \
             written to standard error); `# Tiering` and `# Tripwires` are this \
             cell's slice only (`tripwire_scope:cell`; ADR-0122 D3 + A1 + A2); `# Persistence` \
             is this cell's slice except the values it renders from node state, among them \
             `loading` and the `loading_*` fields, the catalog writer's `ns_drop_*`, `ns_ddl_*` \
             and `catalog_epoch` fields, the oldest cell's `everysec_uncovered_age_ms` and its \
             maximum, and the `recover_node_tier_` fields; an unknown \
             section name selects nothing (empty body, Redis shape); the `idx_*` stat lines \
             are this cell's, cumulative per boot, fields Redis lacks, among them the index \
             states' `idx_backfill_queued`, `idx_walk_ticks_cut` and `idx_attach_defects` and \
             the maintenance meter's `idx_meter_refused`, `idx_meter_removal_degraded`, \
             `idx_prune_counted`, `idx_kept_struck` and `idx_death_runs_cut`, and the admits' \
             `idx_prospect_refused` (ADR-0227 D8); \
             client-smoke CI is the open M1-S14 AC",
    ),
    d(
        "COMMAND",
        Status::Partial,
        "M0",
        "COMMAND DOCS is an honest empty map; the registry covers the implemented surface only",
    ),
    d("MGET", Status::Full, "M1", ""),
    d(
        "MSET",
        Status::Partial,
        "M1",
        "bulk values are bounded by `proto-max-bulk-len` (default 16 MiB — the record bound; \
             Redis 512 MiB): a longer one is a protocol error that closes the connection, as in \
             Redis past its own cap (ADR-0122); the whole frame is bounded at the bulk cap + 64 \
             KiB (Redis bounds the query buffer separately at 1 GiB); a bounds error (a key or a \
             value over its limit) implies no mutation on a single-cell, non-tiered path only: \
             a cross-cell `MSET` skips the bounds pre-pass, applies each local pair whose `SET` \
             succeeds and, when no local pair failed, sends each remote pair to its owner, which \
             applies or refuses it on its own, and a tiered `MSET` refuses a pair above \
             the namespace's BLOB-MAX, or one no empty log staging buffer holds, before its \
             first pair, then applies pair by pair and stops at the first other error (the \
             log out of space among them), so either can answer an error after applying \
             some of the pairs (on a tiered namespace, a prefix); on a durable namespace that \
             is not tiered, a single-cell `MSET` is bounded as one command: refused before its \
             first pair where the conservative estimate of all its pairs' records is above an \
             empty log staging buffer; an out-of-memory refusal \
             part-way keeps the pairs already applied on every path",
    ),
    d(
        "MSETNX",
        Status::Partial,
        "M1",
        "cross-cell keys are check-then-set, and a cross-cell `MSETNX` skips the bounds \
         pre-pass, so it can answer a bounds error after applying a prefix; single-cell exact",
    ),
    d(
        "GETRANGE",
        Status::Partial,
        "M1",
        "on a tiered namespace an `end` below `-len` is not clamped: `GETRANGE k 0 -100` on an \
         11-byte value answers an empty string where Redis and a memory namespace answer the \
         first byte",
    ),
    d(
        "SETRANGE",
        Status::Full,
        "M1",
        "values bound at 16 MiB − 1 (record format v0), reachable through the wire since ADR-0122 \
             (proto-max-bulk-len 16 MiB); on a tiered namespace the post-image is bounded by the \
             namespace's BLOB-MAX (1 GiB default), refused typed before it is built, and past 128 \
             waiting writes of one cell it is answered `-TRYAGAIN` as `APPEND` is (ADR-0255) — an \
             empty patch is a length read on every path, as in Redis",
    ),
    d(
        "GETEX",
        Status::Full,
        "M1",
        "deadlines ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111)",
    ),
    d(
        "INCRBYFLOAT",
        Status::Partial,
        "M1",
        "computes in f64 (Redis: long double); on a memory namespace formatting matches on the \
             pinned corpus and precision tails may differ; a tiered namespace renders 17 decimal \
             places and trims trailing zeros (`10.5 + 0.1` answers `10.59999999999999964` \
             where Redis answers `10.6`)",
    ),
    d(
        "SUBSTR",
        Status::Partial,
        "M1",
        "as `GETRANGE`: on a tiered namespace an `end` below `-len` is not clamped",
    ),
    d(
        "RENAME",
        Status::Partial,
        "M1",
        "cross-owner string moves use snapshot/put/conditional-delete (ADR-0110); destination \
             refusal preserves source; changed-source cleanup returns -BUSY and may leave a copy; \
             destination OOM remains possible because the SET leg is DENYOOM; full atomicity at \
             M6; an indexed document that an index's first build cannot hold beside the indexes \
             that serve moves is moved, and that build parks until `INF.IDX REBUILD` (ADR-0227 \
             D15)",
    ),
    d(
        "RENAMENX",
        Status::Partial,
        "M1",
        "same cross-owner window and -BUSY cleanup error as RENAME; retry after -BUSY can return 0 \
             against the leftover destination copy without removing the source; an indexed \
             document that an index's first build cannot hold beside the indexes that serve moves \
             is moved, and that build parks until `INF.IDX REBUILD` (ADR-0227 D15)",
    ),
    d(
        "COPY",
        Status::Partial,
        "M1",
        "cross-owner string copy uses an absolute expiry deadline (ADR-0110); destination NX is \
             checked at write; same cross-owner window as RENAME",
    ),
    d("TOUCH", Status::Full, "M1", ""),
    d("UNLINK", Status::Full, "M1", ""),
    d("DBSIZE", Status::Full, "M1", ""),
    d("KEYS", Status::Full, "M1", "result ordering is engine-defined; the corpus compares the set"),
    d(
        "RANDOMKEY",
        Status::Full,
        "M1",
        "two-level random (cell, then key); the corpus compares the draw against the oracle's \
         live keys",
    ),
    d(
        "SCAN",
        Status::Partial,
        "M1",
        "cursor values are engine-internal; the corpus compares the key set a full cursor \
         walk enumerates (ADR-0129 D3), the store-tier proptest covers \
         every-resident-key-≥-once under concurrent mutation; outside tiered namespaces the \
         `TYPE` option compares its argument with the word `string` and never reads a \
         record's type: `TYPE string` returns every key, documents included, and any other \
         type returns none; a tiered namespace refuses `MATCH` and `TYPE` with a typed error",
    ),
    d("FLUSHDB", Status::Full, "M1", ""),
    d(
        "FLUSHALL",
        Status::Partial,
        "M1",
        "atomic per cell, eventually complete across cells within one scatter round (no global \
             pause)",
    ),
    d(
        "OBJECT",
        Status::Partial,
        "M1",
        "IDLETIME is an honest 0 (CLOCK recency, no LRU clock); FREQ is the CMS Morris estimate",
    ),
    d(
        "DEBUG",
        Status::Partial,
        "M1",
        "subset: SLEEP / JMAP / OBJECT / SET-ACTIVE-EXPIRE (accepted and ignored — the wheel \
             stays on; lazy expiry alone upholds visibility); OBJECT routes to the key's owner \
             cell and COMMAND GETKEYS reports that key (ADR-0104); SLEEP stalls one cell, never \
             the node; a `SLEEP` past `timeout` answers every client of the stalled cell, and \
             `timeout` counts each one's idle time from the stall's end at the earliest; Redis \
             closes each client idle past `timeout` at the sleep's end, the issuer's reply unsent \
             and a request that arrived during the sleep unread (ADR-0193)",
    ),
    d(
        "EXPIREAT",
        Status::Full,
        "M1",
        "deadlines ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111)",
    ),
    d(
        "PEXPIREAT",
        Status::Full,
        "M1",
        "deadlines ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111)",
    ),
    d("EXPIRETIME", Status::Full, "M1", "a clamped deadline reads as the u40 bound (ADR-0111)"),
    d("PEXPIRETIME", Status::Full, "M1", "a clamped deadline reads as the u40 bound (ADR-0111)"),
    d("SELECT", Status::Full, "M1", ""),
    d(
        "CONFIG",
        Status::Partial,
        "M1",
        "typed M1 key subset with frozen hot-reload classes; `proto-max-bulk-len` defaults to 16 \
             MiB (Redis 512 MiB), floors at Redis's 1 MiB and applies per cell on the next \
             MAINTAIN (ADR-0122); `maxclients` is divided per cell like `maxmemory` (a full cell \
             refuses with Redis's error while a sibling may have headroom) and is at most the \
             boot capacity `--maxclients` (default 10,000): a raise above it answers `-ERR \
             maxclients exceeds boot capacity; restart with --maxclients` and changes no key of \
             the `CONFIG SET`, and below the cell count every cell keeps one slot (ADR-0123 \
             A1); `timeout` closes idle \
             unsubscribed connections at MAINTAIN resolution, and as Redis does a client that \
             does not read a reply past what the sockets hold, its own cell's or another's, \
             whatever it queued behind it (ADR-0229 D10), and a client that reads, but too \
             slowly for a send to complete within `timeout`, at a faster pace than Redis closes \
             one at (ADR-0193 D2); a connection the server owes a \
             reply (a command queued or held, a byte unparsed, a reply not yet offered, its cell \
             stalled) is not closed by `timeout`, and a send is activity (ADR-0193); \
             `tcp-keepalive` applies to connections accepted after the change (ADR-0123); \
             `client-output-buffer-limit` \
             enforces `normal` and `pubsub`, the `slave` class is accepted and inert until M9 \
             replicas exist; a client back under its soft limit starts its count afresh, where \
             Redis 8.0.5 keeps the first time over of a client whose output drained whole; \
             a client's replies are paced where Redis buffers them all, a subscriber's too: \
             past 2 MiB unread (64 KiB a cell above 32 cells) its later commands wait \
             unexecuted until it reads, so a `normal` limit at or above that never closes it, \
             but for replies over 64 KiB rendered whole, up to 32 at once, nor a `pubsub` limit \
             there a subscriber with no message unread: a message waits for no reply and takes \
             no command's room, and it is the messages that meet the limit; \
             `client-output-buffer-limit pubsub 0 0 0`, which in Redis disables the limit \
             (unlimited: a subscriber that does not read is buffered without bound), is a hard \
             limit of 32 MiB here: the subscriber is disconnected past 32 MiB unread, while \
             `CONFIG GET` answers the zeros that were set; for more, set a larger limit, \
             `pubsub 268435456 0 0` (ADR-0249 D10); a client that \
             writes its whole pipeline before it reads can block in its write for good at \
             `timeout` 0; \
             a client the server closes (a limit, `timeout`, `CLIENT KILL`) has its queued \
             commands run and not answered, those that waited for its read among them, where \
             Redis closes at the limit and runs no command behind it \
             (ADR-0249 D8, D11); `save`/`appendonly` are accepted and inert (no RDB/AOF); \
             `doc-path-cache-size` is BootOnly, 0–4,096 entries per cell (default 1,024; \
             0 disables caching), set by `--doc-path-cache-size`; larger boot requests \
             are refused and slim builds omit the key (ADR-0146)",
    ),
    d(
        "CLIENT",
        Status::Partial,
        "M1",
        "KILL supports the ID filter form; LIST/INFO report the tracked fields (id, name, age, \
             resp, db, sub, psub) — addr/fd are placeholders until peername capture, and \
             idle/cmd/tot-*/buffer gauges are untracked zeros; a client whose end of stream the \
             server has read keeps its LIST row, its `connected_clients` count and its admission \
             share until its replies are sent and its connection closes, where Redis drops them \
             when it reads the end of the stream (ADR-0196 A1.6); a killed subscriber can keep \
             its connection, its LIST row and its admission share for some turns more, as long as \
             PUBLISH's row lets it count, where Redis frees it at once (ADR-0196 D6.6)",
    ),
    d(
        "LOLWUT",
        Status::Partial,
        "M1",
        "the whole reply is version art (nothing byte-comparable by design)",
    ),
    d(
        "SUBSCRIBE",
        Status::Partial,
        "M1",
        "what a node holds for one connection's subscriptions is bounded at 64 MiB, a fixed charge \
         a name and its bytes at each copy: a command that would pass it answers \
         `-ERR subscription limit reached` whole, before any of its names changes, and the \
         connection and its other subscriptions stand (Redis bounds none; ADR-0248 D8); \
         its confirmations are replies, paced as any (`CONFIG`'s row): subscriptions \
         pipelined past 2 MiB of them unread (64 KiB a cell above 32 cells) wait unexecuted, and \
         a client that writes on before it reads can block in its write, where Redis buffers \
         them all; one command past that much takes effect a window at a time, each \
         as wide, so until its client reads, its later names are not subscribed, and a message \
         can come between two windows' confirmations, where Redis takes every name in one step \
         (ADR-0249 D2, D8)",
    ),
    d(
        "UNSUBSCRIBE",
        Status::Partial,
        "M1",
        "bare-form confirmations emit in the order of the names' bytes (Redis: dict order, which \
         differs from one server to the next); a bare form over more than 1,024 names ends them \
         1,024 a turn of its cell at most, so a message for a name not yet ended can come between \
         two of its confirmations, never one for an ended name (Redis ends them all in one step; \
         ADR-0248 D1, D10); its confirmations are paced as SUBSCRIBE's: past 2 MiB of them \
         unread, the later names of one command, named or bare, stand subscribed until its client \
         reads, so their messages go on to its output limit and can come between two of its \
         confirmations (ADR-0249 D2, D8)",
    ),
    d(
        "PSUBSCRIBE",
        Status::Partial,
        "M1",
        "same bound and same windows as SUBSCRIBE, a pattern charged for its copy on every cell",
    ),
    d("PUNSUBSCRIBE", Status::Partial, "M1", "same notes as UNSUBSCRIBE"),
    d(
        "PUBLISH",
        Status::Partial,
        "M1",
        "a cell stops counting 16,384 subscribed names a turn as their clients end, or one client \
         of more: past that, a client whose end of stream it read, or that it closed, is in the \
         receiver count and in what PUBSUB answers until a later turn, and is written no other \
         client's message, where Redis drops it at once (ADR-0196 D6.6; reviewed by 2027-01-31); \
         a client that publishes to its own subscriptions and does not read is closed at its \
         `pubsub` limit as in Redis, the messages that wait behind its own unread replies \
         counted (ADR-0249 D10)",
    ),
    d(
        "PUBSUB",
        Status::Partial,
        "M1",
        "NUMSUB, CHANNELS and NUMPAT read the cells one after another, so a subscription that \
         starts or ends during the command may or may not be counted or listed: a total and a list \
         can be read that were true at no instant, and a name that passes from a subscriber on one \
         cell to one on another can be missed, where Redis answers in one step; all three can hold \
         a client that ended for some turns more, as PUBLISH's row states (ADR-0196 D6.6); \
         CHANNELS lists in the order of the names' bytes (Redis: dict order, which differs from \
         one server to the next; ADR-0248 D4, D10); `INFO stats`' `pubsub_channels` and \
         `pubsub_patterns` are the entries of the answering cell's routing index, not what \
         CHANNELS and NUMPAT answer: they \
         hold a name still subscribing, and one whose subscriber hung up with replies unread, \
         until it closes (ADR-0248 D12); SHARDCHANNELS / SHARDNUMSUB arrive with sharded pub/sub \
         (M3 cut line)",
    ),
    d(
        "INF.NS",
        Status::Extension,
        "M1",
        "namespace registry (M2 durability seam; M4-S19 adds SET and the tiering keys \
         `MEM-BUDGET`, `DISK-BUDGET`, `MUTABLE-FRACTION`, `MAINTAIN-SLICE`, `COLD-READ-QD`, \
         `COMPACTION-DEAD-RATIO`, `COMPACTION-SLICE`, `BLOB-THRESHOLD`, `TIER-IO-MODE` and \
         `TAIL-STALL-TIMEOUT` (ADR-0062); `CREATE … PATH-ENTRIES-MAX n` (1 to 4194304) lowers \
         the entries one `JSON.*` command or `INF.QL` leg may pass on a cell, for the \
         namespace's life: `SET` refuses the key (ADR-0244). A binary older than the key \
         refuses to boot a data directory whose catalog holds one. M4-S26 lifts the refusal of \
         `USE` on a tiered namespace — the string family, `SCAN`, and `DBSIZE` serve \
         tiered namespaces; two extension error classes are live on their writes: `DISKFULL …` \
         (ADR-0063 — disk budget full: new-tier-byte placements; device full: every write) and \
         `STALLED tiered write timed out waiting for flush progress (TAIL-STALL-TIMEOUT)` \
         (ADR-0053 D4 — retryable). Deviations on tiered namespaces: no expiry (the `EXPIRE` \
         family + `SET` expiry options refuse typed; `TTL` = -1 for live keys), non-string \
         families refuse typed, multi-key ops resolve sequentially, and a data directory whose \
         catalog names more than 64 live tiered namespaces is refused at boot, with no \
         migration (ADR-0148 D5, A1.2). A node holds at most 64 tiered namespace lifetimes, a \
         dropped one counted until its runtime owners have ended on every cell: past that a \
         tiered `CREATE` answers `-TRYAGAIN tiered namespace capacity in use` while a dropped \
         one's owners are still ending, else `-ERR tiered namespace limit reached`, before any \
         effect (ADR-0148 D1, ADR-0172 D3). M4-S27 (ADR-0068): \
         `MAXMEMORY`/`EVICTION` on named *memory* namespaces are enforced and Hot via `SET` \
         (`inherit`/`0` reset them); a namespace with its own budget answers the Redis-exact \
         OOM error scoped to that namespace, reclaims only its own keys, and its bytes leave \
         the node `maxmemory` comparison — the node budget bounds the pool, numbered dbs + \
         budget-less namespaces (ADR-0068 A1); durable and tiered namespaces refuse both keys \
         typed (tiered budgets belong to `MEM-BUDGET`). A durable `CREATE`/`DROP` reserves two \
         checkpoint units of its cell's quota before any effect; an exhausted quota answers \
         `-ERR checkpoint identity space exhausted` and changes nothing (ADR-0159 A1.2). A \
         `CREATE` spends a namespace id only when the catalog accepts it, so a refused one \
         leaves the next id unchanged; once the last id (4294967294) is issued, every `CREATE` \
         answers `-ERR namespace identity space exhausted` before any effect, for the data \
         directory's life (ADR-0148 D4, ADR-0172 `IdentityExhausted`). A node holds at most 256 \
         durable-drop tombstones and reserved slots; at the cap the catalog writer alone decides \
         a durable `CREATE` or a `DROP` that leaves a tombstone: it proceeds once the tombstones \
         every cell has checkpointed past retire, it waits for one node-wide checkpoint when \
         that would ready them, and when every held slot waits on an operator or a restart it \
         answers `-ERR catalog limit reached` before any effect (ADR-0189 D6, ADR-0172 \
         `LimitReached`). A cell's cold-read host issues each tiered read one identity pair, at \
         most 2^55 in the host's life; past that every read that must reach the tier file \
         answers `-ERR cold-read identity space exhausted` before any effect, and the reads \
         admitted before still answer (ADR-0181 R4, ADR-0172 `IdentityExhausted`)",
    ),
    d(
        "INF.CKPT",
        Status::Extension,
        "M2",
        "checkpoint operator surface (M2-S20): [CELL k] [WAIT]; WAIT returns after the new \
         MANIFEST is durable — no fork, per-cell timing (ADR-0021); each request spends one unit \
         of its cell's checkpoint quota, and an exhausted quota answers \
         `-ERR checkpoint identity space exhausted` before any request (ADR-0159 A1.2)",
    ),
    d(
        "BGSAVE",
        Status::Partial,
        "M2",
        "maps onto INF.CKPT (fuzzy checkpoint, no fork, no RDB file); SCHEDULE accepted and \
         moot; reply byte-identical; memory-only nodes answer a documented error; an exhausted \
         checkpoint quota answers `-ERR checkpoint identity space exhausted` (ADR-0159 A1.2)",
    ),
    d(
        "LASTSAVE",
        Status::Partial,
        "M2",
        "unix seconds of the newest durable MANIFEST publication this cell has observed; 0 \
         before the first (Redis reports process-start time); the observation can trail the \
         board by up to two bounded sweeps, except after a `WAIT` on the same cell (ADR-0159 \
         A1.4); loading flag docs-derived, not capture-verified",
    ),
    d(
        "INF.TAKE",
        Status::Internal,
        "M1",
        "fabric-program primitive (ADR-0115): unknown to every client, hidden from COMMAND, \
             executed only on a program-marked Apply; read/delete+TTL, IF value deadline \
             conditionally deletes the matching string snapshot (ADR-0110)",
    ),
    d(
        "INF.PEEK",
        Status::Internal,
        "M1",
        "fabric-program primitive (ADR-0115): unknown to every client; read+TTL, ABS reads a \
             string snapshot with absolute Unix expiry, ABS NOSTATS omits client hit/miss \
             accounting (ADR-0110)",
    ),
    d(
        "INF.PUT",
        Status::Internal,
        "M1",
        "fabric-program primitive (ADR-0115): unknown to every client — a client-typed INF.PUT is \
             byte-identical to Redis (unknown command), also under maxmemory; the RENAME/RENAMENX \
             destination leg: `key value deadline [NX]`, absolute Unix-ms deadline or -1, SET's \
             replies; admitted as RENAME is — no DENYOOM — while the arena's own refusal still \
             answers OOM (ADR-0110 third amendment)",
    ),
    // ---- M3-S11/S12 · `JSON.*` (ADR-0041). S21 supplies the pinned
    // RedisJSON RESP2/RESP3 byte corpus and explicit deviation allowlist;
    // S22 (2026-07-16) audited every row: `full` requires byte-compared
    // cases under both protocols, zero attributable allowlist entries, and
    // no semantic difference (error-text wording is not representational —
    // module vocabulary above). Notes whose RedisJSON arm the corpus left
    // unpinned were settled against the pinned oracle:
    // `.artifacts/m3/s22-20260716/oracle-probes.txt`.
    d(
        "JSON.SET",
        Status::Partial,
        "M3",
        "S21 corpus exact except parser-specific malformed-input text, a 128-level value \
         (accepted; RedisJSON refuses a parsed value's 128th container) and the composed-depth \
         refusal: a path write whose result would nest past 128 containers answers `ERR document \
         nesting too deep` and changes nothing, where RedisJSON stores a document its own \
         JSON.SET cannot read back — a permanent product boundary (ADR-0042 A1); root sets \
         preserve TTL (as RedisJSON — S22 probe); durable writes use M3-S17 document records; on a \
         database with an index, a write the index cannot take is refused before it changes \
         anything (ADR-0227 D14), where RedisJSON has no index and answers: `ERR index limit \
         reached` (a document past the index's entry or key-bytes cap for one write, an index past \
         its id or heap space, or an index a lost bracket closed whose rebuild cannot run by \
         itself), `OOM index reservation refused` (memory refused for the index's reservation), \
         `TRYAGAIN index capacity in use` (an index a lost bracket closed, while its rebuild runs) \
         and `ERR index bracket limit reached` (a write no index bracket covers: a defect of the \
         server)",
    ),
    d(
        "JSON.GET",
        Status::Partial,
        "M3",
        "S21 corpus exact except documented large-exponent f64 text and module-specific \
         WRONGTYPE wording; INDENT/NEWLINE/SPACE covered; path match sets capped by \
         doc-max-path-matches; a reply over 64 KiB from another cell is streamed as the client \
         reads it, 32 open on a connection, the commands behind them waiting, and 1,024 at the \
         cell that serves them: 32 clients that each ask for 32 and read slowly can hold them \
         all, and until one ends, or its client has taken nothing for 16 seconds, the next such \
         read there answers -TRYAGAIN reply capacity in use, its connection kept",
    ),
    d(
        "JSON.MGET",
        Status::Partial,
        "M3",
        "S21 corpus exact; per-key atomicity only — no cross-cell snapshot (each cell serves \
         its key at its own serve time) and one entry limit on each cell its keys lie on, so \
         whether it is refused depends on how they spread; a reply over doc-max-reply-bytes \
         (128 MiB by default), counted over the whole array, answers ERR reply too large and \
         serves nothing, where RedisJSON answers the array",
    ),
    d(
        "JSON.DEL",
        Status::Partial,
        "M3",
        "recursive-overlap result count differs from RedisJSON while post-state is identical; on a \
         database with an index it can be refused as JSON.SET's note lists, before it changes \
         anything",
    ),
    d(
        "JSON.FORGET",
        Status::Partial,
        "M3",
        "alias of JSON.DEL — inherits its recursive-overlap count difference (S22 probe: the \
         oracle reports 2 where InfinityDB reports 3 raw matches); own S21 corpus case exact; on a \
         database with an index it can be refused as JSON.SET's note lists, before it changes \
         anything",
    ),
    d(
        "JSON.TYPE",
        Status::Partial,
        "M3",
        "RESP2/RESP3 type-name vocabulary and frames are exact in the S21 corpus; past \
         the family's entry limit it is refused, where RedisJSON answers",
    ),
    d(
        "JSON.NUMINCRBY",
        Status::Partial,
        "M3",
        "i64 preserved exactly; i64 overflow errors atomically where the pinned RedisJSON \
         wraps to i64::MIN (S22 probe); non-finite results error on both; value echoes share \
         JSON.GET's large-exponent f64 deviation; on a database with an index it can be refused as \
         JSON.SET's note lists, before it changes anything",
    ),
    d(
        "JSON.NUMMULTBY",
        Status::Partial,
        "M3",
        "same numeric model and deviation classes as JSON.NUMINCRBY; S21 RESP2/RESP3 corpus \
         exact; on a database with an index it can be refused as JSON.SET's note lists, before it \
         changes anything",
    ),
    d(
        "JSON.STRAPPEND",
        Status::Partial,
        "M3",
        "lengths reported in bytes and the implicit legacy root path match the pinned oracle \
         (S21 corpus + S22 probes); past the family's entry limit it is refused, where \
         RedisJSON answers; on a database with an index it can be refused as JSON.SET's note \
         lists, before it changes anything",
    ),
    d(
        "JSON.STRLEN",
        Status::Partial,
        "M3",
        "lengths reported in bytes, matching the pinned oracle (S21 corpus + S22 multibyte \
         probe); past the family's entry limit it is refused, where RedisJSON answers",
    ),
    d(
        "JSON.TOGGLE",
        Status::Partial,
        "M3",
        "S21 RESP2/RESP3 corpus exact; on a non-boolean the modern path skips and the legacy \
         path errors, as the pinned RedisJSON does; the legacy error text differs from \
         RedisJSON's in path spelling and wording, and no corpus case compares it; on a database \
         with an index it can be refused as JSON.SET's note lists, before it changes anything",
    ),
    d(
        "JSON.CLEAR",
        Status::Partial,
        "M3",
        "already-empty containers and zero numbers skip (uncounted), matching the pinned \
         oracle (S21 corpus + S22 probe); past the family's entry limit it is refused, where \
         RedisJSON answers; on a database with an index it can be refused as JSON.SET's note \
         lists, before it changes anything",
    ),
    // ---- M3-S13/S14 · array + object ops, MERGE (ADR-0042). The same S21
    // corpus/allowlist rule applies.
    d(
        "JSON.ARRAPPEND",
        Status::Partial,
        "M3",
        "S21 corpus exact except the composed-depth refusal — an append whose result would nest \
         past 128 containers answers `ERR document nesting too deep` and changes nothing, a \
         permanent product boundary (ADR-0042 A1) — and a 128-level element's refusal text \
         (RedisJSON answers its recursion-limit parse error; both refuse before the key \
         lookup); three-argument form appends one value at the legacy root, a form the pinned \
         RedisJSON rejects with an arity error (S22 probe); on a database with an index it can be \
         refused as JSON.SET's note lists, before it changes anything",
    ),
    d(
        "JSON.ARRINSERT",
        Status::Partial,
        "M3",
        "resolved index outside 0..=len aborts the whole command atomically; \
         RedisJSON can mutate an earlier match before a later index error; on a database with an \
         index it can be refused as JSON.SET's note lists, before it changes anything",
    ),
    d(
        "JSON.ARRINDEX",
        Status::Partial,
        "M3",
        "scalar needles only (container needles rejected — ADR-0042 D3); mixed-width numbers \
         compare numerically; S21 corpus exact",
    ),
    d(
        "JSON.ARRLEN",
        Status::Partial,
        "M3",
        "S21 corpus exact except module-specific WRONGTYPE error text",
    ),
    d(
        "JSON.ARRPOP",
        Status::Partial,
        "M3",
        "out-of-range clamps and empty-array null match the pinned oracle (S22 probes); the \
         popped-value text shares JSON.GET's large-exponent f64 deviation (the oracle echoes \
         a 3e72 literal as 2.9999999999999996e72); S21 corpus exact; on a database with an index \
         it can be refused as JSON.SET's note lists, before it changes anything",
    ),
    d(
        "JSON.ARRTRIM",
        Status::Partial,
        "M3",
        "inclusive window and out-of-range clamps; overlapping mixed-type reply/error shape \
         differs from RedisJSON with the same post-state; on a database with an index it can be \
         refused as JSON.SET's note lists, before it changes anything",
    ),
    d(
        "JSON.OBJKEYS",
        Status::Partial,
        "M3",
        "keys in insertion order, as the pinned RedisJSON returns them (the only order the \
         format has — ADR-0036); S21 corpus exact; past the family's entry limit \
         it is refused, where RedisJSON answers",
    ),
    d(
        "JSON.OBJLEN",
        Status::Partial,
        "M3",
        "S21 RESP2/RESP3 corpus exact; past the family's entry limit it is refused, where \
         RedisJSON answers",
    ),
    d(
        "JSON.MERGE",
        Status::Partial,
        "M3",
        "RFC 7386 at the selected value; null members inside object patches delete keys, while \
         a path-targeted null is literal (ADR-0042 D6); retaining overlaps use one immutable \
         snapshot rather than RedisJSON cascade semantics; missing keys create at the root only; \
         on a database with an index it can be refused as JSON.SET's note lists, before it changes \
         anything",
    ),
    d(
        "JSON.DEBUG",
        Status::Partial,
        "M3",
        "MEMORY reports InfinityDB-attributed record + external document bytes; missing-key \
         and allocator-specific RedisJSON parity are intentionally not claimed",
    ),
];

/// One rendered matrix row: declaration + mechanically-derived corpus data.
pub struct CommandRow {
    pub name: &'static str,
    pub status: Status,
    pub since: &'static str,
    pub note: &'static str,
    pub arity: i8,
    pub flags: String,
    pub compared_cases: usize,
    /// Compared cases whose reply is neither an error nor a null — the
    /// cases that exercise the command's guarantee rather than its
    /// argument validation (ADR-0129 D3). JSON cases
    /// count as compared and as evidence unclassified (S22 audited every
    /// `JSON.*` row by hand under both protocols).
    pub evidence_cases: usize,
    pub deviations: Vec<String>,
}

/// An error (`-`) or a null (`$-1`, `*-1`, `_`) reply: a compared case
/// answering one proves the command's validation, not its guarantee.
fn is_error_or_null(reply: &[u8]) -> bool {
    reply.first() == Some(&b'-')
        || reply.starts_with(b"$-1\r\n")
        || reply.starts_with(b"*-1\r\n")
        || reply.starts_with(b"_\r\n")
}

/// The core corpus run once on the in-process candidate, in script
/// order (state accumulates): each case's reply classified for the
/// `full` bar. The candidate's own reply is the conservative choice —
/// a command that wrongly errors loses its evidence and the bar goes red.
pub fn classify_corpus(mut candidate: Candidate) -> Vec<bool> {
    MATRIX
        .iter()
        .map(|case| {
            let argv: Vec<String> = case.argv.iter().map(|s| (*s).to_string()).collect();
            let reply = candidate.execute_wire(&encode_command(&argv));
            case.check.compared() && !is_error_or_null(&reply)
        })
        .collect()
}

/// Joins the registry, the declaration, and the corpus — panicking on any
/// inconsistency (these panics are the M1-S12/S13 CI enforcement: a new
/// command without a declaration, or a `full` claim without byte-compared
/// evidence, fails the build's test run).
pub fn rows() -> Vec<CommandRow> {
    assert_eq!(
        COMMANDS.len(),
        DECLARED.len(),
        "every registry command needs a compat declaration (and vice versa)"
    );
    let evidence = classify_corpus(Candidate::new());
    let mut no_evidence: Vec<String> = Vec::new();
    let mut rows = Vec::with_capacity(COMMANDS.len());
    let commands = COMMANDS.iter().map(|meta| Listed {
        name: meta.name,
        arity: meta.arity,
        flags: meta.flags,
        declared: DECLARED
            .iter()
            .find(|d| d.name == meta.name)
            .unwrap_or_else(|| panic!("{} has no compat declaration", meta.name)),
    });
    let table = inf_wire::rows().map(|row| Listed {
        name: row.name,
        arity: row.arity,
        flags: CmdFlags::NONE,
        declared: &TABLE_ROW,
    });
    for meta in commands.chain(table) {
        let declared = meta.declared;
        let mut compared_cases = 0;
        let mut evidence_cases = 0;
        let mut deviations: Vec<String> = Vec::new();
        for (case, evidence) in MATRIX.iter().zip(&evidence) {
            if !case.argv[0].eq_ignore_ascii_case(meta.name) {
                continue;
            }
            if case.check.compared() {
                compared_cases += 1;
                evidence_cases += usize::from(*evidence);
            } else if let Check::SkipDiff(why) = case.check
                && !deviations.iter().any(|deviation| deviation == why)
            {
                deviations.push(why.to_string());
            }
        }
        let json_cases =
            JSON_CASES.iter().filter(|case| case.argv[0].eq_ignore_ascii_case(meta.name)).count()
                * JsonProtocol::ALL.len();
        compared_cases += json_cases;
        evidence_cases += json_cases;
        deviations.extend(
            JSON_DEVIATIONS
                .iter()
                .filter(|deviation| deviation.command.eq_ignore_ascii_case(meta.name))
                .map(|deviation| {
                    format!(
                        "RedisJSON {} `{}`: {}",
                        deviation.protocol.name(),
                        deviation.case_id,
                        deviation.justification
                    )
                }),
        );
        if declared.status == Status::Full {
            assert!(
                compared_cases > 0,
                "{} is declared full but has no byte-compared corpus case",
                meta.name
            );
            // A `full` claim needs a case that exercises the guarantee: an
            // error or a null proves only validation (ADR-0129 D3).
            if evidence_cases == 0 {
                no_evidence.push(format!("{} ({compared_cases} compared)", meta.name));
            }
        }
        if matches!(declared.status, Status::Partial | Status::Stub) {
            assert!(
                !declared.note.is_empty(),
                "{} is declared {} without a justification note",
                meta.name,
                declared.status.name()
            );
        }
        let mut flags = Vec::new();
        for (flag, name) in [
            (CmdFlags::READONLY, "readonly"),
            (CmdFlags::WRITE, "write"),
            (CmdFlags::DENYOOM, "denyoom"),
            (CmdFlags::ADMIN, "admin"),
            (CmdFlags::FAST, "fast"),
        ] {
            if meta.flags.contains(flag) {
                flags.push(name);
            }
        }
        rows.push(CommandRow {
            name: meta.name,
            status: declared.status,
            since: declared.since,
            note: declared.note,
            arity: meta.arity,
            flags: flags.join(" "),
            compared_cases,
            evidence_cases,
            deviations,
        });
    }
    assert!(
        no_evidence.is_empty(),
        "declared full, but every compared case answers an error or a null — no case exercises \
         the guarantee; add one, or declare partial: {}",
        no_evidence.join(", ")
    );
    rows
}

/// A command as the matrix lists it: a registry command's columns, or a
/// table row's.
struct Listed {
    name: &'static str,
    arity: i8,
    flags: CmdFlags,
    declared: &'static Declared,
}

/// Every command-table row's declaration: the table holds no legacy
/// command's name (ADR-0143 A2.1), so each is an InfinityDB extension; its
/// forms and their deviations are the corpus's rows below it.
static TABLE_ROW: Declared = d(
    "",
    Status::Extension,
    "M4.5",
    "a command-table row (ADR-0143 A2.1): an InfinityDB extension, its forms' deviations below",
);

/// Command families not yet implemented, with their owning milestone (the
/// `absent` half of the matrix — a static table in generator code, still
/// never hand-edited in the artifact).
// Owners follow the ADR-0023 documents-first train (master plan §21):
// the pre-reorder numbering this table carried went stale when `JSON.*`
// (old M6) shipped at M3 — caught by the M3-S13/S15 review.
pub static ABSENT: &[(&str, &str)] = &[
    ("Persistence admin (SAVE, …)", "M9 — RDB import/export"),
    ("SHUTDOWN", "M9 — persistence admin; the operator's stop is SIGTERM/SIGINT (ADR-0124)"),
    ("Hashes, lists, sets, zsets, bitmaps, bitfield, HyperLogLog", "M5 — data types"),
    ("Keyspace notifications, SLOWLOG, MONITOR, sharded pub/sub (SSUBSCRIBE/SPUBLISH)", "M5"),
    ("Connection control (RESET)", "M6 (RESET pairs with transaction state)"),
    ("MULTI / EXEC / WATCH / DISCARD, EVAL / Lua, FUNCTION, WAIT", "M6 — transactions"),
    ("Streams (X*), AUTH / TLS / ACL, CLIENT TRACKING", "M7"),
    ("`JSON.RESP`", "Never — deprecated upstream; declared absent"),
    ("Vector sets", "M8"),
    ("Replication / cluster admin", "M9+"),
];

/// What a command past its entry limit answers, as the in-process executor
/// replies it: the corpus's own case, its setup before it.
pub fn entry_limit_refusal() -> String {
    let mut candidate = Candidate::new();
    let mut reply = Vec::new();
    for case in JSON_CASES.iter().filter(|case| case.id.starts_with("meter-")) {
        reply = candidate.execute_wire(&encode_command(&case.args()));
    }
    let text = reply.strip_prefix(b"-").and_then(|line| line.strip_suffix(b"\r\n"));
    let text = text.unwrap_or_else(|| panic!("{METER_REFUSED_CASE}: no refusal in {reply:?}"));
    String::from_utf8(text.to_vec()).expect("an error line is text")
}

/// The deviations every `JSON.*` command shares, so no one row carries them
/// (ADR-0217 D13).
fn json_family_deviations(refusal: &str) -> [String; 5] {
    [
        format!(
            "**The entry limit, permanent.** A command may pass 4,194,304 (2²²) document entries \
             on a cell (a namespace created with `PATH-ENTRIES-MAX n` lowers it to n), each \
             loop over document data charged by the entries it passes \
             ([jsonpath-subset.md](jsonpath-subset.md), *The entry limit*). Past them it answers \
             `{refusal}` and changes nothing; RedisJSON answers any path, however long it runs. \
             Refused: six nested `..name` over a 40-deep object; six nested 16-member unions over \
             a 40-deep nest; one `..` over about 1.4 million entries; a negative index into about \
             2.1 million elements; a negative-step slice over about 2,900; `JSON.ARRLEN` or \
             `JSON.OBJLEN` of a container over the limit; `JSON.ARRINDEX` over about half of it \
             (a third for strings of the needle's length), or against a 4 MiB string of that \
             length more than about 63 times; a `JSON.MERGE` of about 115,000 keys a side, of \
             one key into about 2 million, or whose sites write more than about 256 MiB. A reply \
             of b bytes leaves b / 64 fewer entries to its command's paths: at 128 MiB, half. No \
             build or configuration raises the limit (ADR-0217 D13)."
        ),
        "**The entry limit and the cells, permanent.** The limit holds a command on each cell it \
         runs on: a `JSON.MGET` whose keys lie on several cells spends one on each, so whether it \
         is refused depends on how its keys spread. One limit across cells would be state the \
         cells share (ADR-0217 D13)."
            .to_string(),
        "**Pipelined commands, until 2027-05-31.** The limit bounds a command and not a pipeline: \
         pipelined commands, each under it, run one after another on their cell, and a command of \
         another connection there waits for them all. Owner: the foreground budget that splits \
         them across loop iterations (ADR-0168 D9, ADR-0217 D13)."
            .to_string(),
        "**A filter's test steps, until 2027-05-31.** One filter test (`[?(…)]` over one \
         child) runs at most 4,092 steps, the cap of every predicate evaluation: past them the \
         command answers `ERR predicate fuel exhausted` and changes nothing, where RedisJSON \
         bounds no test. A test over a child of more than about 4,000 values is refused. Owner: \
         the successor of the predicate fuel rule (ADR-0079 D6, ADR-0246 D5)."
            .to_string(),
        "**Filter expressions, permanent.** A filter is judged by the predicate VM `INF.QL` \
         runs, so its verdict is that VM's, not RedisJSON's: a comparison holds when any value \
         its `@` path selects compares true, and a path selecting nothing or a value of another \
         type compares false, so `!=` is not the negation of `==` (RedisJSON holds `@.no != 1` \
         on a missing path and compares a path of several values as false); `!` is accepted, \
         and so is an exponent. An `@` path takes names, indexes and `*`; `null`, a `$` path, \
         path against path, literal against literal, `=~`, functions, `..`, slices and unions \
         inside a filter, a fifth filter in a path and a filter nesting past 32 levels are \
         refused with a typed error, and an integer past i64 is an invalid number. A write \
         that creates a member through a filter creates it in each matched element, where \
         RedisJSON answers `wrong static path` (ADR-0246 D2, ADR-0239 D6)."
            .to_string(),
    ]
}

/// Renders the full `docs/compat-matrix.md` artifact.
pub fn render() -> String {
    let rows = rows();
    let refusal = entry_limit_refusal();
    let core_skipped = MATRIX.iter().filter(|c| !c.check.compared()).count();
    let compared = MATRIX.len() - core_skipped + JSON_CASES.len() * JsonProtocol::ALL.len();
    let deviations = core_skipped + JSON_DEVIATIONS.len();
    let count = |status: Status| rows.iter().filter(|r| r.status == status).count();

    let mut out = String::new();
    let mut push = |line: &str| {
        out.push_str(line);
        out.push('\n');
    };
    push("# InfinityDB Redis Compatibility Matrix");
    push("");
    push("> **GENERATED — do not edit.** Rendered by `tests/compat/src/matrixgen.rs`");
    push("> from the `inf-wire` command registry and the oracle-diff corpus.");
    push("> Regenerate: `INF_REGEN_MATRIX=1 cargo test -p compat --test matrix_artifact`");
    push("> (CI fails when this file is stale — the release pipeline inherits that refusal).");
    push("");
    push("Oracles: **Redis 8.0.5** for the core surface; RedisJSON uses");
    push(&format!(
        "**{REDIS_STACK_IMAGE}@{REDIS_STACK_DIGEST}** with ReJSON/{REDISJSON_MODULE_VERSION}."
    ));
    push("Every compared case is diffed against its oracle under its declared protocol:");
    push("byte for byte, except where the corpus compares a key set (`KEYS`, `SCAN`), a");
    push("membership (`RANDOMKEY`) or a time within a tolerance (`TTL`, `PTTL`). A");
    push("mismatch that no recorded deviation names fails CI. A case recorded as a");
    push("deviation is held to no bytes: a core deviation is not compared, and a");
    push("`JSON.*` deviation accepts any reply that differs from the oracle's and is");
    push("refused as stale only when the two match again.");
    push("Candidates: the in-process executor **and**, since 2026-09-01, a spawned");
    push("**4-cell durable `infinityd`** behind TCP — the core corpus runs against");
    push("both, plus a namespace-bound fan-out/tier lane");
    push("(`tests/compat/tests/node_diff.rs`); node-topology deviations are pinned");
    push("byte-exact there, never silently excused.");
    push("");
    push(&format!(
        "**Corpus:** {compared} compared executions · {deviations} documented deviations · 0 \
             tolerated failures.",
    ));
    push(&format!(
        "**Surface:** {} commands — {} full · {} partial · {} stub · {} extension · {} internal.",
        rows.len(),
        count(Status::Full),
        count(Status::Partial),
        count(Status::Stub),
        count(Status::Extension),
        count(Status::Internal),
    ));
    push("");
    push("Status vocabulary: `full` = behavior-contract equivalent (recorded deviations");
    push("are representational: ordering, identity payloads, opaque cursors/art);");
    push("`partial` = a documented semantic difference exists; `stub` = accepted but");
    push("inert; `extension` = `INF.*` surface unknown to Redis; `internal` = fabric");
    push("program primitives — unknown to clients and hidden from COMMAND (ADR-0115).");
    push("`Cases` = compared corpus executions; `Evidence` = those answering neither an");
    push("error nor a null — a `full` row needs at least one, so an error-path case alone");
    push("never makes a command `full` (ADR-0129 D3). `KEYS` compares as a set, `SCAN` as");
    push("the set a full cursor walk enumerates, `RANDOMKEY` as membership in the oracle's");
    push("live keys.");
    push("");
    push("## Commands");
    push("");
    push("| Command | Status | Since | Flags | Arity | Cases | Evidence | Notes |");
    push("|---|---|---|---|---|---|---|---|");
    for row in &rows {
        push(&format!(
            "| `{}` | {} | {} | {} | {} | {} | {} | {} |",
            row.name,
            row.status.name(),
            row.since,
            row.flags,
            row.arity,
            row.compared_cases,
            row.evidence_cases,
            row.note,
        ));
    }
    push("");
    push("## Documented deviations (the allowlist, verbatim)");
    push("");
    push("Entries come verbatim from the core `SkipDiff` corpus or the protocol-keyed");
    push("RedisJSON allowlist. The candidate still produces well-formed RESP, but the");
    push("bytes or post-state differ by an understood, reviewed design decision. What every");
    push("`JSON.*` command shares, beside the one case that holds it, is stated last.");
    push("");
    for row in &rows {
        if row.deviations.is_empty() {
            continue;
        }
        push(&format!("### `{}`", row.name));
        push("");
        for why in &row.deviations {
            push(&format!("- {why}"));
        }
        push("");
    }
    push("### The `JSON.*` family");
    push("");
    push("What every `JSON.*` command shares; it makes each with a path `partial` at least.");
    push("");
    for why in json_family_deviations(&refusal) {
        push(&format!("- {why}"));
    }
    push("");
    push("## Durable write backpressure (extension surface, L8 note — M4.5-S27, ADR-0083)");
    push("");
    push("Durable namespaces under log-staging pressure **pace** (the reply is");
    push("delayed while the command stays suspended) instead of erroring — every");
    push("path, local and fabric-routed (ADR-0083 D1). That wait has no bound yet while");
    push("other writes keep the buffer full ([deployment](deployment.md), *Durable writes");
    push("that outrun the disk*). Redis has no equivalent");
    push("surface (no durable log). Mainstream Redis clients do not auto-retry");
    push("`-BUSY`, which is why refusal is not the design response to pressure;");
    push("the remaining typed `-BUSY` emitters are the document exact late");
    push("admission and the tiered cold-read queue cap, both counted");
    push("(`log_admission_busy`) and expected ≈ 0 — a climbing rate is a finding,");
    push("not designed behaviour. The first of them judges an edit in place too: a");
    push("`JSON.NUMINCRBY`, `JSON.NUMMULTBY` or `JSON.TOGGLE` of a document whose image");
    push("is within some 300 bytes of the staging bound below (1,500 under the longest");
    push("key, and four more for each byte of its path) can answer it while other writes");
    push("wait in the buffer. One more is a tiered command's: when other clients");
    push("or compaction move its key's record inside every wait of it, past 32 restarts");
    push("it answers `BUSY the key kept changing under this command's cold reads —");
    push("retry`, with nothing of that key changed. More than 32 clients that rewrite");
    push("one blob key at the same moment reach it, by a plain `SET` too; an inline");
    push("value is in RAM from the first of them, and the rest wait for nothing.");
    push("`tiering_write_replans` counts the restarts of writes and deletes. A durable");
    push("write whose record can never fit the");
    push("staging domain, plain or tiered, refuses up front with typed");
    push("`ERR write exceeds durable log staging capacity` — non-retryable by");
    push("design (ADR-0083 D2, ADR-0221 D3; retrying it is a livelock). That bound is");
    push("the staging buffer minus the frame framing: **4 MiB − 44 B at the");
    push("default `--log-staging-mib 4`** (2 MiB − 44 B under the measured");
    push("`--frames-in-flight 3 --log-staging-mib 2` arm, ADR-0087 D1). It is judged per");
    push("command, by a conservative estimate of all the command logs: a `SET` is refused");
    push("from about 190 bytes plus twice the key under it, and an `MSET` by its pairs");
    push("together, though each would fit (a document by its exact record and an expiry's,");
    push("which it need not have). A tiered");
    push("namespace judges pair by pair, each by its record and 40 bytes. The bound is below the");
    push("16 MiB − 1 record-format cap memory namespaces honour in full; tiered");
    push("namespaces route values at or above `BLOB-THRESHOLD` out of line, where the");
    push("record is a 24-byte reference, and a value between the bound and the threshold");
    push("is refused. When the log cannot make its next segment, every durable write is");
    push("refused `ERR durable write refused: log storage exhausted (NOSPACE)` until a");
    push("truncation frees one; a write that meets a full buffer first waits for the");
    push("frames already staged and is then refused (ADR-0221 D3). Reads and memory");
    push("namespaces serve on. The barrier class (`--barrier-class`, ADR-0086) and the");
    push("frame pipeline depth do not move the bound; only the staging buffer size does.");
    push("The pipeline depth is class-derived since the ADR-0087 fourth amendment");
    push("(2026-08-22): `--frames-in-flight auto` resolves to 3 under the FUA class and 1");
    push("under FLUSH, both at 4 MiB buffers — the record bound is the same in either.");
    push("Segment recycling (M4.5-S39b, ADR-0090; `--no-segment-recycle` turns it off)");
    push("changes which file the next log segment is, never a client-visible semantic;");
    push("its pool wait (ADR-0090 D9, `--recycle-wait off|quarter|eighth`) only moves");
    push("when the next segment file is created.");
    push("`infinityd --conn-default-ns NAME` (M4.5-S40, off by default) starts every");
    push("accepted connection as if it had sent `INF.NS USE NAME` — an operator opt-in");
    push("for clients that cannot send a per-connection prelude (`memtier_benchmark`,");
    push("drop-in Redis clients wanting a durable default); `SELECT` and `INF.NS USE`");
    push("still work. A name that does not exist (or names a topic) leaves the connection");
    push("fail-closed: data commands error until `SELECT` or a successful `INF.NS USE`;");
    push("inspection and `INF.NS CREATE` remain available. It never falls through to db0.");
    push("Redis has no equivalent.");
    push("");
    push("`FSYNC everysec` namespaces ack on apply and fsync on a 1 s tick, as");
    push("`appendfsync everysec` does. On a disk that keeps up, a power loss can lose");
    push("about the last second of acked writes. That is no hard limit: the tick's flush");
    push("waits for the log writes in flight and for every flush the cell already has out");
    push("(a finished log segment's, the next segment's, a large value's file), so a");
    push("write is safe after up to one second, plus those flushes, plus its own. Where a");
    push("flush takes a few milliseconds this adds milliseconds; where it takes half a");
    push("second, a write can stay unsafe for several seconds. A write that may not be");
    push("lost belongs in an `FSYNC always` namespace.");
    push("");
    push("A killed process loses the `everysec` records that are still in its memory, the");
    push("**process-crash** exposure. Under the frame-fill policy (ADR-0277; on by default");
    push("at `--fill-window-us 1000`, 0 turns it off) a frame that nothing waits for may");
    push("hold un-sealed for up to the window before it is written, on either barrier");
    push("class, so the exposure is about 1 ms of writes per cell and the log write in");
    push("flight, where Redis's AOF buffer reaches the page cache every event loop. A cell");
    push("with nothing else to do wakes on a whole millisecond, so there it is under 2 ms.");
    push("It is longer while a frame waits for something else:");
    push("for the log writes in flight before a flush or a new segment, or for the");
    push("flushes of large values written beside it, which on a slow disk can take");
    push("seconds. The fill window adds at most its own length to the power-loss window;");
    push("`always` acks are never held (their frames carry the barrier the ack waits on).");
    push("");
    push("That one log write can hold much. A cell on the FLUSH class has one out at a time,");
    push("three on the FUA class. While they last, `everysec` writes are answered and wait in");
    push("the next staging buffer, and then go out as one frame. So where the disk or a busy");
    push("machine is slow to take a write, a kill can lose all that a cell answered since the");
    push("last one that ended: at most the buffers it has, two of `--log-staging-mib` on the");
    push("FLUSH class and four on the FUA class, 4 MiB each by default. No limit in time");
    push("stands beside that yet (ADR-0263 D2 is not built). `always` loses no acked write.");
    push("");
    push("On the FLUSH class (a device the probe ruled `flush`, or `--device-probe off`");
    push("with no model) a due barrier frame on a packed segment may wait, bounded, for");
    push("the round of clients it just acked to re-arrive (M4.5-S43, ADR-0092; on by");
    push("default at `--flush-group-window-us 250` since the binding A/B of 2026-08-26;");
    push("0 turns it off; inert under the FUA class): an `always` ack may then arrive up");
    push("to 250 µs later than its barrier alone would allow, and `everysec` records");
    push("riding that held frame carry the same ≤ 250 µs of extra process-crash exposure.");
    push("The power-loss window is unchanged; durability semantics are unchanged.");
    push("");
    push("A **clean stop** (`SIGTERM`/`SIGINT`, ADR-0231) keeps every acked write of");
    push("every class: each cell stops admitting, flushes and closes its connections (a");
    push("pipeline still arriving is answered up to the stop — every executed command is");
    push("answered — then a FIN), publishes a stop checkpoint (`--shutdown-checkpoint");
    push("on|off`, default on: the next boot replays nothing) and lands its final sync;");
    push("the node exits 0 only once every cell is drained, else 1: past");
    push("`--shutdown-timeout-ms` (10 000, Redis's `shutdown-timeout`) by a cell still");
    push("draining, its phase named, or 5 s later by the node's own bound where no cell can,");
    push("the cells not ended named.");
    push("The `everysec` window is a crash property only. Redis's `SIGTERM` handler fsyncs");
    push("the AOF and closes clients without answering them; `SHUTDOWN` the command stays");
    push("absent (below).");
    push("");
    push("## Absent (owner milestone)");
    push("");
    push("| Family | Arrives |");
    push("|---|---|");
    for (family, owner) in ABSENT {
        push(&format!("| {family} | {owner} |"));
    }
    push("");
    push("---");
    push("");
    push("Performance claims are never made here (L10).");
    out
}
