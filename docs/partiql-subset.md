# The InfinityDB PartiQL subset (v1 — M4.5-S09, ADR-0238)

This document is the **compat contract** for `INF.QL` statement text
(L8): the accepted productions, their semantics, and the rejected
productions **with their exact error strings**. There is no external
oracle for `INF.QL` — the S09 table-driven suite
(`crates/inf-query/tests/partiql_suite.rs` + its golden file) pins this
document verbatim; changing a string here is a compat break and takes the
same discipline as a wire-format change. Library strings below are the
stable substrate; the RESP error prefix is pinned at S10/S11 against the
compat matrix.

Authority: ADR-0238 (compilation + access-program form), ADR-0079
(predicate semantics), ADR-0074 (typed keys + the numeric truth table),
ADR-0237 D2 (the planner fence, ADR-0024's Decision 2 restated).

## 1. Shape

```
SELECT ( * | COUNT(*) )
FROM   target
[WHERE condition]
[LIMIT integer]
[;]
```

- Keywords and function names are **case-insensitive**; document
  attribute names, namespace names, and index names are
  **case-sensitive**.
- One optional trailing `;` is accepted.
- Statements are UTF-8, at most **8192 bytes** (config-lowerable).
- The only statement form is `SELECT`. Every statement compiles to
  exactly **one access step** (primary-key get, one index range, or a
  consented scan) plus an optional residual predicate — or is rejected
  with a string from §7. There is no planner: nothing below ever chooses
  between two plans.

## 2. FROM targets

```
target := ns | ns . index | ns . SCAN
part   := bare-name | "quoted-name"
```

- A **bare** name starts with a letter, `_` or a byte ≥ 0x80 and continues
  with letters, digits, `_`, `-` and bytes ≥ 0x80: the lexer does not
  restrict it to the namespace charset. In an unquoted dotted target the
  first dot splits namespace from suffix. A name that contains a dot, or
  starts with a digit or `-`, must be double-quoted: `FROM "my.ns"`,
  `FROM "my.ns"."idx"`.
- `FROM ns` — access by primary key (`$key`, §4) or by **path
  matching** against the namespace's `ready` indexes (§5).
- `FROM ns.index` — explicit index naming (the DynamoDB register). The
  index must exist and be `ready`, and the WHERE clause must constrain
  its path (§5).
- `FROM ns.SCAN` — the **explicit-consent full-namespace scan**. `SCAN`
  is recognized case-insensitively and is a reserved index name.
  Consent is syntax: an unindexed WHERE clause is never "helpfully"
  compiled into a scan (§7 `no access path`).

## 3. WHERE grammar

```
condition := or
or        := and *( OR and )
and       := unary *( AND unary )
unary     := [NOT] primary
primary   := '(' or ')' | leaf
leaf      := path cmp literal
           | path [NOT] BETWEEN literal AND literal
           | path [NOT] IN '(' literal *( ',' literal ) ')'
           | begins_with '(' path ',' string ')'
           | exists '(' path ')'
           | '$key' '=' string                    # FROM ns only, §4
cmp       := = | != | <> | < | <= | > | >=
```

- Nesting depth (every level, leaf included) ≤ **32**; AND/OR chains
  flatten to 64-ary ops and nest beyond that; a compiled predicate holds
  ≤ 256 operations, ≤ 64 distinct paths, ≤ 512 constants (ADR-0079 D7).
- `IN` lists hold 1..=100 members, one type family ({i64, f64} count as
  one family). `BETWEEN` bounds share a family likewise.

**Paths** are spelled without the `$.` root and are fence-shaped:

```
path    := first *( '.' name | '[' selector ']' )
first   := name | '[' selector ']'
selector:= integer | 'quoted' | "quoted" | *
```

`a.b`, `items[0].id`, `tags[*]`, `["order by"].total` are paths.
Recursive descent (`..`), slices, and unions are rejected (§7).
Attribute names that collide with keywords are bracket-quoted:
`["select"] = 1`.

**Literals:** single-quoted strings with `''` escaping (`'it''s'`);
integers (i64 — no leading zeros rule is *not* imposed, `-0` is `0`);
decimals/exponent forms are f64 (`10.5`, `1e3`); `TRUE`/`FALSE`; `NULL`
is a keyword that only ever produces the §7 rejection. Numeric literals
keep their lexical type: `10` is i64, `10.0` is f64 — cross-numeric
truth is owned by the shared ADR-0074 compare functions at evaluation.

## 4. The primary key: `$key`

`$key` is a **pseudo-path** (dollar-prefixed spellings can never be
document paths). Its only legal use is a top-level AND conjunct
`$key = '<string>'` under `FROM ns`, which compiles to the primary-key
get; every other conjunct becomes the residual. Primary keys are
hash-distributed — no order exists — so ranges, IN, duplicates, `OR`/
`NOT` positions, non-string literals, and `.SCAN` combinations are all
typed rejections (§7). Key literals are 1..=255 bytes of UTF-8.

A point is read on its key's owner, whichever cell the connection
landed on, and judged there at the read: its page holds at most that
record, its cursor null, and a cursor sent with a point statement is
`ERR invalid cursor`.

| The record | `SELECT *` | `SELECT COUNT(*)` |
|---|---|---|
| a live document the residual accepts | its `[key, JSON.GET key]` pair | `[1, 1]` |
| such a document past one leg's stored bytes | its pair, the document streamed from its owner as `JSON.GET key`'s reply streams | `[1, 1]` |
| a live document the residual rejects | no pair | `[0, 1]` |
| a live value that is not a document | no pair: it satisfies no predicate | `[0, 1]` |
| past its deadline, whatever its type | no pair: expired is absent | `[0, 0]` |
| no record holds the key | no pair | `[0, 0]` |

A document whose stored bytes pass one leg's allowance travels alone:
on its owner it is judged at the read, then streamed under a read hold
on that version, so its page is that one pair, its document's bytes
those `JSON.GET key` answers. A range page that meets such a document
first fetches it the same way, judged again on its owner: a document
gone, expired, off its index entry or now rejected by the residual is
passed, and the page goes on. Such a document whose `JSON.GET key`
reply passes `doc-max-reply-bytes` answers `ERR reply too large`, as
`JSON.GET key` does, whichever cell the connection landed on. One
another cell owns that its owner cannot open for its reply caps answers
`-TRYAGAIN reply capacity in use`, as a remote `JSON.GET`; on the
connection's own cell the document is written whole, as a local
`JSON.GET` writes it. A document within one leg's stored bytes travels
inline and meets no reply limit on any cell, so a `doc-max-reply-bytes`
below its `JSON.GET key` reply would serve its pair where
`JSON.GET key` answers `ERR reply too large`; no setting lowers it from
its default, 128 MiB, which admits every document's reply.

## 5. Key-condition resolution (total, planner-free)

The WHERE clause's **top-level AND conjuncts** are examined. Servable
key-condition operators are `=`, `<`, `<=`, `>`, `>=`, `BETWEEN`,
`begins_with`; `!=`, `IN`, `exists`, and anything under `OR`/`NOT` are
residual-only.

- **Path matching (`FROM ns`):** conjuncts whose compiled path equals a
  `ready` index's declared path are candidates. Exactly one candidate
  index ⇒ it serves the statement. Two or more distinct ready indexes ⇒
  rejection (§7 `ambiguous`) — the compiler refuses rather than
  chooses. None ⇒ rejection (§7 `no access path`).
- **Explicit naming (`FROM ns.index`):** all ambiguity is gone;
  conjuncts on the named index's path form the key condition, everything
  else (including conjuncts matching *other* indexes) is residual. At
  least one servable conjunct must constrain the index (§7
  `unconstrained index`).
- **Single-valued index paths** (no `[*]` step): every servable conjunct
  on the path joins the key condition; bounds intersect (`price >= 10
  AND price < 20` is one range). Folded conjuncts are dropped from the
  residual — the range is the check.
- **Multi-valued index paths** (a `[*]` step): comparisons are
  existential (§6), so only **equality** is servable (one document
  appears at most once under one key); the first equality conjunct in
  statement order is the key condition, later path conjuncts are
  residual. Ranges/`begins_with` on a multi-valued path are rejected
  under explicit naming (§7 `multi-valued`) and are simply not
  candidates under path matching.
- **Key-condition literals are family-strict:** the literal must match
  the index's declared type ({i64, f64} interchange exactly per the
  ADR-0074 truth table — `price = 10` serves an f64 index; `price =
  10.5` on an i64 index compiles to the empty range since no integer
  equals it). A utf8/bool family mismatch is a rejection (§7 `key type`).
  Residual comparisons keep full document semantics (§6) — the
  strictness applies to the index probe only.
