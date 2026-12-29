# InfinityDB Redis Compatibility Matrix

> **GENERATED — do not edit.** Rendered by `tests/compat/src/matrixgen.rs`
> from the `inf-wire` command registry and the oracle-diff corpus.
> Regenerate: `INF_REGEN_MATRIX=1 cargo test -p compat --test matrix_artifact`
> (CI fails when this file is stale — the release pipeline inherits that refusal).

Oracles: **Redis 8.0.5** for the core surface; RedisJSON uses
**redis/redis-stack-server:7.4.0-v8@sha256:798ab84d9f266936b034ab11c4d04a2b8e4b441884c5aa7d17ac951eefdf742a** with ReJSON/20809.
Every compared case is diffed against its oracle under its declared protocol:
byte for byte, except where the corpus compares a key set (`KEYS`, `SCAN`), a
membership (`RANDOMKEY`) or a time within a tolerance (`TTL`, `PTTL`). A
mismatch that no recorded deviation names fails CI. A case recorded as a
deviation is held to no bytes: a core deviation is not compared, and a
`JSON.*` deviation accepts any reply that differs from the oracle's and is
refused as stale only when the two match again.
Candidates: the in-process executor **and**, since 2026-09-01, a spawned
**4-cell durable `infinityd`** behind TCP — the core corpus runs against
both, plus a namespace-bound fan-out/tier lane
(`tests/compat/tests/node_diff.rs`); node-topology deviations are pinned
byte-exact there, never silently excused.

**Corpus:** 792 compared executions · 127 documented deviations · 0 tolerated failures.
**Surface:** 93 commands — 36 full · 50 partial · 0 stub · 4 extension · 3 internal.

Status vocabulary: `full` = behavior-contract equivalent (recorded deviations
are representational: ordering, identity payloads, opaque cursors/art);
`partial` = a documented semantic difference exists; `stub` = accepted but
inert; `extension` = `INF.*` surface unknown to Redis; `internal` = fabric
program primitives — unknown to clients and hidden from COMMAND (ADR-0115).
`Cases` = compared corpus executions; `Evidence` = those answering neither an
error nor a null — a `full` row needs at least one, so an error-path case alone
never makes a command `full` (ADR-0129 D3). `KEYS` compares as a set, `SCAN` as
the set a full cursor walk enumerates, `RANDOMKEY` as membership in the oracle's
live keys.

## Commands

