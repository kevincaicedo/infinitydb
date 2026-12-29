# M4.5 interface freezes — indexes & query (draft until M4.5 exit)

Companion to `interfaces-m0.md`/`interfaces-m2.md`, same contract: these
interfaces freeze at **M4.5 exit**; changing a frozen one
afterwards requires an ADR. Until the milestone exits they are *drafts* —
changes before exit still record their reasoning in the owning ADR.
Status column tracks arrival.

| Interface | Crate | Status |
|-----------|-------|--------|
| Ordered-map API (insert/remove/range-cursor over (typed key bytes, ref); re-seek cursors, never pinned) | `inf-store` | implemented (M4.5-S01 — `OrderedMap` over the `Fixed8`/`VarKey` schemes, `OrderedCursor`; arena/node layout internal; `OrderedMap::new` takes the instance's stamp, minted by the cell's one `InstanceIssuer`, and there is no `Default`; a cursor's hint is honoured only by the instance and mutation count that issued it, and otherwise the cursor re-seeks from the resume pair it owns, ADR-0213) |
| Typed index-key encoding v1 (order-preserving; version bound out-of-band) | `inf-store` | implemented (M4.5-S02, ADR-0074 — `index_key`; `INDEX_KEY_ENCODING_VERSION = 1` binds in the registry + sidecar header, never in key bytes) |
| Index registry entry `{id, generation, ns, path program bytes, key type, state}` | `inf-store` | implemented (M4.5-S03, ADR-0216 D10 — `IndexSpec`/`IndexRegistry`, per cell; `INDEXES_PER_NODE_MAX = 64`) |
| Index catalog persistence (namespace-catalog payload **v3**; v2 byte-identical while pristine) | `inf-store` (encoding) / `inf-server` (swap) | implemented (M4.5-S03, ADR-0216 D11 — index records + never-regressing id/generation counters ride the `META` swap; `fuzz_catalog` in the same PR) |
| Declaration lifecycle {declared → backfilling → ready}, retirement and reclamation + fleet-readiness aggregation | `inf-store` / `inf-server::control` | implemented (M4.5-S03, ADR-0216 D1–D3, D7–D9 — explicit invalid-transition rejection; `IndexBoard` per-cell × per-slot ready generations; catalog `ready` ⟺ every cell reports the exact generation) |
| Cursor/compile binding gate `{ns, index id, generation}` | `inf-store` | implemented (M4.5-S03, ADR-0216 D13 — `IndexRegistry::validate_binding`, typed `{UnknownIndex, StaleGeneration, NotReady}`; S09/S11 consult it) |
| At-mutation maintenance hook (a bracket around each indexed write — pre-image evaluation at its begin, each document funnel's admit of its post-image with the trees' reservation before the record changes, the diff applied from that capacity at its commit, ADR-0072 D3, ADR-0227 D5 — plus the record-death and overwrite removal sites) | `inf-store`/`inf-server` | implemented (M4.5-S04; mechanics ADR-0227 — alias-group identity, coverage by entry point and full key, bounded enumeration; attach-block custody, the keyed-hash pk ref (`KeyHasher`, ADR-0232 — `hash64(key)` before 2026-08-28), the numbered-db funnel bracket, death hook + truncate + replay arm, the funnels' admit) |
| Backfill state machine (MAINTAIN slices, resumable watermark) | `inf-store` | implemented (M4.5-S05, ADR-0216 D7, D14–D17 — store-resident walk, volatile resume-only watermark (crash ⇒ restart), per-index jobs, slot = id-rank, MAINTAIN-edge catalog flip) |
| Index checkpoint sidecar v1 (`.ick` v2 tag 0x06) | `inf-log` | implemented (M4.5-S06, ADR-0250; tag 0x06 on `.ick` v2, framed `{tag, body_len, entry_count}` before the footer like every section, CRCs in the footer's digest chain, outside the per-namespace entry counts, one namespace per section, each body bound to `{index id, generation}` and the key-encoding version, ADR-0073 — 36-byte self-describing body meta `{ns, index id, generation, key-encoding version, key scheme, flags, entries_before, total_entries}` + strictly-ascending `(typed key bytes, entry_ref)` pairs, FINAL-closed streams; the only *soft* body class: damage rebuilds one projection, never refuses a boot) |
| Access-program form v1 | `inf-query` | implemented (M4.5-S09, ADR-0080 — `access::AccessProgram`: one access step + residual + page spec, serialized/versioned, `from_bytes` trust boundary; EXPLAIN rendering golden-pinned) |
| PartiQL subset v1 (grammar + total compiler + statement cache) | `inf-query` | implemented (M4.5-S09, ADR-0080 — `partiql::compile`/`StatementCache`/`CatalogView`; contract: `docs/partiql-subset.md` + the 303-case golden suite) |
| Predicate VM bytecode v1 | `inf-query` | implemented (M4.5-S07/S08, ADR-0079 — `predicate::PredicateProgram` + `PredicateVm`; two meters: fuel, and the command's `EntryMeter`, which `PredicateVm::eval` borrows from its caller and its path walks and string compares charge; a spent one answers `TooManyEntries` with fuel left, apart from `FuelExhausted`; no suspension point (ADR-0217 D11)) |
| JSONPath filter seam (`NodeFilter`, `FilterPath`, `CompiledPath`, `eval_filtered`/`apply_filtered`) | `inf-doc` (grammar, walk, seam) / `inf-query` (`VmFilters`) | implemented (M4.5-S13, ADR-0246 — the invariants below, under *Filter surface*) |
| Resumable JSON serializer (a document's bytes stepped through check → measure → emit, each step under a byte budget and a work budget, into a caller's sink) | `inf-doc` | implemented (M4.5-S45 — `OwnedEmit<Check \| Measure \| Emit>`, `StepBudget { bytes_max, nodes_max }`, `EmitSink`, `EmitStep`, `EmitError`; a step passes its byte budget by at most `limits::EMIT_OVERSHOOT_BYTES_MAX` and its work budget by one value; the measured length is the emitted length; plain documents only, the interned form refused) |
| `QueryOp`, opcode 11 at codec v0 (ADR-0237 D6) | `inf-fabric` | the codec built: `QueryLeg::Range`, `QuerySeek` `After`/`At`/`Within`, `PageReply` the body of its `Reply`; the count leg `QueryLeg::Count`, answered by `CountReply` (ADR-0237 D7); the fetch leg `QueryLeg::Fetch`, a point's or a stub's one record, answered by a `PageReply` or `StreamReady` (ADR-0237 D8); the scan leg `QueryLeg::Scan`, a cell's record table walked from a scan position, answered by a `ScanReply` (ADR-0237 A2); the peer legs (`inf_query::leg`) and the coordinator built, a `.SCAN` page one leg on one cell at the cell's pace (ADR-0241 D6) |
| Cursor wire format (ADR-0142 D4, A2): base64 (RFC 4648 §4, `=` padded) of a little-endian frame: magic `0x4351` (`QC`), version 1, variant 1 a merge's `W`, variant 2 a count drain's position and cell, `limit_remaining` 0 for a statement without `LIMIT`, a CRC32C trailer over `[0, len − 4)`; at most 1,324 bytes and 1,768 characters | `inf-query` | built (M4.5-S11-page): `query/cursor.rs`, one encoder and one decoder (the text's length, base64, the decoded length, the trailer, the frame: `BadCursor`; the live cells, namespace, index, generation: `StaleCursor`), fuzzed by `fuzz_query_cursor`; variant 3, a scan's: a table position, or a cell's start with `instance`, `home` and `in_group` 0 (`instance` 0 with `home` or `in_group` set is `BadCursor`); a `stride` past the live table's mask answers `ScanRestart` at its leg, never in the decoder (ADR-0241 D4.1) |

## Registration surface (M4.5-S03; ADR-0216 D10, ADR-0072 D2)

- **Per-cell registry:** `Keyspace::idx_create / idx_registry[_mut] /
  ns_has_indexes` in `inf-store` (`idx_drop_finish`, an inline free, is
  test-support alone: a `DROP` detaches into a reclaim slot). DDL-rate only; the
  mutation path consults a cached per-namespace flag (S04 wires it) —
  never the registry.
- **Lifecycle (ADR-0216 D2, D3, D9):** `IndexRegistry::set_catalog_state /
  set_cell_state` admit declared → backfilling → ready; no edge leaves
  `ready` inside a generation. `rebuild` is legal from every state and
  answers `StaleGeneration` at or below the current generation. `INF.IDX`'s
  programs (M4.5-S10) run under the DDL ticket: a validate fan that
  reserves, the writer's delta, an apply fan by its receipt (`idx_*_validate`
  / `idx_*_apply` in `inf-store`, `plane/idx_ddl.rs`). `DROP` is
  retirement, a durable catalog write that removes the declaration, then on
  each cell the tree's detach into the cell's reclaim queue (64 slots,
  `CapacityBusy(Index)` when full), freed by the MAINTAIN trim a budget at a
  time and attributed to the cell until then. `REBUILD` truncates the tree in
  place at the new generation. No path sets `dropping`, which a legacy
  record alone carries (Restart, below).
- **Persistence (ADR-0215 D3, ADR-0216 D2, D4):** declarations ride the
  namespace catalog (payload v3) through the control thread's `META`
  swap, and the catalog writer owns them: its `IndexBook` (at most 64
  records and the two counters, seeded from the boot catalog) is the only
  source of a payload's index section, and a namespace request's export
  (`NsExport`) has no index section, by type. A DDL program reserves an id
  and a generation under its ticket (`DdlTicket::reserve_index_id`,
  `reserve_index_generation`, read from counters the writer alone
  publishes after each swap; `IdentityExhausted(Index)` past the last)
  and sends one declaration delta, `ControlHandle::request_index_{create,
  retire,rebuild}`. The writer judges it in `IndexBook::apply` (a `Create`
  names the counters' next pair on a live, untiered namespace with the
  name free and fewer than 64 records; `Retire` and `Rebuild` name the
  exact pair, from any state, a `Rebuild` the generation counter's next):
  a refusal writes nothing and is counted (`idx_delta_refused`); an
  acceptance moves the book and the counters, swaps `META`, and only then
  answers through the request's slot and the catalog word, so its receipt
  (`IndexDeclared`, `IndexRetired`, `IndexRebuilt`) proves it durable. A
  namespace `DROP` the writer accepts takes its index records in the same
  payload.
- **Readiness:** cells publish `(slot, generation)` to
  `inf-server::IndexBoard` from MAINTAIN (S05); the catalog flips
  `backfilling → ready` only on `fleet_ready` — generation-exact, so
  stale reports after a rebuild read as not-ready. The durable `ready` is
  cell 0's `ReadinessDelta { id, generation }` (ADR-0216 D20), never
  awaited: the writer applies it from `Declared` or `Backfilling`
  (`idx_readiness_applied`, one swap for up to 64 queued deltas),
  confirms it on a `Ready` record (`idx_readiness_confirmed`, no write),
  and drops it for any other pair (`idx_delta_stale`). After each swap
  and at boot the writer rewrites every `IndexBoard::hint` slot from its
  book (the generation of the record at that rank when `Ready`, else 0);
  cell 0 sends again each tick, at most once an index, while the hint
  differs from what it serves.
- **Restart (ADR-0216 D8):** declarations survive as catalog records;
  runtime state regresses to `backfilling` (the pre-crash-`ready` hint
  retained for S06's sidecar load); a legacy `dropping` record is read
  as retired, seeded neither by the writer nor by a cell, and is gone
  from the first payload the writer swaps; generations never bump at
  boot.
- **Accounting (ADR-0216 D12):** `idx_tree_bytes`/`idx_slack_bytes` are
  L5 domains folded into `MemoryReport`, `INFO memory`, and the
  namespace budget comparison (`MAXMEMORY` counts index bytes).
- **Teardown:** `FLUSH*`, a rebuild, a sidecar's discard and a boot
  veto's discharge empty an index's tree in place (`IndexTree::truncate`,
  O(1), no allocator call); its chunks stay in `idx_tree_bytes` as spares.
  `Keyspace::idx_trim_tick` (MAINTAIN, one Maintenance unit an allocation)
  frees them, all but one a pool, with the room of a pool's table that
  they leave under a quarter full, and an eviction pass over its target
  frees the spares that target counts before any key. `INFO`, this cell:
  `idx_trim_allocations` and `idx_tree_unsliced_drops` (chunks a drop
  freed at once) and `idx_reserve_short` are counters of the boot,
  `idx_heap_free_bytes` and `idx_heap_pinned_bytes` gauges.

## Maintenance surface (M4.5-S04; mechanics ADR-0139, which supersedes ADR-0076)

- **Construction extension, not built:** ADR-0160 specifies borrowed
  program views, fallible attachment ownership and preparation before
  local registry/attachment publication.
- **Tree custody (ADR-0227 D1):** each `CellStore` owns its namespace's
  trees in an attach block (`index_maint::CellIndexes`) — the
  maintenance-facing cache of the registry, resynced at DDL transitions,
  seed, and lazy materialization. `IndexTree`'s key scheme is private.
- **The ref is hash evidence; identity is the full key (ADR-0227 D2).**
  An entry is `(typed key bytes, PkRef)`, `PkRef` = the keyed hash of the
  document's key (`KeyHasher`, ADR-0232). Two keys can share a ref, and
  two such documents with an equal indexed value share **one** entry, so
  an entry is a fact about the ref's *alias group* `G(h)` — every
  physically present record whose full key hashes to `h`:
  - *Removal* happens only after a complete enumeration of the group
    found no other member that holds the key; otherwise the entry stays
    (`idx_alias_kept`). `OrderedMap::remove` / `IndexTree::remove` take
    an `&AliasView` beside the entry ref they remove, and a shipping build
    constructs one only inside `index_alias`; the two are tied by a
    `debug_assert_eq!`, and the view carries no borrow of the index, so a
    release build does not check that the view enumerated the ref it
    removes.
  - *Insertion* finding the pair present is legal iff an alias holds it.
  - **Resolution (rule 5 — the contract S11, S12, S14 consume; not built
    here):** a ref is resolved by enumerating `G(h)` through
    `index_alias`, never by first match. `|G| = 1`: that document.
    `|G| > 1`: a member is served iff it holds the key, re-evaluated;
    `COUNT(*)` counts members that hold it. `|G| = 0` is a violated
    invariant: typed error, the index degrades on that cell.
  - **Position (rule 6):** inside a group, order and resume position are
    decided by the full primary key. No client-visible token carries a
    ref (a keyed-hash output). `PageResume` still embeds one — M4.5-S11's
    cursor format (ADR-0142) replaces it.
  - `PkRef::to_raw` / `from_raw` exist for the sidecar's serialization
    boundary only.
- **The enumeration and its bounds (ADR-0227 D9):**
  `Index::probe_exact_bounded(hash, groups_max, visit) → ProbeEnd` is the
  one probe-chain walk over fragment matches (`each_exact` is a call of
  it); a group is charged when its control bytes are loaded, match or
  not. `index_alias::alias_view` builds on it under three limits
  (`inf_store::limits`): `IDX_ALIAS_WALK_GROUPS_MAX` = 32 groups,
  `IDX_ALIAS_REHASH_MAX` = 16 fragment matches **fetched** — every
  record the walk reads is charged before it is read, a write-set key
  excluded by full key included; only the death sites' by-address skip
  of the dying record is free — and `IDX_ALIAS_GROUP_MAX` = 8 members
  **of the view**, i.e. after exclusion. A bracket enumerates once per
  distinct removing ref (≤ one walk per write-set key), a death hook
  once. Crossing any is
  `AliasWalk::Over(AliasLimit)`, which carries no view: nothing is
  decided, `idx_alias_walk_over` + 1, and the indexes the question
  touches degrade on that cell — the participating set from a bracket
  commit, every holder and the building one from a death hook (ADR-0227
  D12). `REBUILD`
  clears the veto.
- **The bracket (ADR-0227's table 1, D13):** `Keyspace::idx_bracket_enter
  / idx_bracket_begin / idx_bracket_commit / idx_bracket_exit`, a token, the
  store's open mark and the cell's guard. `enter` takes the cell's guard:
  one bracket a cell at a time, so a begin at any site while it is held is
  refused `NoBracket` and the open bracket is untouched. The pre-half
  (`begin`) sets the store's open mark, notes the write set once (hash
  **and** key bytes), sets the participating set whole before evaluating
  anything (D12), evaluates each key's physical pre-image, reserves the
  `new` side of scratch at `|old|` and returns an `IndexBracket` token
  (`#[must_use]`, neither `Copy` nor `Clone`). **Each document funnel
  admits its key before it writes** (ADR-0227 D5): the record write takes
  an `IdxAdmit` by value, built only by the open bracket, so a document
  write that no open bracket noted is refused `NoBracket` before anything
  is evaluated. `prospect` (`json_write_value`) evaluates the post-image,
  checks the flood bound and takes each tree's share of its need
  (`OrderedMap::reserve_stage`; a write that inserts nothing reserves
  nothing): the skip where the arithmetic need (`Reservation::need`) fits
  what the tree owns free, which takes nothing; else the need held. A
  later admit of the bracket is judged on the need of the whole count: a
  skipped share that still fits takes nothing;
  `admit_in_place` stages a one-location patch, or declines at the entry
  cap to the general lane; `admit_move` (`RENAME`) stages the source's
  image under the target's ref, first counting it, past T (n × b > T), for
  a first build in the bracket, after the holders and the kept that wait,
  on one meter at the namespace's B: a holder's stop ends the count, a
  waiting kept one's is left out, the build's is its note (ADR-0227 D15's
  move); `unchanged`
  (`EXPIRE`, `PERSIST`) and `unindexed` (a store where no index holds,
  builds or is kept) reserve nothing. The record
  write publishes its admit; a stage whose record was not written is
  dropped at the commit-half and its reservation returned. The
  commit-half takes the token, diffs each published stage, and each noted
  key no funnel admitted (`SET`, `DEL`) against its record, and applies
  from the capacity the admits reserved: after publication the trees call
  no allocator, and each pool keeps at most one spare chunk.
  **A bracket ends only in its commit-half
  — there is no abort**; the `COPY` mini-brackets commit on every
  outcome. The token is affine, so `exit`, run on every path out of the
  span, finds a mark no commit cleared: that bracket is lost
  (`idx_bracket_lost`), and the next begin on the store is the backstop
  for an exit that did not look. **The lost path closes, it never
  degrades**: each index the bracket took part in raises its serving veto
  (reads and writes stop; a walk in flight parks at its next tick) and its
  window, `lost_rebuild`, opens (`idx_lost_bracket_rebuilding`, a gauge);
  where the catalog reads `Ready` the exit asks for the node-wide rebuild
  (a new generation; nothing runs the request before the `REBUILD`
  program exists). The rebuild's apply resets the tree and lowers the
  veto; the window closes only where the walk it starts ends. While it is
  open, a `begin` whose bracket meets the index (every closed index but
  those the path prune proves untouched) is refused before anything is
  evaluated (`idx_window_refused`): `TRYAGAIN index capacity in use`
  while its walk runs, `ERR index limit reached` while it is parked or its
  rebuild cannot run yet. Attachment rows
  (D3, A1.1), each holding the guard: the two named-ns plane sites, and
  `with_index_bracket` for every numbered-db write entry (the inline lane,
  the parse stage, the owned funnel), by an RAII value taken before
  `begin`; the `COPY` mini-brackets and the replay arm enter and exit
  around their own begin and commit. `FLUSH*` truncates whole trees;
  fabric `DEL`/`UNLINK` (`apply_counted`) is death-hook-covered.
- **Coverage of a record death (ADR-0227 D4)** is decided once, from the
  entry point and the full key:
  - the eviction entry points (`evict_record`, `reap_expired_at` →
    `free_record_uncovered`) are **never covered** — the hook runs; if
    the victim's full key is in the open bracket's write set, the bracket
    forgets that key's `old` ranges (compacted out before the diff sorts)
    and the prune is void (`idx_gate_forget`);
  - any other `free_record` is covered iff its full key is in the write
    set and no index is pruned; with a prune engaged the hook runs for
    the pruned indexes and the mask clears (`idx_prune_void`);
  - a hash in the write set whose key is not is an alias: hooked, and
    counted (`idx_cover_alias`);
  - a document overwritten by a value that is not a document (`SET`,
    `MSET`) takes the same decision as a death in a command body: with no
    open bracket covering its key, its hook runs once the new record's slot
    is secured and before the old bytes change, so a refused write keeps
    both (`idx_cover_overwrite`).
- **Failure contract:** typed refusals at the pre-half or at a funnel's
  admit (`IdxMaintRefusal::{ReserveMemory, ReserveIds, EntryFlood,
  WriteSetKeys, NoBracket, RebuildWindowWalking, RebuildWindowStopped}`;
  fault points
  `idx_reserve_refuse` at the admit's reservation, `idx_heap_full` for the
  heap's ceiling there, `idx_scratch_refuse`; `idx_new_side_build_refuse`
  and `idx_admit_build_refuse` at a building index's share of a key's new
  side and of step 4's entry set, whose refusal stops that index alone and
  the write goes on (ADR-0227 D10, D17)), each answered before any
  effect in its class (ADR-0172): `EntryFlood` and `ReserveIds` (a tree's
  node ids or heap chunks cannot hold the need) as `ERR index limit
  reached`, `ReserveMemory` as `OOM index reservation refused`, `NoBracket` as
  `ERR index bracket limit reached`, the window's two as `TRYAGAIN index
  capacity in use` and `ERR index limit reached`. `EntryFlood` covers the
  entry cap, the match cap and `BRACKET_KEY_BYTES_MAX` (32 MiB of encoded
  keys per phase). `WriteSetKeys`, a write set past `WRITE_SET_KEYS_MAX`
  (1024 keys), answers `ERR index limit reached` at the begin; no client's
  argv reaches it, the parser's and the fabric's caps asserted within it.
  Every bracket and death-hook scratch growth is
  `try_reserve`. A post-image over a cap, or a need the trees cannot
  reserve, is refused at its admit with nothing changed, so no live command
  degrades an index; replay never refuses, and a record that would be
  refused applies and every loaded tree of the store is discarded
  (ADR-0227 D5, D7, D19). Commit-half failures
  — `AliasWalk::Over`, the planted `idx_apply_trip` — set the cell-local
  `degraded` serving veto on **every** participating index
  (`Keyspace::idx_degraded` — S09/S11 must consult it beside
  `validate_binding`); a death hook that cannot evaluate or grow degrades
  the index. Rebuild clears the veto. A draw past its admit's reservation
  is counted (`idx_reserve_short`) and reads 0.
- **Replay arm (ADR-0250 D6):** a store's `IndexReplay` — `Images` from
  before the first image (a death has its ref noted, a record opens no
  bracket), `Tail` from the footer where one of its trees is loaded (noted,
  and each record bracketed), `Off` otherwise and for every store at the
  commit. The brackets are the live ones; the strict asserts read a tree's
  converged state, so a loaded tree's are unarmed (ADR-0227 D19).
- **Counters (ADR-0227 D8; population: cell; `INFO stats` is the
  answering cell's):** per-index
  `IdxCounters` (sparse/inexact/nan/toolong skips, inserts/removes/
  prunes, degraded trips, `alias_kept`, `alias_held_marks` — the held
  marking's work, ≤ the entries the removals evaluated) plus the
  store-scoped
  `alias_groups`, `cover_alias`, `cover_overwrite`, `alias_walk_over`,
  `alias_walk_groups_max` (a maximum), `gate_forget`, `prune_void`,
  `bracket_lost`, `window_refused`, `admit_calls`, `staged_at_close`,
  `stages_discarded`, `reserve_chunks`, `bracket_commits`,
  `reserve_refused`, the unrendered `reserve_skipped`, and the
  maintenance meter's `meter_refused`, `meter_removal_degraded`,
  `prune_counted`, `kept_struck`, and `prospect_refused`, every admit the
  live lane refused (ADR-0227 D8), via
  `Keyspace::idx_counters[_total]`; `INFO stats` renders the fold as
  `idx_*`; `INF.IDX LIST` (S10) renders per-index detail.
- **A run of deaths (ADR-0227 D15):** a death's hook returns its charges
  and the entries it offered (`DeathCharges`). `DeathRun` spends
  `limits::DEATH_RUN_CHARGES_MAX` (2²²) of charges: one run a command's OOM
  gate (`free_for_write`, `ns_free_for_write`), one a MAINTAIN tick
  (`Keyspace::death_run`, passed to `expire_tick` and then `evict_tick`,
  ended by `death_run_end`). It is read after each death: an eviction pass
  stops, the wheel cuts after the fire, the sweep after the chunk's death
  without walking that chunk. A gate it cut answers `-OOM` where its limit
  is still passed; the next tick goes on. `idx_death_runs_cut` counts a run
  a loop of which stopped on its spent budget with a candidate left (one
  predicate, `DeathRun::stops`): the expiry still behind `now`, or an
  eviction over its target with a victim its policy may take.

## Backfill surface (M4.5-S05, ADR-0216 D7, D14–D19 — the backfill machine as built)

- **The tick:** `Keyspace::idx_backfill_tick(now, BackfillBudget)` —
  registry sync (job create / rebuild-reset / drop / park) then budgeted
  slices of the one job a store has building, the others queued in its
  turn (ADR-0227 D16). A tick spends
  `WALK_TICK_CHARGES_MAX` units: a document's charges, 20 + ⌈key bytes /
  16⌉ an entry offered to a tree, and a record reaped 20 with its hook's
  charges and the entries it offered (ADR-0227 D20 rule 1). **Serving cells
  only**: the plane gates on recovery completion (replay maintains
  nothing by default, ADR-0227 D7). The walk is `CellStore`-resident on
  the reverse-binary home-group enumeration (the SCAN guarantee), reaps
  expired records on encounter, and inserts via the attach block's
  idempotent `backfill_insert_doc`.
- **Watermark (ADR-0216 D15):** the cursor is volatile and resume-only —
  never consulted for membership, never persisted; **crash ⇒ restart the
  walk**. Boot clears jobs (`seed_catalog`); rebuild (generation bump)
  resets them.
- **Completion (D7):** store materialized → `idx_set_converged` →
  cell machine `Ready`; the plane republishes `(slot, generation)` to
  `IndexBoard` **every** MAINTAIN tick. `slot = idx_slot_of(id)` — the
  id's rank among live declarations (D17; derived, never stored; false
  `fleet_ready` impossible — generations are globally unique).
- **The catalog flip (D7):** each cell flips its local entry
  `backfilling → ready` on observing `fleet_ready(slot, generation)` in
  MAINTAIN (`idx_fleet_candidates` → `set_catalog_state`); cell 0 alone
  makes it durable, by a readiness delta for each catalog-`ready` index
  whose hint differs (`idx_ready_unconfirmed`; the ADR-0216 D8
  `was_ready` hint for S06).
- **Failure (D18):** what stops the index mid-walk — its match cap, its
  share of a document's meter or a cap's sum under the holders and the
  kept, a live write's note, or its own shortage (ADR-0227 D17) —
  **parks** the build (`BackfillPhase::Parked`) —
  no convergence, no publication; rebuild resets. Fault point
  `idx_backfill_trip`.
- **Progress (D19):** `idx_backfill_progress()` (per-job rows) and
  `idx_backfill_info()` (phase counts, `queued` among them, + cumulative
  totals); `INFO stats`
  renders `idx_backfill_*`; per-index rendering rides S10's
  `INF.IDX LIST`. DST: `inf-sim --scenario m45-backfill`.

## Sidecar surface (M4.5-S06; ADR-0250, ADR-0073)

- **Writer:** the checkpoint's sidecar phase runs after `walk_done`
  (derived data last) — `Keyspace::idx_sidecar_candidates` captures the
  emission plan (converged + non-degraded only, D1),
  `idx_sidecar_emit` streams each tree through its re-seek cursor (a tree
  that took the first one's place is a new instance: the cursor re-seeks in
  it and the stream stays strictly ascending, ADR-0213 D4), and
  `IckStream::stage_idx_entry / stage_idx_final` (sync tier:
  `SyncIckWriter::append_idx_entry / append_idx_final`) frame the
  sections. Eligibility re-checks between slices; any change abandons
  the stream (no FINAL ⇒ the loader discards it). `.ick` **v2 selects**
  iff `tiered_present || idx_declared_on_durable()` (registration, not
  convergence — D7); cells with neither stay v1 byte-identical.
- **Footer accounting (D2):** sidecar entries join **neither**
  `records_total` nor the per-ns presize counts — the soft class must
  not be audit-load-bearing. `section_count` and the digest (stored
  CRC, ADR-0073 D3.3) cover 0x06 like every class.
- **Reader:** `next_step_hybrid`/`read_ick_hybrid` gained the fifth
  handler (`IckIdxSidecarStep::{Section, Damaged}`); body CRC/canon
  failures deliver `Damaged` and the read continues (D4); records-only
  loaders refuse typed (`IdxSidecarSectionUnsupported` — the ADR-0073
  D7 downgrade boundary). Fuzz: `fuzz_index_sidecar` + the `ick_decode`
  sidecar oracles.
- **Flags and the cut (ADR-0250 D2):** the meta's `flags` byte is
  bit 0 `FINAL`, bits 1–3 `maint_rules` (`IdxSidecarRules`, three bits;
  `IDXSIDECAR_RULES_SHIFT` / `_MASK`, one definition for writer and
  reader), bit 4 `CUT`, bits 5–7 zero. Where bit 4 is set the meta is 44
  bytes: `cut_unix_ms`, u64, follows `total_entries`, the writer's wall clock
  when it sealed the section, handed to `IckStream::seal_section` by the
  caller. The store passes `IDX_MAINT_RULES` (= version
  `IDX_MAINT_RULES_VERSION` = 2) to the writer; the reader frames by bit 4,
  surfaces both values and judges neither. A reader that knew no cut refuses
  the bit as a body-class failure, and this one's loader refuses the rules an
  earlier writer states: both directions discard and rebuild, neither can
  fail a boot.
- **Loader (D6):** `inf-store::SidecarLoader` — per-`(ns, id)` state
  machine (`Accepting → Loaded | Discarded{reason}`), opened before the
  first image with replay's clock; binding checks
  {generation, `INDEX_KEY_ENCODING_VERSION`, key scheme, **maintenance
  rules** (`SidecarRebuildReason::MaintenanceRules`), a cut stated and not
  past replay's wall clock (`ClockBehind`: a document reaped before the
  seal could stand again without its rows, D10)}, ordinal
  contiguity, and the ascending canon via `IndexTree::append`'s own
  refusal (`OrderedMap::append` — the rightmost-spine bulk path, the
  < 15 s gate's mechanism). `finish_load` at checkpoint end discards
  open streams and puts each loaded namespace in `IndexReplay::Tail`;
  `commit_ready` at end of replay takes the reconciliation's proof
  (`Reconciled`) and flips loaded
  indexes converged + cell-`Ready` (readiness still aggregates through
  the S05 board — a sidecar never flips catalog state directly) and
  records every decision.
- **The reconciliation (ADR-0250 D9):** a document that dies in a boot
  leaves its rows in the sections. Its ref is noted in a filter of 2²⁶ bits a
  cell, made at the first death; after the tail `SidecarLoader::reconcile`,
  the `Reconcile` phase of `RECOVERY_UNITS`, takes every row of a noted ref
  out of the loaded trees and puts back what each document under that ref
  yields now. A unit is 256 rows or one ref's documents, under the recovery
  step's budget. A store past `IDX_RECONCILE_REFS_MAX` (2²⁰ refs), the one
  under which the cell passes `IDX_RECONCILE_CHARGES_MAX` (2²⁵ charges) and
  each later one that takes a row commit none of their trees:
  `Rebuilt{Unreconciled}`. A boot in which no document died reads nothing and
  makes no filter. The filter (8 MiB) and the table of the store it walks (at
  most 16 MiB) count in `used_memory_doc_scratch` until the commit.
- **The decision record (L10):** per index per boot on the registry
  (`sidecar_boot()` — `Loaded{entries}` / `Rebuilt{reason}`, reasons
  `SidecarRebuildReason`); `INFO stats` renders the fold
  (`idx_sidecar_{loaded,rebuilt,entries_loaded,damaged,reconcile_refs,
  rows_removed}`: the last two, the refs whose rows were taken and the rows
  no document holds); a
  `was_ready` index that ends rebuilt logs its serving downgrade
  loudly. Crash ⇒ restart (ADR-0216 D15) is untouched — no sidecar means
  the S05 machine rebuilds. DST: `inf-sim --scenario m45-sidecar`;
  crash rows: `tests/crash-matrix/tests/sidecar.rs`.

## Compiler surface (M4.5-S09; ADR-0080, ADR-0024 D2)

- **Total compilation:** `inf_query::partiql::compile[_with_max_bytes]`
  — statement text → `CompiledStatement { program, access, vm }`, or a
  `QlError` whose `Display` string is the documented rejection
  ([`partiql-subset.md`](partiql-subset.md) §7 — the compat contract; the
  300-case golden suite pins it verbatim). The output type has exactly
  one access-step field; no code path compares two candidate plans —
  ambiguity is a typed refusal naming the explicit `FROM ns."index"`
  form.
- **Catalog input:** the `partiql::CatalogView` trait (`resolve_ns`,
  `index_by_name`, `indexes`, `catalog_epoch`) — planning reads catalog
  state only (ADR-0216 D13); `inf-server` implements it over the real
  catalog at S10/S11. `IndexRegistry::epoch()` (new, additive) backs
  the epoch; server views fold namespace DDL in.
- **Access-program form v1:** `inf_query::access` —
  `Access`/`AccessStep::{PkGet, IndexRange, Scan}`/`RangeEdge`/
  `Projection`; `encode` is the only writer, `AccessProgram::from_bytes`
  the trust boundary (nested residual revalidation included);
  `AccessProgram::explain()` is the deterministic rendering S12 reuses.
  Bounds are **encoded key bytes** (the truth-table mapping runs once,
  at compile); `{index id, generation, key type}` ride the program and
  re-assert at the executing cell via `validate_binding`.
- **Range bounds (ADR-0080 D3):** constructed against the S02 encoding
  — `begins_with` on the string encoding's prefix property: `s` starts
  with `p` exactly when `enc(s)` starts with `escape(p)` (`enc(p)` without
  its terminator), so the bounds are `escape(p)` and `escape(p)` with its
  last non-0xFF byte incremented (ADR-0074 D2;
  `index_key_escape_prefix`, new in `inf-store::index_key`, owns the
  escape image), cross-numeric bounds via integral tightening (i64
  index) and encoded-word neighbor stepping (f64 index), reversed/
  contradictory ranges compile empty (never an error). Proven by the
  `partiql_bounds` oracle: encoded-key membership ≡ the production VM
  verdict for every admitted value (boundary corpus + property lane).
- **Accepted 2026-12-11, built but for its boot key — ADR-0238:** ADR-0238 states this section in ADR-0080's place, under the same decision numbers. The statement cache refuses a statement over the size limit before it looks it up, and hashes the text with SipHash-1-3 under a key derived from the node's secret for this cache alone, so its buckets share no bits with key placement.
  An entry serves only while the catalog epoch it compiled under stands, and the epoch moves at every index create, drop, catalog-state change and rebuild and at every namespace create and drop. The cache's bytes are the cell's `query_statement_cache_bytes`, a memory attribution domain and a term of `used_memory`; `ql-statement-cache-size` will set its entries at boot.
  Each cell holds one cache beside its leg frame, and `INF.QL` compiles through it. Not built: `ql-statement-cache-size`; every cell's cache holds the default 1,024 entries until it lands.
- **Statement cache:** `partiql::StatementCache` — the M3-S10
  `ProgramCache` shape keyed by raw statement text, epoch-guarded
  (stale entries recompile, counted as `invalidations`); the value
  holds the residual's `PredicateVm`, its constants pre-decoded (the S08
  cold path lives in the cache, not per execution). Rejections are never
  cached.
- **Page step (ADR-0245 D3, D4):** `inf_query::page::RangePager` — the
  resume-key length gate, the seek (`Seek::After`, `Seek::Within` or
  `Seek::At` a `(key, ref)` pair, clamped to the lower edge;
  `OrderedCursor::resume_after` and `resume_at`), the upper-edge check,
  the scan quota in work units (the leg's reading of its program, which
  the counter opens with, an entry **examined**, and the units of the
  residual that the leg's `judge` debits from the same counter, not
  matches), then `peek` of a candidate. `consume(peeked)` is the only
  call that moves the frontier `F`, so a match the caller could not take
  is met again by the next page.
  The pager ends `ScanEnd::{Exhausted, Budget}`; it knows no `LIMIT`, which
  the leg holds, so a leg's page ends `PageEnd::{Exhausted, Limit, Budget}`,
  and only `Budget` has a next page. The next page's seek from `W` = (key, pk) is
  `merge::seek_for`'s: `After` on a cell under `W`'s, `Within` on `W`'s
  own (at the entry, its alias group's records up to `W.pk` passed by full
  primary key), `At` on a cell above.
- **A leg (ADR-0141 D2 to D4, ADR-0142 A1.3):** `inf_query::leg::run_leg`
  drives the pager inside `Keyspace::with_index` on its cell: each entry
  resolved to its records, each record passed when expired or refused by
  the residual (handed `QL_PREDICATE_FUEL`, or what the leg's work has
  left when that is less, its steps charged to the leg's work by `judge`;
  the command's entry meter: ADR-0245 D7), each match buffered as its
  canonical stored bytes while the leg's reply holds `QL_LEG_BYTES_MAX`; a
  first match over it is a stub. The leg counts and reports `F` by
  record, `(key, pk)`, so a leg that stops inside an alias group leaves
  the group to the next leg's `Within`. At most `QL_SCAN_QUOTA` work units
  a leg, an entry one and a record's residual one for every
  `QL_RESIDUAL_STEPS_PER_WORK` steps (`inf_query::limits`, its one
  home), rounded up, and its program's reading (`reading_units`: with a
  residual one, one a path, one a constant and one for every
  `QL_READING_BYTES_PER_WORK` bytes); a leg whose first record costs the
  cap spends the quota and its reading; each but for its last
  record's meter part (ADR-0245 D7.1, D7.6, A1). A peer answers a
  `QueryOp` with it (`inf-server`'s `query` feature); a leg error is the
  statement's error line, a refusal the leg's typed end.
- **A count leg (ADR-0237 D7):** `inf_query::leg::run_count_leg` walks
  the same pager, buffers nothing, judges every member of each entry it
  examines and ends only between entries, at most its `bound` entries,
  what its page has left of one `QL_SCAN_QUOTA`. It answers `matched`
  (members) and `examined` (entries) and its position, the last member
  consumed; a next page resumes strictly after that entry. A count page
  sends its legs one at a time from the cursor's cell and sums them.
- **Scan consent:** the `FROM ns.SCAN` grammar and
  `AccessStep::Scan` compile here (grammar is one contract); S14 owns
  execution, rate limits, and the storm proof. `SCAN` is a reserved
  index name (S10 refuses it at `CREATE`).
- **Fuzz:** `fuzz_partiql_parse` (statement bytes: no panic,
  deterministic accept/reject, round-trip, EXPLAIN total) and
  `fuzz_access_program` (decoder bytes: no panic, decode→encode byte
  identity) — same-PR L9.

## Filter surface (M4.5-S13; ADR-0246)

`[?(…)]` in a `JSON.*` path: an in-memory path type, one evaluator behind
one seam, every test's work on the command's meter.

- **Entry:** `compile_filtered` is the path cache's compile, so every
  `JSON.*` path; it makes `CompiledPath::Plain(PathProgram)` for a text with
  no filter (the program `compile` makes) and `CompiledPath::Filtered` for
  one with a filter. Index paths and statement paths take `compile`, which
  has no filter. Each consumer matches both arms (no wildcard).
- **No bytes form (type):** `0x08 k`, the filter op, is written by the
  encoder alone; `PathProgram::from_bytes` refuses it, and `FilterPath` has
  no `as_bytes`, `from_bytes` or byte equality. Replay, the index catalog
  and an arriving predicate's paths decode through `from_bytes`, and a
  compiled predicate's are `PathProgram`s, which no constructor gives a
  filter, so none holds one.
- **One implementor:** `NodeFilter::test` has one implementor outside
  tests, `inf_query::filter::VmFilters`: each filter folded into a
  `Predicate` through the AND/OR builder PartiQL shares, `encode`d, run by
  `PredicateVm` with the candidate as its root. A filter and its `INF.QL`
  twin are one program. A command builds them before any read, once a
  distinct filter path text (`JSON.GET`'s paths through `CommandPaths`), at
  most `PATH_FILTERS_MAX` (4) a path, dropped at its end.
- **One charge site:** the walk steps through a `Filter(k)` op's children as
  `*` does, each charged; its judge tests each, then charges the test's
  `fuel_used` to the command's `EntryMeter`. Each test is handed the whole
  `QL_PREDICATE_FUEL`; past it the command answers `predicate fuel
  exhausted` and counts `json_path_filter_fuel_refused_cell`; the meter's
  stop stays `path examined too many entries`. Neither leaves a partial
  match set or writes anything.
- **One step (type):** every walk takes `advance`, a plain function no judge
  parameterizes, so a path with no filter runs the step it ran before the
  seam. A `const` of a function-pointer type holds it: a generic `advance`
  does not compile.
- **Full image:** a write through a filter path logs the document's full
  image (`EditLog::Full`), never a delta, since a delta names a
  `PathProgram`; it never takes the in-place scalar lane, and the index
  bracket evaluates it in full (no prune program).
- **No filter in a filter (type):** each `@` path of a filter is a
  filterless, non-legacy `PathProgram`; `..`, a slice, a union and a filter
  inside a filter are refused at the parse, which is iterative (nesting
  ≤ 32, an explicit stack).