- Reversed `BETWEEN` (and any statically empty intersection) compiles to
  a valid, empty range: **zero rows, never an error**.

**Declared-type partiality (disclosed):** a typed index sees only values
that admit into its declared type (ADR-0074 D4) — an f64 index does not
contain integers beyond exact f64 representation (counted as
`idx_skipped_inexact`), no index contains nulls or type-mismatched
values. Queries **through an index** answer over the index's declared
contents. The equivalence oracle (S15) checks implementation against
these declared semantics.

## 6. Evaluation semantics (the residual, and what a range means)

- **Existential multi-match:** a comparison is true iff **any** value the
  path resolves to satisfies it (`tags[*] = 'x'` with tags
  `["a","x"]` is true). Consequently on multi-match paths
  **`!=` is not `NOT(=)`**: `[1, 2] != 1` is true (2 ≠ 1) while
  `NOT([1, 2] = 1)` is false. Both are expressible; they mean different
  things.
- **Two-valued verdicts + flags:** there is no SQL `UNKNOWN`. A missing
  path or a type-mismatched comparison is **false** and sets the
  `MISSING` / `TYPE_MISMATCH` flag; `NOT` flips verdicts only, so
  `NOT(missing = 5)` is true-with-`MISSING`. Flags are **leaf-atomic**:
  an evaluated comparison tests every resolved value (flags are a pure
  function of the match set), but operands skipped by AND/OR
  short-circuit contribute no flags. `exists(path)` is true iff the path
  resolves at all (explicit `null` and containers exist) and never sets
  `MISSING`.