| Command | Status | Since | Flags | Arity | Cases | Evidence | Notes |
|---|---|---|---|---|---|---|---|
| `PING` | full | M0 | fast | -1 | 7 | 6 |  |
| `ECHO` | full | M0 | fast | 2 | 3 | 1 |  |
| `HELLO` | partial | M0 | fast | -1 | 1 | 0 | the reply's identity fields (server, version, id) are InfinityDB's own, so no handshake case byte-compares (its one compared case is the subscriber-mode refusal, an error path); the protocol switch is proven by the RESP3-keyed cases that follow it |
| `QUIT` | partial | M1 | fast | 1 | 0 | 0 | replies +OK once the replies before it are sent, then closes the connection; not in the byte-diff corpus, because closing tears down the shared oracle connection, and compared with Redis by the real-node lanes on connections of their own. Every command a connection read before its peer ended the stream runs, whatever the connection's state when it is parsed. While the peer can read, each is answered, and the connection closes once the replies are sent; Redis frees the client when it reads the end of the stream, dropping the replies its socket had not taken, a `QUIT`'s `+OK` among them, and its `CLIENT LIST` row, so this server sends more and lists the client longer. If the peer is gone (a reset or a failed write), the commands it sent run and are not answered. Nothing after a `QUIT`, inline or queued, runs. After a `QUIT`, a protocol error or the end of the stream no published message is written. A subscriber counts as a receiver until the server reads its end of stream or closes it, so one marked by `QUIT` counts while its stream is open, as Redis's does. After a `QUIT` with input behind it Redis may reset the connection, when it closes with that input unread; this server may end it with a FIN. After a write error this server runs the commands it had read; Redis may not (ADR-0196 D6, A1.6) |
| `GET` | full | M0 | readonly fast | 2 | 30 | 22 |  |
| `SET` | full | M0 | write denyoom | -3 | 108 | 69 | deadlines ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111); bulk values are bounded by `proto-max-bulk-len` (default 16 MiB — the record bound; Redis 512 MiB): a longer one is a protocol error that closes the connection, as in Redis past its own cap (ADR-0122) |
| `SETNX` | full | M0 | write denyoom fast | 3 | 2 | 2 |  |
| `SETEX` | full | M0 | write denyoom | 4 | 6 | 2 | deadlines ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111) |
| `PSETEX` | full | M0 | write denyoom | 4 | 4 | 2 | deadlines ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111) |
| `GETSET` | full | M0 | write denyoom fast | 3 | 2 | 1 |  |
| `GETDEL` | partial | M0 | write fast | 2 | 2 | 1 | on a tiered namespace with shadow tickets (`tiered-shadow-overwrite yes`, or tickets rebuilt at boot) the reply can be a value the delete did not remove: a same-length `SET` during the delete's cold read rewrites the record in place |
| `DEL` | full | M0 | write | -2 | 4 | 4 |  |
| `EXISTS` | full | M0 | readonly fast | -2 | 20 | 20 |  |
| `TYPE` | full | M0 | readonly fast | 2 | 4 | 4 | only the string type exists until M3 |
| `INCR` | full | M0 | write denyoom fast | 2 | 8 | 2 |  |
| `DECR` | full | M0 | write denyoom fast | 2 | 2 | 1 |  |
| `INCRBY` | full | M0 | write denyoom fast | 3 | 3 | 2 |  |
| `DECRBY` | full | M0 | write denyoom fast | 3 | 2 | 1 |  |
| `APPEND` | full | M0 | write denyoom fast | 3 | 4 | 3 | bulk values are bounded by `proto-max-bulk-len` (default 16 MiB — the record bound; Redis 512 MiB): a longer one is a protocol error that closes the connection, as in Redis past its own cap (ADR-0122); on a tiered namespace the grown value is bounded by the namespace's BLOB-MAX (1 GiB default), refused typed before it is built, and on a node of more than one cell, past 128 connections of one cell whose `APPEND` or `SETRANGE` waits for a blob at the key's cell, the next is answered `-TRYAGAIN too many blob writes wait at this key's cell` and changes nothing (ADR-0255) |
| `STRLEN` | full | M0 | readonly fast | 2 | 5 | 3 |  |
| `EXPIRE` | full | M0 | write fast | -3 | 21 | 15 | TTLs ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111) |
| `PEXPIRE` | full | M0 | write fast | -3 | 4 | 3 | same u40 clamp |
| `TTL` | full | M0 | readonly fast | 2 | 23 | 22 | a clamped deadline reads as the u40 bound (ADR-0111) |
| `PTTL` | full | M0 | readonly fast | 2 | 3 | 3 | a clamped deadline reads as the u40 bound (ADR-0111) |
| `PERSIST` | full | M0 | write fast | 2 | 3 | 3 |  |
| `INFO` | partial | M0 | admin | -1 | 1 | 1 | sections + field vocabulary present; every name appears once per reply — `# Memory` and `# Keyspace` are the node fold (`memory_scope`/`keyspace_scope`, the attribution family under `used_memory_*`, `used_memory_pool` = the figure `maxmemory` compares against (ADR-0068 A2), the process-wide `process_rss`, the tiered budgets' sum against this process's memory under `tiering_budget_*`; `# Keyspace` lags a peer's publish by ≤ one period, `DBSIZE` is exact), `# Stats` carries `expiry_debt_ms` (the worst wheel debt across every store) and two pub/sub sums, the same fold under `pubsub_sums_scope`, and the node's `stderr_lines_unwritten` (lines said and not written to standard error); `# Tiering` and `# Tripwires` are this cell's slice only (`tripwire_scope:cell`; ADR-0122 D3 + A1 + A2); `# Persistence` is this cell's slice except the values it renders from node state, among them `loading` and the `loading_*` fields, the catalog writer's `ns_drop_*`, `ns_ddl_*` and `catalog_epoch` fields, the oldest cell's `everysec_uncovered_age_ms` and its maximum, and the `recover_node_tier_` fields; an unknown section name selects nothing (empty body, Redis shape); the `idx_*` stat lines are this cell's, cumulative per boot, fields Redis lacks, among them the index states' `idx_backfill_queued`, `idx_walk_ticks_cut` and `idx_attach_defects` and the maintenance meter's `idx_meter_refused`, `idx_meter_removal_degraded`, `idx_prune_counted`, `idx_kept_struck` and `idx_death_runs_cut`, and the admits' `idx_prospect_refused` (ADR-0227 D8); client-smoke CI is the open M1-S14 AC |
| `COMMAND` | partial | M0 | admin | -1 | 3 | 2 | COMMAND DOCS is an honest empty map; the registry covers the implemented surface only |
| `MGET` | full | M1 | readonly fast | -2 | 4 | 4 |  |
| `MSET` | partial | M1 | write denyoom | -3 | 4 | 1 | bulk values are bounded by `proto-max-bulk-len` (default 16 MiB — the record bound; Redis 512 MiB): a longer one is a protocol error that closes the connection, as in Redis past its own cap (ADR-0122); the whole frame is bounded at the bulk cap + 64 KiB (Redis bounds the query buffer separately at 1 GiB); a bounds error (a key or a value over its limit) implies no mutation on a single-cell, non-tiered path only: a cross-cell `MSET` skips the bounds pre-pass, applies each local pair whose `SET` succeeds and, when no local pair failed, sends each remote pair to its owner, which applies or refuses it on its own, and a tiered `MSET` refuses a pair above the namespace's BLOB-MAX, or one no empty log staging buffer holds, before its first pair, then applies pair by pair and stops at the first other error (the log out of space among them), so either can answer an error after applying some of the pairs (on a tiered namespace, a prefix); on a durable namespace that is not tiered, a single-cell `MSET` is bounded as one command: refused before its first pair where the conservative estimate of all its pairs' records is above an empty log staging buffer; an out-of-memory refusal part-way keeps the pairs already applied on every path |
| `MSETNX` | partial | M1 | write denyoom | -3 | 3 | 3 | cross-cell keys are check-then-set, and a cross-cell `MSETNX` skips the bounds pre-pass, so it can answer a bounds error after applying a prefix; single-cell exact |
| `GETRANGE` | partial | M1 | readonly | 4 | 8 | 7 | on a tiered namespace an `end` below `-len` is not clamped: `GETRANGE k 0 -100` on an 11-byte value answers an empty string where Redis and a memory namespace answer the first byte |
| `SETRANGE` | full | M1 | write denyoom | 4 | 4 | 3 | values bound at 16 MiB − 1 (record format v0), reachable through the wire since ADR-0122 (proto-max-bulk-len 16 MiB); on a tiered namespace the post-image is bounded by the namespace's BLOB-MAX (1 GiB default), refused typed before it is built, and past 128 waiting writes of one cell it is answered `-TRYAGAIN` as `APPEND` is (ADR-0255) — an empty patch is a length read on every path, as in Redis |
| `GETEX` | full | M1 | write fast | -2 | 25 | 8 | deadlines ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111) |
| `INCRBYFLOAT` | partial | M1 | write denyoom fast | 3 | 6 | 4 | computes in f64 (Redis: long double); on a memory namespace formatting matches on the pinned corpus and precision tails may differ; a tiered namespace renders 17 decimal places and trims trailing zeros (`10.5 + 0.1` answers `10.59999999999999964` where Redis answers `10.6`) |
| `SUBSTR` | partial | M1 | readonly | 4 | 1 | 1 | as `GETRANGE`: on a tiered namespace an `end` below `-len` is not clamped |
| `RENAME` | partial | M1 | write | 3 | 3 | 2 | cross-owner string moves use snapshot/put/conditional-delete (ADR-0110); destination refusal preserves source; changed-source cleanup returns -BUSY and may leave a copy; destination OOM remains possible because the SET leg is DENYOOM; full atomicity at M6; an indexed document that an index's first build cannot hold beside the indexes that serve moves is moved, and that build parks until `INF.IDX REBUILD` (ADR-0227 D15) |
| `RENAMENX` | partial | M1 | write fast | 3 | 5 | 3 | same cross-owner window and -BUSY cleanup error as RENAME; retry after -BUSY can return 0 against the leftover destination copy without removing the source; an indexed document that an index's first build cannot hold beside the indexes that serve moves is moved, and that build parks until `INF.IDX REBUILD` (ADR-0227 D15) |
| `COPY` | partial | M1 | write denyoom | -3 | 12 | 9 | cross-owner string copy uses an absolute expiry deadline (ADR-0110); destination NX is checked at write; same cross-owner window as RENAME |
| `TOUCH` | full | M1 | readonly fast | -2 | 1 | 1 |  |
| `UNLINK` | full | M1 | write fast | -2 | 1 | 1 |  |
| `DBSIZE` | full | M1 | readonly fast | 1 | 5 | 5 |  |
| `KEYS` | full | M1 | readonly | 2 | 5 | 5 | result ordering is engine-defined; the corpus compares the set |
| `RANDOMKEY` | full | M1 | readonly | 1 | 2 | 1 | two-level random (cell, then key); the corpus compares the draw against the oracle's live keys |
| `SCAN` | partial | M1 | readonly | -2 | 4 | 2 | cursor values are engine-internal; the corpus compares the key set a full cursor walk enumerates (ADR-0129 D3), the store-tier proptest covers every-resident-key-≥-once under concurrent mutation; outside tiered namespaces the `TYPE` option compares its argument with the word `string` and never reads a record's type: `TYPE string` returns every key, documents included, and any other type returns none; a tiered namespace refuses `MATCH` and `TYPE` with a typed error |
| `FLUSHDB` | full | M1 | write | -1 | 4 | 3 |  |
| `FLUSHALL` | partial | M1 | write | -1 | 2 | 2 | atomic per cell, eventually complete across cells within one scatter round (no global pause) |
| `OBJECT` | partial | M1 | readonly | -2 | 11 | 6 | IDLETIME is an honest 0 (CLOCK recency, no LRU clock); FREQ is the CMS Morris estimate |
| `DEBUG` | partial | M1 | admin | -2 | 3 | 2 | subset: SLEEP / JMAP / OBJECT / SET-ACTIVE-EXPIRE (accepted and ignored — the wheel stays on; lazy expiry alone upholds visibility); OBJECT routes to the key's owner cell and COMMAND GETKEYS reports that key (ADR-0104); SLEEP stalls one cell, never the node; a `SLEEP` past `timeout` answers every client of the stalled cell, and `timeout` counts each one's idle time from the stall's end at the earliest; Redis closes each client idle past `timeout` at the sleep's end, the issuer's reply unsent and a request that arrived during the sleep unread (ADR-0193) |
| `EXPIREAT` | full | M1 | write fast | -3 | 10 | 7 | deadlines ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111) |
| `PEXPIREAT` | full | M1 | write fast | -3 | 3 | 3 | deadlines ≥ ~34.8 years clamp to the u40 record bound (ADR-0008, ADR-0111) |
| `EXPIRETIME` | full | M1 | readonly fast | 2 | 5 | 5 | a clamped deadline reads as the u40 bound (ADR-0111) |
| `PEXPIRETIME` | full | M1 | readonly fast | 2 | 4 | 4 | a clamped deadline reads as the u40 bound (ADR-0111) |
| `SELECT` | full | M1 | fast | 2 | 7 | 5 |  |
| `CONFIG` | partial | M1 | admin | -2 | 41 | 38 | typed M1 key subset with frozen hot-reload classes; `proto-max-bulk-len` defaults to 16 MiB (Redis 512 MiB), floors at Redis's 1 MiB and applies per cell on the next MAINTAIN (ADR-0122); `maxclients` is divided per cell like `maxmemory` (a full cell refuses with Redis's error while a sibling may have headroom) and is at most the boot capacity `--maxclients` (default 10,000): a raise above it answers `-ERR maxclients exceeds boot capacity; restart with --maxclients` and changes no key of the `CONFIG SET`, and below the cell count every cell keeps one slot (ADR-0123 A1); `timeout` closes idle unsubscribed connections at MAINTAIN resolution, and as Redis does a client that does not read a reply past what the sockets hold, its own cell's or another's, whatever it queued behind it (ADR-0229 D10), and a client that reads, but too slowly for a send to complete within `timeout`, at a faster pace than Redis closes one at (ADR-0193 D2); a connection the server owes a reply (a command queued or held, a byte unparsed, a reply not yet offered, its cell stalled) is not closed by `timeout`, and a send is activity (ADR-0193); `tcp-keepalive` applies to connections accepted after the change (ADR-0123); `client-output-buffer-limit` enforces `normal` and `pubsub`, the `slave` class is accepted and inert until M9 replicas exist; a client back under its soft limit starts its count afresh, where Redis 8.0.5 keeps the first time over of a client whose output drained whole; a client's replies are paced where Redis buffers them all, a subscriber's too: past 2 MiB unread (64 KiB a cell above 32 cells) its later commands wait unexecuted until it reads, so a `normal` limit at or above that never closes it, but for replies over 64 KiB rendered whole, up to 32 at once, nor a `pubsub` limit there a subscriber with no message unread: a message waits for no reply and takes no command's room, and it is the messages that meet the limit; `client-output-buffer-limit pubsub 0 0 0`, which in Redis disables the limit (unlimited: a subscriber that does not read is buffered without bound), is a hard limit of 32 MiB here: the subscriber is disconnected past 32 MiB unread, while `CONFIG GET` answers the zeros that were set; for more, set a larger limit, `pubsub 268435456 0 0` (ADR-0249 D10); a client that writes its whole pipeline before it reads can block in its write for good at `timeout` 0; a client the server closes (a limit, `timeout`, `CLIENT KILL`) has its queued commands run and not answered, those that waited for its read among them, where Redis closes at the limit and runs no command behind it (ADR-0249 D8, D11); `save`/`appendonly` are accepted and inert (no RDB/AOF); `doc-path-cache-size` is BootOnly, 0–4,096 entries per cell (default 1,024; 0 disables caching), set by `--doc-path-cache-size`; larger boot requests are refused and slim builds omit the key (ADR-0146) |
| `CLIENT` | partial | M1 | admin | -2 | 5 | 3 | KILL supports the ID filter form; LIST/INFO report the tracked fields (id, name, age, resp, db, sub, psub) — addr/fd are placeholders until peername capture, and idle/cmd/tot-*/buffer gauges are untracked zeros; a client whose end of stream the server has read keeps its LIST row, its `connected_clients` count and its admission share until its replies are sent and its connection closes, where Redis drops them when it reads the end of the stream (ADR-0196 A1.6); a killed subscriber can keep its connection, its LIST row and its admission share for some turns more, as long as PUBLISH's row lets it count, where Redis frees it at once (ADR-0196 D6.6) |
| `LOLWUT` | partial | M1 | readonly | -1 | 0 | 0 | the whole reply is version art (nothing byte-comparable by design) |
| `SUBSCRIBE` | partial | M1 | fast | -2 | 5 | 4 | what a node holds for one connection's subscriptions is bounded at 64 MiB, a fixed charge a name and its bytes at each copy: a command that would pass it answers `-ERR subscription limit reached` whole, before any of its names changes, and the connection and its other subscriptions stand (Redis bounds none; ADR-0248 D8); its confirmations are replies, paced as any (`CONFIG`'s row): subscriptions pipelined past 2 MiB of them unread (64 KiB a cell above 32 cells) wait unexecuted, and a client that writes on before it reads can block in its write, where Redis buffers them all; one command past that much takes effect a window at a time, each as wide, so until its client reads, its later names are not subscribed, and a message can come between two windows' confirmations, where Redis takes every name in one step (ADR-0249 D2, D8) |
| `UNSUBSCRIBE` | partial | M1 | fast | -1 | 5 | 5 | bare-form confirmations emit in the order of the names' bytes (Redis: dict order, which differs from one server to the next); a bare form over more than 1,024 names ends them 1,024 a turn of its cell at most, so a message for a name not yet ended can come between two of its confirmations, never one for an ended name (Redis ends them all in one step; ADR-0248 D1, D10); its confirmations are paced as SUBSCRIBE's: past 2 MiB of them unread, the later names of one command, named or bare, stand subscribed until its client reads, so their messages go on to its output limit and can come between two of its confirmations (ADR-0249 D2, D8) |
| `PSUBSCRIBE` | partial | M1 | fast | -2 | 2 | 2 | same bound and same windows as SUBSCRIBE, a pattern charged for its copy on every cell |
| `PUNSUBSCRIBE` | partial | M1 | fast | -1 | 3 | 3 | same notes as UNSUBSCRIBE |
| `PUBLISH` | partial | M1 | fast | 3 | 4 | 3 | a cell stops counting 16,384 subscribed names a turn as their clients end, or one client of more: past that, a client whose end of stream it read, or that it closed, is in the receiver count and in what PUBSUB answers until a later turn, and is written no other client's message, where Redis drops it at once (ADR-0196 D6.6; reviewed by 2027-01-31); a client that publishes to its own subscriptions and does not read is closed at its `pubsub` limit as in Redis, the messages that wait behind its own unread replies counted (ADR-0249 D10) |
| `PUBSUB` | partial | M1 | readonly | -2 | 8 | 6 | NUMSUB, CHANNELS and NUMPAT read the cells one after another, so a subscription that starts or ends during the command may or may not be counted or listed: a total and a list can be read that were true at no instant, and a name that passes from a subscriber on one cell to one on another can be missed, where Redis answers in one step; all three can hold a client that ended for some turns more, as PUBLISH's row states (ADR-0196 D6.6); CHANNELS lists in the order of the names' bytes (Redis: dict order, which differs from one server to the next; ADR-0248 D4, D10); `INFO stats`' `pubsub_channels` and `pubsub_patterns` are the entries of the answering cell's routing index, not what CHANNELS and NUMPAT answer: they hold a name still subscribing, and one whose subscriber hung up with replies unread, until it closes (ADR-0248 D12); SHARDCHANNELS / SHARDNUMSUB arrive with sharded pub/sub (M3 cut line) |
| `INF.NS` | extension | M1 | admin | -2 | 0 | 0 | namespace registry (M2 durability seam; M4-S19 adds SET and the tiering keys `MEM-BUDGET`, `DISK-BUDGET`, `MUTABLE-FRACTION`, `MAINTAIN-SLICE`, `COLD-READ-QD`, `COMPACTION-DEAD-RATIO`, `COMPACTION-SLICE`, `BLOB-THRESHOLD`, `TIER-IO-MODE` and `TAIL-STALL-TIMEOUT` (ADR-0062); `CREATE … PATH-ENTRIES-MAX n` (1 to 4194304) lowers the entries one `JSON.*` command or `INF.QL` leg may pass on a cell, for the namespace's life: `SET` refuses the key (ADR-0244). A binary older than the key refuses to boot a data directory whose catalog holds one. M4-S26 lifts the refusal of `USE` on a tiered namespace — the string family, `SCAN`, and `DBSIZE` serve tiered namespaces; two extension error classes are live on their writes: `DISKFULL …` (ADR-0063 — disk budget full: new-tier-byte placements; device full: every write) and `STALLED tiered write timed out waiting for flush progress (TAIL-STALL-TIMEOUT)` (ADR-0053 D4 — retryable). Deviations on tiered namespaces: no expiry (the `EXPIRE` family + `SET` expiry options refuse typed; `TTL` = -1 for live keys), non-string families refuse typed, multi-key ops resolve sequentially, and a data directory whose catalog names more than 64 live tiered namespaces is refused at boot, with no migration (ADR-0148 D5, A1.2). A node holds at most 64 tiered namespace lifetimes, a dropped one counted until its runtime owners have ended on every cell: past that a tiered `CREATE` answers `-TRYAGAIN tiered namespace capacity in use` while a dropped one's owners are still ending, else `-ERR tiered namespace limit reached`, before any effect (ADR-0148 D1, ADR-0172 D3). M4-S27 (ADR-0068): `MAXMEMORY`/`EVICTION` on named *memory* namespaces are enforced and Hot via `SET` (`inherit`/`0` reset them); a namespace with its own budget answers the Redis-exact OOM error scoped to that namespace, reclaims only its own keys, and its bytes leave the node `maxmemory` comparison — the node budget bounds the pool, numbered dbs + budget-less namespaces (ADR-0068 A1); durable and tiered namespaces refuse both keys typed (tiered budgets belong to `MEM-BUDGET`). A durable `CREATE`/`DROP` reserves two checkpoint units of its cell's quota before any effect; an exhausted quota answers `-ERR checkpoint identity space exhausted` and changes nothing (ADR-0159 A1.2). A `CREATE` spends a namespace id only when the catalog accepts it, so a refused one leaves the next id unchanged; once the last id (4294967294) is issued, every `CREATE` answers `-ERR namespace identity space exhausted` before any effect, for the data directory's life (ADR-0148 D4, ADR-0172 `IdentityExhausted`). A node holds at most 256 durable-drop tombstones and reserved slots; at the cap the catalog writer alone decides a durable `CREATE` or a `DROP` that leaves a tombstone: it proceeds once the tombstones every cell has checkpointed past retire, it waits for one node-wide checkpoint when that would ready them, and when every held slot waits on an operator or a restart it answers `-ERR catalog limit reached` before any effect (ADR-0189 D6, ADR-0172 `LimitReached`). A cell's cold-read host issues each tiered read one identity pair, at most 2^55 in the host's life; past that every read that must reach the tier file answers `-ERR cold-read identity space exhausted` before any effect, and the reads admitted before still answer (ADR-0181 R4, ADR-0172 `IdentityExhausted`) |
| `INF.CKPT` | extension | M2 | admin | -1 | 0 | 0 | checkpoint operator surface (M2-S20): [CELL k] [WAIT]; WAIT returns after the new MANIFEST is durable — no fork, per-cell timing (ADR-0021); each request spends one unit of its cell's checkpoint quota, and an exhausted quota answers `-ERR checkpoint identity space exhausted` before any request (ADR-0159 A1.2) |
| `BGSAVE` | partial | M2 | admin | -1 | 0 | 0 | maps onto INF.CKPT (fuzzy checkpoint, no fork, no RDB file); SCHEDULE accepted and moot; reply byte-identical; memory-only nodes answer a documented error; an exhausted checkpoint quota answers `-ERR checkpoint identity space exhausted` (ADR-0159 A1.2) |
| `LASTSAVE` | partial | M2 | readonly fast | 1 | 0 | 0 | unix seconds of the newest durable MANIFEST publication this cell has observed; 0 before the first (Redis reports process-start time); the observation can trail the board by up to two bounded sweeps, except after a `WAIT` on the same cell (ADR-0159 A1.4); loading flag docs-derived, not capture-verified |
| `INF.TAKE` | internal | M1 | write fast | -2 | 0 | 0 | fabric-program primitive (ADR-0115): unknown to every client, hidden from COMMAND, executed only on a program-marked Apply; read/delete+TTL, IF value deadline conditionally deletes the matching string snapshot (ADR-0110) |
| `INF.PEEK` | internal | M1 | readonly fast | -2 | 0 | 0 | fabric-program primitive (ADR-0115): unknown to every client; read+TTL, ABS reads a string snapshot with absolute Unix expiry, ABS NOSTATS omits client hit/miss accounting (ADR-0110) |
| `INF.PUT` | internal | M1 | write | -4 | 0 | 0 | fabric-program primitive (ADR-0115): unknown to every client — a client-typed INF.PUT is byte-identical to Redis (unknown command), also under maxmemory; the RENAME/RENAMENX destination leg: `key value deadline [NX]`, absolute Unix-ms deadline or -1, SET's replies; admitted as RENAME is — no DENYOOM — while the arena's own refusal still answers OOM (ADR-0110 third amendment) |
| `JSON.SET` | partial | M3 | write denyoom | -4 | 60 | 60 | S21 corpus exact except parser-specific malformed-input text, a 128-level value (accepted; RedisJSON refuses a parsed value's 128th container) and the composed-depth refusal: a path write whose result would nest past 128 containers answers `ERR document nesting too deep` and changes nothing, where RedisJSON stores a document its own JSON.SET cannot read back — a permanent product boundary (ADR-0042 A1); root sets preserve TTL (as RedisJSON — S22 probe); durable writes use M3-S17 document records; on a database with an index, a write the index cannot take is refused before it changes anything (ADR-0227 D14), where RedisJSON has no index and answers: `ERR index limit reached` (a document past the index's entry or key-bytes cap for one write, an index past its id or heap space, or an index a lost bracket closed whose rebuild cannot run by itself), `OOM index reservation refused` (memory refused for the index's reservation), `TRYAGAIN index capacity in use` (an index a lost bracket closed, while its rebuild runs) and `ERR index bracket limit reached` (a write no index bracket covers: a defect of the server) |
| `JSON.GET` | partial | M3 | readonly | -2 | 106 | 106 | S21 corpus exact except documented large-exponent f64 text and module-specific WRONGTYPE wording; INDENT/NEWLINE/SPACE covered; path match sets capped by doc-max-path-matches; a reply over 64 KiB from another cell is streamed as the client reads it, 32 open on a connection, the commands behind them waiting, and 1,024 at the cell that serves them: 32 clients that each ask for 32 and read slowly can hold them all, and until one ends, or its client has taken nothing for 16 seconds, the next such read there answers -TRYAGAIN reply capacity in use, its connection kept |
| `JSON.MGET` | partial | M3 | readonly | -3 | 8 | 8 | S21 corpus exact; per-key atomicity only — no cross-cell snapshot (each cell serves its key at its own serve time) and one entry limit on each cell its keys lie on, so whether it is refused depends on how they spread; a reply over doc-max-reply-bytes (128 MiB by default), counted over the whole array, answers ERR reply too large and serves nothing, where RedisJSON answers the array |
| `JSON.DEL` | partial | M3 | write | -2 | 8 | 8 | recursive-overlap result count differs from RedisJSON while post-state is identical; on a database with an index it can be refused as JSON.SET's note lists, before it changes anything |
| `JSON.FORGET` | partial | M3 | write | -2 | 2 | 2 | alias of JSON.DEL — inherits its recursive-overlap count difference (S22 probe: the oracle reports 2 where InfinityDB reports 3 raw matches); own S21 corpus case exact; on a database with an index it can be refused as JSON.SET's note lists, before it changes anything |
| `JSON.TYPE` | partial | M3 | readonly fast | -2 | 6 | 6 | RESP2/RESP3 type-name vocabulary and frames are exact in the S21 corpus; past the family's entry limit it is refused, where RedisJSON answers |
| `JSON.NUMINCRBY` | partial | M3 | write denyoom | 4 | 6 | 6 | i64 preserved exactly; i64 overflow errors atomically where the pinned RedisJSON wraps to i64::MIN (S22 probe); non-finite results error on both; value echoes share JSON.GET's large-exponent f64 deviation; on a database with an index it can be refused as JSON.SET's note lists, before it changes anything |
| `JSON.NUMMULTBY` | partial | M3 | write denyoom | 4 | 2 | 2 | same numeric model and deviation classes as JSON.NUMINCRBY; S21 RESP2/RESP3 corpus exact; on a database with an index it can be refused as JSON.SET's note lists, before it changes anything |
| `JSON.STRAPPEND` | partial | M3 | write denyoom | -3 | 4 | 4 | lengths reported in bytes and the implicit legacy root path match the pinned oracle (S21 corpus + S22 probes); past the family's entry limit it is refused, where RedisJSON answers; on a database with an index it can be refused as JSON.SET's note lists, before it changes anything |
| `JSON.STRLEN` | partial | M3 | readonly fast | -2 | 6 | 6 | lengths reported in bytes, matching the pinned oracle (S21 corpus + S22 multibyte probe); past the family's entry limit it is refused, where RedisJSON answers |
| `JSON.TOGGLE` | partial | M3 | write fast | -2 | 4 | 4 | S21 RESP2/RESP3 corpus exact; on a non-boolean the modern path skips and the legacy path errors, as the pinned RedisJSON does; the legacy error text differs from RedisJSON's in path spelling and wording, and no corpus case compares it; on a database with an index it can be refused as JSON.SET's note lists, before it changes anything |
| `JSON.CLEAR` | partial | M3 | write | -2 | 2 | 2 | already-empty containers and zero numbers skip (uncounted), matching the pinned oracle (S21 corpus + S22 probe); past the family's entry limit it is refused, where RedisJSON answers; on a database with an index it can be refused as JSON.SET's note lists, before it changes anything |
| `JSON.ARRAPPEND` | partial | M3 | write denyoom | -3 | 8 | 8 | S21 corpus exact except the composed-depth refusal — an append whose result would nest past 128 containers answers `ERR document nesting too deep` and changes nothing, a permanent product boundary (ADR-0042 A1) — and a 128-level element's refusal text (RedisJSON answers its recursion-limit parse error; both refuse before the key lookup); three-argument form appends one value at the legacy root, a form the pinned RedisJSON rejects with an arity error (S22 probe); on a database with an index it can be refused as JSON.SET's note lists, before it changes anything |
| `JSON.ARRINSERT` | partial | M3 | write denyoom | -5 | 8 | 8 | resolved index outside 0..=len aborts the whole command atomically; RedisJSON can mutate an earlier match before a later index error; on a database with an index it can be refused as JSON.SET's note lists, before it changes anything |
| `JSON.ARRINDEX` | partial | M3 | readonly | -4 | 6 | 6 | scalar needles only (container needles rejected — ADR-0042 D3); mixed-width numbers compare numerically; S21 corpus exact |
| `JSON.ARRLEN` | partial | M3 | readonly fast | -2 | 8 | 8 | S21 corpus exact except module-specific WRONGTYPE error text |
| `JSON.ARRPOP` | partial | M3 | write | -2 | 6 | 6 | out-of-range clamps and empty-array null match the pinned oracle (S22 probes); the popped-value text shares JSON.GET's large-exponent f64 deviation (the oracle echoes a 3e72 literal as 2.9999999999999996e72); S21 corpus exact; on a database with an index it can be refused as JSON.SET's note lists, before it changes anything |
| `JSON.ARRTRIM` | partial | M3 | write | 5 | 6 | 6 | inclusive window and out-of-range clamps; overlapping mixed-type reply/error shape differs from RedisJSON with the same post-state; on a database with an index it can be refused as JSON.SET's note lists, before it changes anything |
| `JSON.OBJKEYS` | partial | M3 | readonly | -2 | 4 | 4 | keys in insertion order, as the pinned RedisJSON returns them (the only order the format has — ADR-0036); S21 corpus exact; past the family's entry limit it is refused, where RedisJSON answers |
| `JSON.OBJLEN` | partial | M3 | readonly fast | -2 | 6 | 6 | S21 RESP2/RESP3 corpus exact; past the family's entry limit it is refused, where RedisJSON answers |
| `JSON.MERGE` | partial | M3 | write denyoom | 4 | 16 | 16 | RFC 7386 at the selected value; null members inside object patches delete keys, while a path-targeted null is literal (ADR-0042 D6); retaining overlaps use one immutable snapshot rather than RedisJSON cascade semantics; missing keys create at the root only; on a database with an index it can be refused as JSON.SET's note lists, before it changes anything |
| `JSON.DEBUG` | partial | M3 | readonly fast | 3 | 4 | 4 | MEMORY reports InfinityDB-attributed record + external document bytes; missing-key and allocator-specific RedisJSON parity are intentionally not claimed |
| `INF.IDX` | extension | M4.5 |  | -2 | 0 | 0 | a command-table row (ADR-0143 A2.1): an InfinityDB extension, its forms' deviations below |
| `INF.QL` | extension | M4.5 |  | -2 | 0 | 0 | a command-table row (ADR-0143 A2.1): an InfinityDB extension, its forms' deviations below |

## Documented deviations (the allowlist, verbatim)

Entries come verbatim from the core `SkipDiff` corpus or the protocol-keyed
RedisJSON allowlist. The candidate still produces well-formed RESP, but the
bytes or post-state differ by an understood, reviewed design decision. What every
`JSON.*` command shares, beside the one case that holds it, is stated last.

### `HELLO`

- identity fields differ by design (L8: server/version)
- identity fields differ; proto switch verified locally
- NOPROTO error text verified in unit tests

### `PTTL`

- same u40 clamp — the remaining TTL is measured to the bound (ADR-0111)

### `INFO`

- section payloads differ (InfinityDB identity/tripwires; run_id/master_replid are one 40-hex node identity, immutable for the process life — ADR-0124); shape client-parseable

### `COMMAND`

- registry is the M0+M1 surface, not the full Redis set
- registry size differs by design
- flags/acl detail differs; arity+keyspec verified in inf-wire
- docs payload not implemented (honest empty map)

### `OBJECT`

- no LRU clock until the eviction engine (M1-E3); honest 0
- popularity scale differs: CMS Morris estimate vs Redis log counter

### `DEBUG`

- `DEBUG JMAP` is removed in Redis 8; InfinityDB accepts it and answers `+OK` without doing anything (`DEBUG SLEEP` and `DEBUG OBJECT` are served, `DEBUG SET-ACTIVE-EXPIRE` is accepted and ignored, and any other subcommand answers an error: see the `DEBUG` row)
- value-address/serialized-length fields are engine-internal

### `PEXPIRETIME`

- deadlines ≥ ~34.8 years clamp to the u40 record bound — the read-back reports the bound, not Redis's i64 instant (ADR-0008, ADR-0111)

### `CONFIG`

- InfinityDB returns the typed M1 key subset
- error detail text differs; both reject
- error text shape differs slightly
- past the boot capacity the node refuses the raise whole (ADR-0123 A1)

### `CLIENT`

- connection ids are engine-internal (cell<<48|seq, ≥ 1, never reused — ADR-0124 D6)
- addr/fd/timing fields differ; field vocabulary matches

### `LOLWUT`

- version art differs by design

### `PUBSUB`

- sharded pub/sub (SSUBSCRIBE family) is the recorded M3 cut line

### `INF.NS`

- InfinityDB extension
- InfinityDB extension; durable live since M2-S08 (node tier — the planeless compat candidate answers its documented no-runtime error)
- InfinityDB extension (M2-S08): named-namespace selection, SELECT-class conn state; durable-mode deviations documented in ADR-0015
- InfinityDB extension (M4-S19, ADR-0062): MEM-BUDGET declares a durable-tiered namespace; the planeless compat candidate answers its documented no-runtime error
- InfinityDB extension (M4-S19, ADR-0062 D3): per-namespace hot-reload; CreateOnly keys (TIER-IO-MODE, COLD-READ-QD) refuse typed

### `INF.CKPT`

- InfinityDB extension (M2-S20): checkpoint trigger; the planeless compat candidate answers its documented no-durable-plane error

### `BGSAVE`

- maps onto INF.CKPT (M2-S20): fuzzy checkpoint, no fork, no RDB file; reply byte-identical on durable nodes; the planeless candidate answers its documented error (node_e2e pins the live reply)

### `LASTSAVE`

- M2-S20: newest durable MANIFEST publication time this cell has observed (it can trail the board by up to two bounded sweeps, except after a `WAIT` on the same cell — ADR-0159 A1.4); 0 before the first save vs Redis's process-start time; the planeless candidate answers its documented error

### `JSON.SET`

- RedisJSON RESP2 `edge-invalid-json`: both reject the malformed input at the first member; parser-specific error text differs
- RedisJSON RESP2 `depth-set-129`: composed depth 129: InfinityDB refuses a write whose result would nest past 128 containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, and its JSON.SET then refuses that document's JSON.GET text — a permanent product boundary (ADR-0042 A1)
- RedisJSON RESP2 `depth-set-128-value`: a 128-level value: InfinityDB accepts it (its bound is 128 containers); RedisJSON refuses a parsed value's 128th container — a permissive difference, a permanent product boundary (ADR-0042 A1)
- RedisJSON RESP3 `edge-invalid-json`: both reject the malformed input at the first member; parser-specific error text differs
- RedisJSON RESP3 `depth-set-129`: composed depth 129: InfinityDB refuses a write whose result would nest past 128 containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, and its JSON.SET then refuses that document's JSON.GET text — a permanent product boundary (ADR-0042 A1)
- RedisJSON RESP3 `depth-set-128-value`: a 128-level value: InfinityDB accepts it (its bound is 128 containers); RedisJSON refuses a parsed value's 128th container — a permissive difference, a permanent product boundary (ADR-0042 A1)
- RedisJSON RESP2 `filter-set-create`: a write that creates a member through a filter: InfinityDB creates it in each matched element and logs the document's full image; RedisJSON answers `Err wrong static path` — a permanent product boundary (ADR-0246 D1, ADR-0239 D6)
- RedisJSON RESP3 `filter-set-create`: a write that creates a member through a filter: InfinityDB creates it in each matched element and logs the document's full image; RedisJSON answers `Err wrong static path` — a permanent product boundary (ADR-0246 D1, ADR-0239 D6)
- RedisJSON RESP2 `filter-set-last-segment`: a write whose path ends in a filter and matches nothing: InfinityDB answers the missing-path error, as for any path with no parent to create in; RedisJSON answers `Err wrong static path` — a permanent product boundary (ADR-0246 D1)
- RedisJSON RESP3 `filter-set-last-segment`: a write whose path ends in a filter and matches nothing: InfinityDB answers the missing-path error, as for any path with no parent to create in; RedisJSON answers `Err wrong static path` — a permanent product boundary (ADR-0246 D1)

### `JSON.GET`

- RedisJSON RESP2 `meter-get-over`: a path that passes more than 4,194,304 document entries: InfinityDB answers `ERR path examined too many entries`; RedisJSON answers any path, however long it runs — a permanent limit (ADR-0217 D13)
- RedisJSON RESP3 `meter-get-over`: a path that passes more than 4,194,304 document entries: InfinityDB answers `ERR path examined too many entries`; RedisJSON answers any path, however long it runs — a permanent limit (ADR-0217 D13)
- RedisJSON RESP2 `edge-wrongtype-get`: InfinityDB uses the core Redis WRONGTYPE envelope; RedisJSON uses module-specific error text
- RedisJSON RESP2 `fuzz-exp-get`: large-exponent f64 parsing and canonical text differ from RedisJSON rounding
- RedisJSON RESP3 `edge-wrongtype-get`: InfinityDB uses the core Redis WRONGTYPE envelope; RedisJSON uses module-specific error text
- RedisJSON RESP3 `fuzz-exp-get`: large-exponent f64 parsing and canonical text differ from RedisJSON rounding
- RedisJSON RESP2 `filter-get-multi`: a filter whose `@` path selects several values: InfinityDB holds a comparison when any of them compares true (the predicate VM's verdict, one with INF.QL's); RedisJSON compares such a path as false — a permanent product boundary (ADR-0246 D3, ADR-0079 D4)
- RedisJSON RESP3 `filter-get-multi`: a filter whose `@` path selects several values: InfinityDB holds a comparison when any of them compares true (the predicate VM's verdict, one with INF.QL's); RedisJSON compares such a path as false — a permanent product boundary (ADR-0246 D3, ADR-0079 D4)
- RedisJSON RESP2 `filter-get-ne-multi`: `!=` in a filter: InfinityDB holds it when a selected value of the literal's type differs, so a missing path or a value of another type is false; RedisJSON holds the negation of `==`, true on a missing path or another type — a permanent product boundary, the predicate VM's verdict (ADR-0246 D3, ADR-0079 D4)
- RedisJSON RESP3 `filter-get-ne-multi`: `!=` in a filter: InfinityDB holds it when a selected value of the literal's type differs, so a missing path or a value of another type is false; RedisJSON holds the negation of `==`, true on a missing path or another type — a permanent product boundary, the predicate VM's verdict (ADR-0246 D3, ADR-0079 D4)
- RedisJSON RESP2 `filter-get-ne-missing`: `!=` in a filter: InfinityDB holds it when a selected value of the literal's type differs, so a missing path or a value of another type is false; RedisJSON holds the negation of `==`, true on a missing path or another type — a permanent product boundary, the predicate VM's verdict (ADR-0246 D3, ADR-0079 D4)
- RedisJSON RESP3 `filter-get-ne-missing`: `!=` in a filter: InfinityDB holds it when a selected value of the literal's type differs, so a missing path or a value of another type is false; RedisJSON holds the negation of `==`, true on a missing path or another type — a permanent product boundary, the predicate VM's verdict (ADR-0246 D3, ADR-0079 D4)
- RedisJSON RESP2 `filter-get-ne-type`: `!=` in a filter: InfinityDB holds it when a selected value of the literal's type differs, so a missing path or a value of another type is false; RedisJSON holds the negation of `==`, true on a missing path or another type — a permanent product boundary, the predicate VM's verdict (ADR-0246 D3, ADR-0079 D4)
- RedisJSON RESP3 `filter-get-ne-type`: `!=` in a filter: InfinityDB holds it when a selected value of the literal's type differs, so a missing path or a value of another type is false; RedisJSON holds the negation of `==`, true on a missing path or another type — a permanent product boundary, the predicate VM's verdict (ADR-0246 D3, ADR-0079 D4)
- RedisJSON RESP2 `filter-get-object-star`: `@.*` in a filter over an object: InfinityDB selects its member values, as `*` does anywhere in a path; RedisJSON's filter wildcard selects nothing on an object — a permanent product boundary (ADR-0246 D2)
- RedisJSON RESP3 `filter-get-object-star`: `@.*` in a filter over an object: InfinityDB selects its member values, as `*` does anywhere in a path; RedisJSON's filter wildcard selects nothing on an object — a permanent product boundary (ADR-0246 D2)
- RedisJSON RESP2 `filter-get-not`: a filter RedisJSON's grammar refuses at its parse (`!`, a number with an exponent): InfinityDB judges it — a permissive difference, a permanent product boundary (ADR-0246 D2)
- RedisJSON RESP3 `filter-get-not`: a filter RedisJSON's grammar refuses at its parse (`!`, a number with an exponent): InfinityDB judges it — a permissive difference, a permanent product boundary (ADR-0246 D2)
- RedisJSON RESP2 `filter-get-exponent`: a filter RedisJSON's grammar refuses at its parse (`!`, a number with an exponent): InfinityDB judges it — a permissive difference, a permanent product boundary (ADR-0246 D2)
- RedisJSON RESP3 `filter-get-exponent`: a filter RedisJSON's grammar refuses at its parse (`!`, a number with an exponent): InfinityDB judges it — a permissive difference, a permanent product boundary (ADR-0246 D2)
- RedisJSON RESP2 `filter-get-null`: a filter operand outside the predicate VM (`null`, path against path, literal against literal, `=~`): InfinityDB answers `ERR unsupported filter operand at offset n` before any read; RedisJSON judges it — a permanent product boundary (ADR-0246 D2, ADR-0079 D8)
- RedisJSON RESP3 `filter-get-null`: a filter operand outside the predicate VM (`null`, path against path, literal against literal, `=~`): InfinityDB answers `ERR unsupported filter operand at offset n` before any read; RedisJSON judges it — a permanent product boundary (ADR-0246 D2, ADR-0079 D8)
- RedisJSON RESP2 `filter-get-descend-path`: an `@` path with `..`, a slice or a union: InfinityDB answers `ERR filter path takes only names, indexes and * at offset n`; RedisJSON walks it — a permanent product boundary (ADR-0246 D2)
- RedisJSON RESP3 `filter-get-descend-path`: an `@` path with `..`, a slice or a union: InfinityDB answers `ERR filter path takes only names, indexes and * at offset n`; RedisJSON walks it — a permanent product boundary (ADR-0246 D2)
- RedisJSON RESP2 `filter-get-path-path`: a filter operand outside the predicate VM (`null`, path against path, literal against literal, `=~`): InfinityDB answers `ERR unsupported filter operand at offset n` before any read; RedisJSON judges it — a permanent product boundary (ADR-0246 D2, ADR-0079 D8)
- RedisJSON RESP3 `filter-get-path-path`: a filter operand outside the predicate VM (`null`, path against path, literal against literal, `=~`): InfinityDB answers `ERR unsupported filter operand at offset n` before any read; RedisJSON judges it — a permanent product boundary (ADR-0246 D2, ADR-0079 D8)
- RedisJSON RESP2 `filter-get-literals`: a filter operand outside the predicate VM (`null`, path against path, literal against literal, `=~`): InfinityDB answers `ERR unsupported filter operand at offset n` before any read; RedisJSON judges it — a permanent product boundary (ADR-0246 D2, ADR-0079 D8)
- RedisJSON RESP3 `filter-get-literals`: a filter operand outside the predicate VM (`null`, path against path, literal against literal, `=~`): InfinityDB answers `ERR unsupported filter operand at offset n` before any read; RedisJSON judges it — a permanent product boundary (ADR-0246 D2, ADR-0079 D8)
- RedisJSON RESP2 `filter-get-regex`: a filter operand outside the predicate VM (`null`, path against path, literal against literal, `=~`): InfinityDB answers `ERR unsupported filter operand at offset n` before any read; RedisJSON judges it — a permanent product boundary (ADR-0246 D2, ADR-0079 D8)
- RedisJSON RESP3 `filter-get-regex`: a filter operand outside the predicate VM (`null`, path against path, literal against literal, `=~`): InfinityDB answers `ERR unsupported filter operand at offset n` before any read; RedisJSON judges it — a permanent product boundary (ADR-0246 D2, ADR-0079 D8)
- RedisJSON RESP2 `filter-get-past-i64`: an integer literal past i64 in a filter: InfinityDB answers `ERR invalid number in path`; RedisJSON reads it as a float — a permanent product boundary (ADR-0246 D2)
- RedisJSON RESP3 `filter-get-past-i64`: an integer literal past i64 in a filter: InfinityDB answers `ERR invalid number in path`; RedisJSON reads it as a float — a permanent product boundary (ADR-0246 D2)
- RedisJSON RESP2 `filter-fuel-get`: a filter test past 4,092 steps (`@.t[*] == 1` over 5,000 values): InfinityDB answers `ERR predicate fuel exhausted` and changes nothing; RedisJSON bounds no test — until 2027-05-31, owner the successor of the predicate fuel rule (ADR-0079 D6, ADR-0246 D5)
- RedisJSON RESP3 `filter-fuel-get`: a filter test past 4,092 steps (`@.t[*] == 1` over 5,000 values): InfinityDB answers `ERR predicate fuel exhausted` and changes nothing; RedisJSON bounds no test — until 2027-05-31, owner the successor of the predicate fuel rule (ADR-0079 D6, ADR-0246 D5)

### `JSON.MGET`

- RedisJSON RESP2 `mget-over-reply-budget`: the whole reply shares one doc-max-reply-bytes budget (128 MiB by default): InfinityDB answers ERR reply too large and serves no element; RedisJSON has no reply budget and answers the array
- RedisJSON RESP3 `mget-over-reply-budget`: the whole reply shares one doc-max-reply-bytes budget (128 MiB by default): InfinityDB answers ERR reply too large and serves no element; RedisJSON has no reply budget and answers the array

### `JSON.DEL`

- RedisJSON RESP2 `edge-del-overlap`: recursive overlap: InfinityDB reports three raw matches; RedisJSON reports two removals; post-state is identical
- RedisJSON RESP3 `edge-del-overlap`: recursive overlap: InfinityDB reports three raw matches; RedisJSON reports two removals; post-state is identical

### `JSON.ARRAPPEND`

- RedisJSON RESP2 `depth-arrappend-129`: composed depth 129: InfinityDB refuses a write whose result would nest past 128 containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, and its JSON.SET then refuses that document's JSON.GET text — a permanent product boundary (ADR-0042 A1)
- RedisJSON RESP2 `depth-arrappend-128-element`: a 128-level element: both refuse it before the write; InfinityDB answers `ERR document nesting too deep`, RedisJSON its recursion-limit parse error — a permanent product boundary (ADR-0042 A1)
- RedisJSON RESP3 `depth-arrappend-129`: composed depth 129: InfinityDB refuses a write whose result would nest past 128 containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, and its JSON.SET then refuses that document's JSON.GET text — a permanent product boundary (ADR-0042 A1)
- RedisJSON RESP3 `depth-arrappend-128-element`: a 128-level element: both refuse it before the write; InfinityDB answers `ERR document nesting too deep`, RedisJSON its recursion-limit parse error — a permanent product boundary (ADR-0042 A1)

### `JSON.ARRINSERT`

- RedisJSON RESP2 `edge-get-after-abort`: InfinityDB validates the full match set before commit; RedisJSON mutates an earlier match before a later index error
- RedisJSON RESP2 `depth-arrinsert-129`: composed depth 129: InfinityDB refuses a write whose result would nest past 128 containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, and its JSON.SET then refuses that document's JSON.GET text — a permanent product boundary (ADR-0042 A1)
- RedisJSON RESP3 `edge-get-after-abort`: InfinityDB validates the full match set before commit; RedisJSON mutates an earlier match before a later index error
- RedisJSON RESP3 `depth-arrinsert-129`: composed depth 129: InfinityDB refuses a write whose result would nest past 128 containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, and its JSON.SET then refuses that document's JSON.GET text — a permanent product boundary (ADR-0042 A1)

### `JSON.ARRLEN`

- RedisJSON RESP2 `edge-wrongtype-arrlen`: InfinityDB uses the core Redis WRONGTYPE envelope; RedisJSON uses module-specific error text
- RedisJSON RESP3 `edge-wrongtype-arrlen`: InfinityDB uses the core Redis WRONGTYPE envelope; RedisJSON uses module-specific error text

### `JSON.ARRTRIM`

- RedisJSON RESP2 `edge-trim-overlap`: overlapping mixed-type matches reach the same post-state; RedisJSON returns a path error while InfinityDB reports per-match length/null results
- RedisJSON RESP3 `edge-trim-overlap`: overlapping mixed-type matches reach the same post-state; RedisJSON returns a path error while InfinityDB reports per-match length/null results

### `JSON.MERGE`

- RedisJSON RESP2 `edge-merge-overlap-get`: InfinityDB computes retaining overlaps from one snapshot and lets a changed ancestor supersede descendants; RedisJSON cascades descendant results
- RedisJSON RESP2 `depth-merge-129`: composed depth 129: InfinityDB refuses a write whose result would nest past 128 containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, and its JSON.SET then refuses that document's JSON.GET text — a permanent product boundary (ADR-0042 A1)
- RedisJSON RESP3 `edge-merge-overlap-get`: InfinityDB computes retaining overlaps from one snapshot and lets a changed ancestor supersede descendants; RedisJSON cascades descendant results
- RedisJSON RESP3 `depth-merge-129`: composed depth 129: InfinityDB refuses a write whose result would nest past 128 containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, and its JSON.SET then refuses that document's JSON.GET text — a permanent product boundary (ADR-0042 A1)
- RedisJSON RESP2 `filter-merge-create`: a write that creates a member through a filter: InfinityDB creates it in each matched element and logs the document's full image; RedisJSON answers `Err wrong static path` — a permanent product boundary (ADR-0246 D1, ADR-0239 D6)
- RedisJSON RESP3 `filter-merge-create`: a write that creates a member through a filter: InfinityDB creates it in each matched element and logs the document's full image; RedisJSON answers `Err wrong static path` — a permanent product boundary (ADR-0246 D1, ADR-0239 D6)

### `JSON.DEBUG`

- RedisJSON RESP2 `s15-debug-missing`: missing document: InfinityDB returns null; RedisJSON returns integer 0
- RedisJSON RESP2 `edge-debug-memory`: InfinityDB reports canonical document attribution; RedisJSON reports module allocator bytes
- RedisJSON RESP3 `s15-debug-missing`: missing document: InfinityDB returns null; RedisJSON returns integer 0
- RedisJSON RESP3 `edge-debug-memory`: InfinityDB reports canonical document attribution; RedisJSON reports module allocator bytes

### `INF.IDX`

- InfinityDB extension (M4.5-S10, ADR-0216 D3): a table command, no Redis equivalent; the program needs the node control plane, which the planeless compat candidate lacks (infinityd's index_ddl test pins the live replies). `CREATE`, `DROP` and `REBUILD` answer `+OK` or one error line, the same bytes in RESP2 and RESP3
- InfinityDB extension (M4.5-S10): the node's fold of every cell's rows, arrays of bulk strings and integers, the same bytes in RESP2 and RESP3 (no RESP3 map). An element a cell, in cell order: `[cell, rows, reclaim]`. A row is 14 names, each before its value: `name`, `ns`, `id`, `generation`, `state`, `cell_state`, `entries`, `bytes`, `served`, `kept`, `parked`, `parked_by`, `mark`, `waiting_log`; `name`, `state`, `cell_state` and `parked` are bulk strings, the others integers. `reclaim` is `entries` and `chunks`, each before its integer
- InfinityDB extension (M4.5-S10, ADR-0216 D3, D9): the record retired, every cell's tree detached into its reclaim queue and freed by MAINTAIN after the reply
- InfinityDB extension (M4.5-S10, ADR-0216 D3): a new generation, every cell's tree truncated in place and walked again
- InfinityDB boundary (M4.5-S10, ADR-0024): an index declares on a named namespace only; one on a numbered database (`db0` to `db15`) is refused `ERR indexes on numbered databases are not supported`, a product boundary with no expiry
- InfinityDB boundary (M4.5-S10, ADR-0072 D8a): no index declares on a tiered namespace (`MEM-BUDGET`): the refusal is `ERR index on a tiered namespace`, before any cell or the catalog holds anything
- InfinityDB boundary (M4.5-S10): an index path holds member steps, array indexes and `[*]`; `..`, a slice, a union and a filter, which the `JSON.*` commands read, answer `ERR invalid index path`

### `INF.QL`

- InfinityDB extension (M4.5-S11, ADR-0143 A2): `INF.QL '<statement>' [cursor]` runs one statement of the PartiQL subset (`docs/partiql-subset.md`) and answers one page; a word past the cursor is `ERR syntax error`. No Redis command has it, so no case byte-compares; infinityd's ql_page test pins every reply below but the index refusals' and `.SCAN`'s, whose own tests pin them. A leg over a namespace created with `PATH-ENTRIES-MAX n` passes at most n document entries on its cell; past them the statement answers as for a leg whose meter is spent (ADR-0244)
- InfinityDB extension (M4.5-S11, ADR-0237 D8 and A2): a `$key` point is served on its key's owner: its page is the record's one pair or none, the cursor null; its `COUNT(*)` is `[1, 1]` for a match, `[0, 1]` for a live record rejected or not a document, `[0, 0]` absent or expired. A `FROM <ns>.SCAN` statement walks each cell's records in its table's order, one cell after another, and a drain to the null cursor holds once each record live throughout it; its `COUNT(*)` pages are what matched and the records the walk read. A page whose owning cell already holds its most waiting scan legs is `TRYAGAIN scan capacity in use`, the cursor unchanged. A document past one leg's stored bytes, a point's or a stub a range or `.SCAN` page meets, is fetched alone from its owner, its page that one pair, the document's bytes those `JSON.GET` answers
- InfinityDB extension (M4.5-S11, ADR-0141 D4): a `SELECT *` page is a two-element array, the same bytes in RESP2 and RESP3 but for the null: the cursor, then each match's key and its `JSON.GET` text, in index order. The cursor, at most 1,768 characters, is sent back unchanged after the statement; on the last page it is null (`$-1`, RESP3 `_`). An empty page with a cursor is not the end
- InfinityDB extension (M4.5-S11): a `SELECT COUNT(*)` page is the cursor, then this page's count and what it examined (index entries; a point's one record; `.SCAN`'s records), two integers; a client sums the pages
- InfinityDB extension (M4.5-S11, ADR-0172 D1): a cursor that does not decode or is another statement's is `ERR invalid cursor`, as `SCAN` answers; an index cursor whose index, namespace or cell count moved is `ERR stale query, re-issue the statement`; a `.SCAN` cursor whose run, namespace or table changed is `ERR scan restarted, re-issue the statement`, and a `COUNT(*)` summed before it is void
- InfinityDB extension (M4.5-S11, ADR-0172 D1): an index that cannot serve answers `TRYAGAIN index capacity in use` or `ERR index limit reached`, a scan pace that is full `TRYAGAIN scan capacity in use`; a refused statement is `ERR` and its `docs/partiql-subset.md` §7 text
- InfinityDB extension (M4.5-S12, ADR-0143 A2): `INF.QL EXPLAIN '<statement>'` compiles the statement as `INF.QL` would and runs nothing: one bulk string, the same bytes in RESP2 and RESP3, of newline-ended lines (namespace id, projection, limit, the access step with its index and bounds, the residual). A refused statement answers its line; a word after it, the arity error

### The `JSON.*` family

What every `JSON.*` command shares; it makes each with a path `partial` at least.

- **The entry limit, permanent.** A command may pass 4,194,304 (2²²) document entries on a cell (a namespace created with `PATH-ENTRIES-MAX n` lowers it to n), each loop over document data charged by the entries it passes ([jsonpath-subset.md](jsonpath-subset.md), *The entry limit*). Past them it answers `ERR path examined too many entries` and changes nothing; RedisJSON answers any path, however long it runs. Refused: six nested `..name` over a 40-deep object; six nested 16-member unions over a 40-deep nest; one `..` over about 1.4 million entries; a negative index into about 2.1 million elements; a negative-step slice over about 2,900; `JSON.ARRLEN` or `JSON.OBJLEN` of a container over the limit; `JSON.ARRINDEX` over about half of it (a third for strings of the needle's length), or against a 4 MiB string of that length more than about 63 times; a `JSON.MERGE` of about 115,000 keys a side, of one key into about 2 million, or whose sites write more than about 256 MiB. A reply of b bytes leaves b / 64 fewer entries to its command's paths: at 128 MiB, half. No build or configuration raises the limit (ADR-0217 D13).
- **The entry limit and the cells, permanent.** The limit holds a command on each cell it runs on: a `JSON.MGET` whose keys lie on several cells spends one on each, so whether it is refused depends on how its keys spread. One limit across cells would be state the cells share (ADR-0217 D13).
- **Pipelined commands, until 2027-05-31.** The limit bounds a command and not a pipeline: pipelined commands, each under it, run one after another on their cell, and a command of another connection there waits for them all. Owner: the foreground budget that splits them across loop iterations (ADR-0168 D9, ADR-0217 D13).
- **A filter's test steps, until 2027-05-31.** One filter test (`[?(…)]` over one child) runs at most 4,092 steps, the cap of every predicate evaluation: past them the command answers `ERR predicate fuel exhausted` and changes nothing, where RedisJSON bounds no test. A test over a child of more than about 4,000 values is refused. Owner: the successor of the predicate fuel rule (ADR-0079 D6, ADR-0246 D5).
- **Filter expressions, permanent.** A filter is judged by the predicate VM `INF.QL` runs, so its verdict is that VM's, not RedisJSON's: a comparison holds when any value its `@` path selects compares true, and a path selecting nothing or a value of another type compares false, so `!=` is not the negation of `==` (RedisJSON holds `@.no != 1` on a missing path and compares a path of several values as false); `!` is accepted, and so is an exponent. An `@` path takes names, indexes and `*`; `null`, a `$` path, path against path, literal against literal, `=~`, functions, `..`, slices and unions inside a filter, a fifth filter in a path and a filter nesting past 32 levels are refused with a typed error, and an integer past i64 is an invalid number. A write that creates a member through a filter creates it in each matched element, where RedisJSON answers `wrong static path` (ADR-0246 D2, ADR-0239 D6).

## Durable write backpressure (extension surface, L8 note — M4.5-S27, ADR-0083)

Durable namespaces under log-staging pressure **pace** (the reply is
delayed while the command stays suspended) instead of erroring — every
path, local and fabric-routed (ADR-0083 D1). That wait has no bound yet while
other writes keep the buffer full ([deployment](deployment.md), *Durable writes
that outrun the disk*). Redis has no equivalent
surface (no durable log). Mainstream Redis clients do not auto-retry
`-BUSY`, which is why refusal is not the design response to pressure;
the remaining typed `-BUSY` emitters are the document exact late
admission and the tiered cold-read queue cap, both counted
(`log_admission_busy`) and expected ≈ 0 — a climbing rate is a finding,
not designed behaviour. The first of them judges an edit in place too: a
`JSON.NUMINCRBY`, `JSON.NUMMULTBY` or `JSON.TOGGLE` of a document whose image
is within some 300 bytes of the staging bound below (1,500 under the longest
key, and four more for each byte of its path) can answer it while other writes
wait in the buffer. One more is a tiered command's: when other clients
or compaction move its key's record inside every wait of it, past 32 restarts
it answers `BUSY the key kept changing under this command's cold reads —
retry`, with nothing of that key changed. More than 32 clients that rewrite
one blob key at the same moment reach it, by a plain `SET` too; an inline
value is in RAM from the first of them, and the rest wait for nothing.
`tiering_write_replans` counts the restarts of writes and deletes. A durable
write whose record can never fit the
staging domain, plain or tiered, refuses up front with typed
`ERR write exceeds durable log staging capacity` — non-retryable by
design (ADR-0083 D2, ADR-0221 D3; retrying it is a livelock). That bound is
the staging buffer minus the frame framing: **4 MiB − 44 B at the
default `--log-staging-mib 4`** (2 MiB − 44 B under the measured
`--frames-in-flight 3 --log-staging-mib 2` arm, ADR-0087 D1). It is judged per
command, by a conservative estimate of all the command logs: a `SET` is refused
from about 190 bytes plus twice the key under it, and an `MSET` by its pairs
together, though each would fit (a document by its exact record and an expiry's,
which it need not have). A tiered
namespace judges pair by pair, each by its record and 40 bytes. The bound is below the
16 MiB − 1 record-format cap memory namespaces honour in full; tiered
namespaces route values at or above `BLOB-THRESHOLD` out of line, where the
record is a 24-byte reference, and a value between the bound and the threshold
is refused. When the log cannot make its next segment, every durable write is
refused `ERR durable write refused: log storage exhausted (NOSPACE)` until a
truncation frees one; a write that meets a full buffer first waits for the
frames already staged and is then refused (ADR-0221 D3). Reads and memory
namespaces serve on. The barrier class (`--barrier-class`, ADR-0086) and the
frame pipeline depth do not move the bound; only the staging buffer size does.
The pipeline depth is class-derived since the ADR-0087 fourth amendment
(2026-08-22): `--frames-in-flight auto` resolves to 3 under the FUA class and 1
under FLUSH, both at 4 MiB buffers — the record bound is the same in either.
Segment recycling (M4.5-S39b, ADR-0090; `--no-segment-recycle` turns it off)
changes which file the next log segment is, never a client-visible semantic;
its pool wait (ADR-0090 D9, `--recycle-wait off|quarter|eighth`) only moves
when the next segment file is created.
`infinityd --conn-default-ns NAME` (M4.5-S40, off by default) starts every
accepted connection as if it had sent `INF.NS USE NAME` — an operator opt-in
for clients that cannot send a per-connection prelude (`memtier_benchmark`,
drop-in Redis clients wanting a durable default); `SELECT` and `INF.NS USE`
still work. A name that does not exist (or names a topic) leaves the connection
fail-closed: data commands error until `SELECT` or a successful `INF.NS USE`;
inspection and `INF.NS CREATE` remain available. It never falls through to db0.
Redis has no equivalent.

`FSYNC everysec` namespaces ack on apply and fsync on a 1 s tick, as
`appendfsync everysec` does. On a disk that keeps up, a power loss can lose
about the last second of acked writes. That is no hard limit: the tick's flush
waits for the log writes in flight and for every flush the cell already has out
(a finished log segment's, the next segment's, a large value's file), so a
write is safe after up to one second, plus those flushes, plus its own. Where a
flush takes a few milliseconds this adds milliseconds; where it takes half a
second, a write can stay unsafe for several seconds. A write that may not be
lost belongs in an `FSYNC always` namespace.

A killed process loses the `everysec` records that are still in its memory, the
**process-crash** exposure. Under the frame-fill policy (ADR-0277; on by default
at `--fill-window-us 1000`, 0 turns it off) a frame that nothing waits for may
hold un-sealed for up to the window before it is written, on either barrier
class, so the exposure is about 1 ms of writes per cell and the log write in
flight, where Redis's AOF buffer reaches the page cache every event loop. A cell
with nothing else to do wakes on a whole millisecond, so there it is under 2 ms.
It is longer while a frame waits for something else:
for the log writes in flight before a flush or a new segment, or for the
flushes of large values written beside it, which on a slow disk can take
seconds. The fill window adds at most its own length to the power-loss window;
`always` acks are never held (their frames carry the barrier the ack waits on).

That one log write can hold much. A cell on the FLUSH class has one out at a time,
three on the FUA class. While they last, `everysec` writes are answered and wait in
the next staging buffer, and then go out as one frame. So where the disk or a busy
machine is slow to take a write, a kill can lose all that a cell answered since the
last one that ended: at most the buffers it has, two of `--log-staging-mib` on the
FLUSH class and four on the FUA class, 4 MiB each by default. No limit in time
stands beside that yet (ADR-0263 D2 is not built). `always` loses no acked write.

On the FLUSH class (a device the probe ruled `flush`, or `--device-probe off`
with no model) a due barrier frame on a packed segment may wait, bounded, for
the round of clients it just acked to re-arrive (M4.5-S43, ADR-0092; on by
default at `--flush-group-window-us 250` since the binding A/B of 2026-08-26;
0 turns it off; inert under the FUA class): an `always` ack may then arrive up
to 250 µs later than its barrier alone would allow, and `everysec` records
riding that held frame carry the same ≤ 250 µs of extra process-crash exposure.
The power-loss window is unchanged; durability semantics are unchanged.

A **clean stop** (`SIGTERM`/`SIGINT`, ADR-0231) keeps every acked write of
every class: each cell stops admitting, flushes and closes its connections (a
pipeline still arriving is answered up to the stop — every executed command is
answered — then a FIN), publishes a stop checkpoint (`--shutdown-checkpoint
on|off`, default on: the next boot replays nothing) and lands its final sync;
the node exits 0 only once every cell is drained, else 1: past
`--shutdown-timeout-ms` (10 000, Redis's `shutdown-timeout`) by a cell still
draining, its phase named, or 5 s later by the node's own bound where no cell can,
the cells not ended named.
The `everysec` window is a crash property only. Redis's `SIGTERM` handler fsyncs
the AOF and closes clients without answering them; `SHUTDOWN` the command stays
absent (below).

## Absent (owner milestone)

| Family | Arrives |
|---|---|
| Persistence admin (SAVE, …) | M9 — RDB import/export |
| SHUTDOWN | M9 — persistence admin; the operator's stop is SIGTERM/SIGINT (ADR-0124) |
| Hashes, lists, sets, zsets, bitmaps, bitfield, HyperLogLog | M5 — data types |
| Keyspace notifications, SLOWLOG, MONITOR, sharded pub/sub (SSUBSCRIBE/SPUBLISH) | M5 |
| Connection control (RESET) | M6 (RESET pairs with transaction state) |
| MULTI / EXEC / WATCH / DISCARD, EVAL / Lua, FUNCTION, WAIT | M6 — transactions |
| Streams (X*), AUTH / TLS / ACL, CLIENT TRACKING | M7 |
| `JSON.RESP` | Never — deprecated upstream; declared absent |
| Vector sets | M8 |
| Replication / cluster admin | M9+ |

---

Performance claims are never made here (L10).