- **Numbers:** one truth table (ADR-0074): `3 = 3.0` is true; `10 IN
  (10.0)` is true; comparisons across i64/f64 are exact, never lossy.
- **Fuel and the entry meter:** every statement evaluates under a fuel
  budget (1 per opcode decoded, 1 per document node visited, 1 per IN
  member tested; an IN list over an incomparable family classifies once)
  and under its command's entry meter, which its paths and its string
  compares charge beside fuel: an entry passed, a 64-byte block compared
  (ADR-0217 D11). The predicates of one command share one meter. Either one
  spent is a **typed error** of its own — never a truncated or
  silently-false result. One document's fuel is capped at
  `QL_PREDICATE_FUEL`, 4,092 as built: (`QL_SCAN_QUOTA`, 2,048, − 2) ×
  `QL_RESIDUAL_STEPS_PER_WORK`, 2 as built, the filter's steps a
  page-budget work unit (§8; a step a unit of fuel or a meter charge;
  ADR-0245 D7.4); past it the statement answers `-ERR
  predicate fuel exhausted`. A leg whose own work ends before a document
  it cannot pay is no error: its page ends there and the next page's leg
  judges that document whole, so a `.SCAN` drain may answer a page with
  no item and a cursor before that error (L8: no Redis command has this
  reply, so no compat row).

## 7. Rejected productions — the exact strings

Offsets are byte offsets into the statement. `{…}` marks a value
interpolated verbatim.

| Class | String |
|---|---|
| size | `statement exceeds the size limit` |
| encoding | `statement is not valid UTF-8 at offset {o}` |
| lexical | `unexpected character at offset {o}` |
| lexical | `unterminated string literal at offset {o}` |
| lexical | `invalid number literal at offset {o}` |
| lexical | `integer literal out of i64 range at offset {o}` |
| lexical | `number literal overflows f64 at offset {o}` |
| syntax | `expected {what} at offset {o}` |
| syntax | `unexpected input after statement end at offset {o}` |
| depth | `WHERE nesting exceeds depth 32 at offset {o}` |
| path | `recursive descent ('..') is not allowed in statement paths at offset {o}` |
| path | `slices and unions are not allowed in statement paths at offset {o}` |
| path | `invalid document path at offset {o}` |
| arity | `IN list must hold 1 to 100 members at offset {o}` |
| arity | `LIMIT must be between 1 and 4294967295 at offset {o}` |
| function | `unknown function at offset {o} (supported: begins_with, exists)` |
| function | `begins_with takes (path, 'prefix') at offset {o}` |
| function | `exists takes (path) at offset {o}` |
| pseudo-path | `unknown pseudo-path at offset {o} ($key is the only pseudo-path)` |
| projection | `unsupported projection: only * and COUNT(*) are in the subset` |
| production | `unsupported: ORDER BY (results follow index-key order)` |
| production | `unsupported: GROUP BY` |
| production | `unsupported: HAVING` |
| production | `unsupported: JOIN (statements read one namespace)` |
| production | `unsupported: OFFSET (pages resume from cursors)` |
| production | `unsupported: INSERT/UPDATE/DELETE (mutations use the native command set)` |
| production | `unsupported: IS NULL / IS MISSING (null is never indexed; exists(path) tests presence)` |
| production | `unsupported: LIKE (begins_with(path, 'prefix') is the indexed prefix test)` |
| production | `unsupported: comparison to NULL (null is never indexed; exists(path) tests presence)` |
| families | `IN members must share one type family` |
| families | `BETWEEN bounds must share one type family` |
| resolution | `unknown namespace '{ns}'` |
| resolution | `unknown index '{name}'` |
| resolution | `index '{name}' is {state}; only ready indexes serve queries` |
| resolution | `the WHERE clause matches more than one ready index ('{a}', '{b}'); name one: FROM ns."index"` |
| resolution | `no key condition names the primary key or a ready index; declare one (INF.IDX CREATE) or scan with explicit consent (FROM ns.SCAN)` |
| resolution | `index '{name}' is over a multi-valued path; only equality is servable (ranges would page duplicates)` |
| resolution | `key condition value does not match index '{name}' declared type {type}` |
| resolution | `no key condition constrains index '{name}'; walking a whole index needs FROM ns.SCAN consent` |
| primary key | `the primary key supports equality only ($key = 'k'); ranges need a declared index` |
| primary key | `$key is only valid as a top-level AND conjunct '$key = <string>'` |
| primary key | `$key compares to a string literal` |
| primary key | `more than one $key condition` |
| primary key | `$key does not combine with FROM ns.SCAN (point lookups use FROM ns)` |
| primary key | `primary key literals must be 1 to 255 bytes` |
| paging | `LIMIT does not apply to COUNT(*) (each page is bounded by the page budget and returns a partial count)` |
| bounds | `the WHERE clause exceeds 256 operations` |
| bounds | `the WHERE clause exceeds 64 distinct paths` |
| bounds | `the WHERE clause exceeds 512 constants` |
| bounds | `the compiled statement exceeds the program size ceiling` |

`expected {what}` uses these `{what}` spellings: `SELECT`, `* or
COUNT(*)`, `FROM`, `a namespace`, `an index name or SCAN`, `a
condition`, `a document path`, `a literal`, `an integer`, `'('`, `')'`,
`']'`, `',' or ')'`, `AND`, `BETWEEN or IN`.

## 8. Paging, `LIMIT`, and `COUNT(*)`

- Results page through opaque cursors (wire format: S11). Pages are
  bounded by the server's page budget in **work units**, `QL_SCAN_QUOTA`
  (2,048) a leg, not entries matched: an entry or record examined, a
  group loaded, a filter's steps, a unit for every
  `QL_RESIDUAL_STEPS_PER_WORK` steps (ADR-0245 D7.1), and the leg's
  reading of the filter itself, a unit, one a path, one a constant and
  one for every `QL_READING_BYTES_PER_WORK`, 48 as built, bytes of its
  program (ADR-0245 A1.1). So neither a selective filter, a costly one nor a
  long one can make one page unbounded, and a page under a longer filter
  reads fewer entries. An index `COUNT(*)` page is bounded by the entries
  it examines alone.
- `LIMIT n` caps the **total** matched documents across pages (SQL
  semantics). The page budget is a server bound; `LIMIT` is a statement
  bound.
- **`COUNT(*)` is cursor-paged like `SELECT`**: each page returns a
  partial count plus a cursor, and clients sum the pages. Replies carry
  both the matched count and the scanned total — the DynamoDB
  `Count`/`ScannedCount` analogy: `Count` = documents matching the
  statement in this page, `ScannedCount` = what its access step
  examined for it: index entries for a range, the one record for a
  `$key` point (0 or 1), the records its legs consumed for `.SCAN` (a
  record a leg stops before, unpaid, counts on the page that judges it). A
  record already expired when it is read counts in neither a point's
  nor a `.SCAN`'s `ScannedCount`, so no expiry pass moves either.
  A count page is
  `[cursor or null, [Count, ScannedCount]]`; it drains one cell at a
  time on one quota of entries, resumes strictly after the last entry
  it read, so summed over a statement `ScannedCount` counts each entry
  in range once. `LIMIT` with `COUNT(*)` is rejected (§7 `paging`).
- A `.SCAN` cursor names a place in one cell's record table. If that
  table was replaced since the cursor's page, or rebuilt while the page
  ended inside a home group, the statement answers `ERR scan restarted,
  re-issue the statement`: the cursor is void and the statement is
  re-issued from its start; a `COUNT(*)` summed under it is discarded.
  An index cursor whose index, namespace or cell count moved answers
  `ERR stale query, re-issue the statement` instead.
- A cell starts its `.SCAN` legs at a pace of three values, fixed in
  this release and not configurable: at most 500 legs a second, a burst
  of 1, and at most 64 legs waiting a cell. A leg past the pace waits for
  its start, never refused; a page past 64 waiting is refused (below).
  Each leg has a budget. A leg can spend past its budget, by the entry-meter
  charges of the last document it judged, counted after that document's
  filter ran, on its page and on its error alike; the cell's next `.SCAN`
  leg then starts one 2 ms interval later for each budget past the first
  (ADR-0241 A2.1). A costly filter slows its cell's scans: paced, never
  refused for it.
- A `.SCAN` page whose owning cell already holds its 64 waiting scan
  legs answers `-TRYAGAIN scan capacity in use`: nothing was read, the
  cursor is unchanged, and the same page may be retried with it.

### What a paging client can assume

Each page reads each cell when its part of the page runs there. There is
no snapshot across cells or across pages: a view consistent across cells
is not offered by this release.

A paging client can assume:

- Every document a page returns was current on the cell that owns it
  when that cell read it, had not expired then, and satisfied the
  statement's condition there. A document past its deadline is never
  returned, even while its index entry remains; the deadline's own
  millisecond still returns it.
- A page shows what its connection did before it. A write sent ahead of the
  statement in the same pipeline took effect before the cell that owns the
  document reads its part of the page, and a read sent ahead of it never shows
  a newer document than the page does.
- A matching document that nothing touches while the statement runs is
  returned exactly once, when the statement runs to its last page (a
  null cursor) and its `LIMIT` is not reached. A write, a delete, an
  expiry or an eviction of the document while the statement runs
  touches it.
- Documents come in index order: the indexed value never decreases from
  one returned document to the next, within a page or across pages.
- A cursor never returns a page from an index that changed under it.
  After `INF.IDX DROP` or `INF.IDX REBUILD` of the statement's index, or
  `INF.NS DROP` of its namespace, the next page answers an error:
  `ERR stale query, re-issue the statement`, or, while the index does
  not serve, the statement's own rejection (`index '<name>' is
  backfilling; only ready indexes serve queries`, `unknown index
  '<name>'`, `unknown namespace '<ns>'`, or the `no key condition`
  text). Once the index serves again, under a new generation or as a
  new index or namespace of the same name, it answers the stale error
  alone. Pages already returned stand.
- A restart moves no index. Until every cell serves it again, a page, one
  resumed under a cursor among them, answers `index '<name>' is
  backfilling; only ready indexes serve queries`; then the cursor answers
  its next page.
- `TRYAGAIN index capacity in use` and `ERR index limit reached` return
  no page; pages already returned stand, and the statement may be
  issued again.
- A `.SCAN` statement's pages follow the same rule per cell; its
  cursor answers `ERR scan restarted, re-issue the statement` when its
  run, namespace or table changed, and a `COUNT(*)` summed before that
  answer is void.

A paging client cannot assume:

- A snapshot across cells. One page reads different cells at different
  moments: it may show a write on one cell and miss an earlier write,
  even an acknowledged one, on another. Two pages of one statement read
  at two moments.
- Anything about a document written while the statement runs. It may be
  returned once, more than once (a write moved its indexed value past
  the cursor), or not at all (moved behind the cursor, deleted, or
  expired). A document inserted ahead of the cursor's position is
  returned; one inserted behind it is not.
- A count at an instant. The pages of a `COUNT(*)` statement count each
  matching document no write touches exactly once, and one written
  during the drain zero, one or more times.
- That a returned write is durable. Pages read what each cell has
  applied, as `GET` does: under `FSYNC always` a write is applied before
  its sync and its writer is answered after it, so a page can return a
  write whose writer has not been answered yet.

## 9. EXPLAIN

`INF.QL EXPLAIN '<statement>'`, `EXPLAIN` in any letter case, compiles
the statement as `INF.QL` compiles it, through the same statement cache
and against the same catalog of the connection's cell, and runs nothing:
no index or record is read and no other cell is asked. It answers one
bulk string, the same bytes in RESP2 and RESP3, of lines that each end
`\n`, in a stable order: namespace id, projection, limit when the
statement has one, the one access step (typed bounds where the index-key
decoder applies; `hex:` for boundary byte strings no canonical key
produces, e.g. a `begins_with` prefix-successor), and the residual's op
listing. The text is rendered from the compiled program's bytes, the
bytes each cell's leg of the statement runs, never re-derived from the
statement. The golden outputs of the statement suite are the rendering
contract.

A statement the compiler refuses answers its line, as `INF.QL` answers
it (§7). `INF.QL EXPLAIN` with no statement, or with a word after the
statement, is `ERR wrong number of arguments for 'inf.ql|explain'
command`. Any other word in `EXPLAIN`'s place is a statement, so a
misspelt `EXPLAIN` reaches the compiler and is refused; `EXPLAIN` alone
as a statement is `expected SELECT at offset 0`.

## 10. What `INFO` counts

`INFO tripwires` carries each cell's `INF.QL` counters, each moved by one
an event and never down, published once a maintenance pass:

| Line | Counts |
|---|---|
| `query_statements` | `INF.QL '<statement>'` calls with no cursor, whatever they answered |
| `query_pages` | `INF.QL` calls answered with a page, a first page or a resumed one |
| `query_rejections_<class>` | `INF.QL` calls answered with a line, by class: `text` (size, syntax, a production outside the subset, a word past the cursor), `no_access_path` (no key condition an index or the primary key serves), `resolution` (the namespace or index named, and how it binds), `cursor` (a cursor not the statement's, a moved binding, a restarted scan), `capacity` (the `TRYAGAIN` and limit lines), `leg` (a cell's own error, relayed), `internal` (a broken invariant) |
| `query_cache_hits`, `_misses`, `_evictions`, `_invalidations` | the cell's statement cache, `INF.QL` and `INF.QL EXPLAIN` lookups alike; a page that waited for its connection's unread replies is looked up again, one hit more, and is counted once in every other line |
| `query_fuel_exhaustions` | legs on this cell whose residual ran out of fuel |
| `query_legs` | the index and point legs this cell ran, for a statement of its own connections or of another cell's: a range page runs one on every cell and one a refill, a `$key` point one on its key's owner; a `.SCAN` leg is a `scan_legs` |

§7's classes map onto these: its two `resolution` rows that begin "no
key condition" are `no_access_path`, its other `resolution` rows are
`resolution`, and each of its other classes is `text`. A call the row
refuses before its handler runs, by arity or by a guard (a connection
whose namespace is unavailable, or one in RESP2's subscriber mode), moves
no `query_*` line.

The statement, page and rejection lines are the coordinator's, the cell
the client's connection is on; the leg and fuel lines are the cell's that
ran the leg. `INF.QL EXPLAIN` moves only the cache's.
A `.SCAN` page is also a `scan_consent_uses`.
