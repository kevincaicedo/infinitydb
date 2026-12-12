# JSONPath Subset — Grammar Specification (M3-S08)

Normative grammar for the InfinityDB JSONPath subset. The compiled
form — path-program bytecode v1 — and the evaluation contract are frozen
by ADR-0217; this document owns what *text* is accepted and what it
means. Behavior that RedisJSON decides differently surfaces at S21 as an
oracle diff and lands in the deviation allowlist — the grammar itself
changes only by ADR.

Filter expressions are **not in this grammar** (M4.5, ADR-0024): a `?(`
token anywhere a selector may start is rejected with the documented
error (§6). This is a cut line, not an omission (L8).

## 1. Modes

| Mode | Trigger | Root | Recorded |
|---|---|---|---|
| `$` mode | first byte is `$` | explicit `$` | `flags.legacy = 0` |
| legacy | anything else (including empty) | implicit | `flags.legacy = 1` |

Legacy paths parse with an implicit root: `""` and `"."` mean the root
itself; `.foo.bar`, `foo.bar`, `foo[2]` are equivalent to
`$.foo.bar`, `$.foo.bar`, `$.foo[2]`. The selector grammar is otherwise
**identical** in both modes — mode is recorded on the compiled program
and changes reply shapes and missing-path behavior at the command layer
(S11/S15), never traversal. (RedisJSON v2 routes legacy paths through
its one parser the same way; per-command legacy quirks are pinned
against the oracle at S21.)

## 2. Grammar (ABNF-flavored; bytes, not chars, except where stated)

```abnf
path            = dollar-path / legacy-path
dollar-path     = "$" segments
legacy-path     = segments-opt-lead-dot          ; "" and "." are the root

segments        = *( child-segment / descend-segment )
child-segment   = "." shorthand-or-star / bracket
descend-segment = ".." ( shorthand-or-star / bracket )

shorthand-or-star = shorthand-name / "*"
shorthand-name  = name-first *name-char
name-first      = ALPHA / "_" / %x80-FF          ; UTF-8 continuation bytes pass through
name-char       = name-first / DIGIT

bracket         = "[" ws selector-list ws "]"
selector-list   = "*" / selector *( ws "," ws selector )   ; ≥ 2 selectors = union
selector        = quoted-name / slice / index
index           = int
slice           = [ int ] ":" [ int ] [ ":" [ int ] ]
int             = [ "-" ] 1*DIGIT                ; canonical: no leading zeros, no "-0"

quoted-name     = "'" *sq-char "'" / DQUOTE *dq-char DQUOTE
sq-char         = %x20-26 / %x28-5B / %x5D-FF / escape / "\'"   ; no raw ' or \
dq-char         = %x20-21 / %x23-5B / %x5D-FF / escape / "\""   ; no raw " or \
escape          = "\" ( "\" / "/" / "b" / "f" / "n" / "r" / "t"
                      / "u" 4HEXDIG )            ; JSON escapes; \uXXXX with
                                                 ; surrogate-pair rules as in JSON strings
ws              = *( SP / HTAB )                 ; inside brackets only
```

Notes, binding:

- **Shorthand names** follow RFC 9535's name-shorthand shape (ASCII
  alpha/underscore/digit plus non-ASCII UTF-8); anything else — spaces,
  punctuation, an empty name, a leading digit — must be bracket-quoted.
  The whole path must be valid UTF-8 (it names keys in UTF-8 documents).
- **Quoted names** use JSON string escape semantics exactly (same code
  path discipline as the S05 parser: `\uXXXX` lone surrogates rejected,
  raw control bytes < 0x20 rejected). Additionally `\'` is valid inside
  single quotes and `\"` inside double quotes; the *other* quote kind
  may appear raw.
- **Whitespace** (space/tab) is permitted only inside brackets, around
  selectors, commas, and slice colons. `$ .a`, `$. a`, and `a .b` are
  errors.
- **Slices** require at least one colon (that is what distinguishes them
  from indices). `step = 0` is a parse error (`BadSlice`). Bounds and
  step are i64; omitted fields keep Python defaults at evaluation (§4).
- **Unions** hold 2..=16 selectors of kinds {quoted-name, index, slice}
  — `*` inside a union and nested brackets are rejected
  (`BadUnionMember`). The 16-member cap is an explicit limit (bounded
  everything); raising it is an ADR event because programs replay from
  logs. A single-selector bracket is not a union — it compiles to the
  plain selector.
- **`..` requires a selector**: `$..` at end of input is `TrailingDescend`.
  `$..[...]` and `$..*` and `$..name` are all valid.
- **`$` after position 0** (outside quotes) is an error; `$` is not a
  shorthand name byte.

## 3. What each construct selects (evaluation semantics, summary)

Authoritative op-by-op semantics live in ADR-0217 D4; this table
is the reader's map.

| Text | Ops | Selects |
|---|---|---|
| `$` | `Root` | the root value |
| `.name` / `['name']` | `Child(name)` | member `name` of an object; nothing on non-objects |
| `.*` / `[*]` | `ChildAny` | every member value (objects, insertion order) / every element (arrays) |
| `[3]` / `[-1]` | `Index(3)` / `Index(-1)` | array element, negatives from the end; nothing on non-arrays or out of range. Indices are `i64`; a resolved index outside `[0, len)` selects nothing — including every value beyond the `u32` ordinal width, which never wraps onto a real element |
| `[a:b:s]` | `Slice(a,b,s)` | Python slice semantics over arrays: negatives resolved against `len`, then clamped; `s < 0` walks backward; omitted fields default per Python (`s` omitted = 1; `a`/`b` defaults depend on sign of `s`); nothing on non-arrays |
| `[x, 1, a:b]` | `Union(n)` + members | concatenation of member selections, member order, duplicates kept (canonicalized to document order + deduplicated for mutation, ADR-0217 D4) |
| `..sel` | `Descend` + sel | `sel` applied to the node itself and every descendant, pre-order (document order) |

## 4. Slice resolution (pinned)

For array length `len`, with `s` the step (default 1, never 0):

- `s > 0`: `a` defaults to 0, `b` to `len`; negatives add `len`; then
  `a` clamps to `[0, len]`, `b` clamps to `[0, len]`; yields indices
  `a, a+s, …` while `< b`.
- `s < 0`: `a` defaults to `len−1`, `b` to *before the beginning*
  (sentinel −len−1 pre-add); negatives add `len`; `a` clamps to
  `[−1, len−1]`, `b` clamps to `[−1, len−1]`; yields `a, a+s, …` while
  `> b`.

This is exactly Python's `list[a:b:s]` index set, the behavior RFC 9535
specifies and the RedisJSON implementation family inherits; the S21
oracle corpus pins the edges (`[::-1]`, `[-1:]`, `[:0:-1]`, over-range
bounds, `len 0`).

`s` is any non-zero `i64` and the walk is total: the cursor advances by
saturating addition, so a step of any magnitude yields exactly the index
set above (a step ≥ `len` from any in-range `a` yields one element) and
never wraps — `[1::9223372036854775807]` on `[10,20,30]` is `[20]`.

## 5. Canonical printing (the `parse(print(ast)) == ast` contract)

The printer exists for tests, diagnostics, and the S15 matrix — programs
are cached and logged as bytecode, never as re-printed text.

- `$` mode prints the `$`; legacy prints with no root and dot-leading
  segments (`.a.b`); the legacy empty path prints as `.`.
- Shorthand-eligible names print as `.name`; everything else prints
  bracket-quoted with **single quotes**, escaping `\` and `'` and
  emitting control bytes as `\u00XX` (lowercase hex, the S06 discipline).
- Indices print bare; slices print only the fields the AST carries
  (`[::2]` keeps its shape); unions print comma-separated with no
  spaces; wildcard prints `.*` after a dot segment and `[*]` where it
  was bracketed — the AST records which form arrived.
- Descend prints `..` fused to its selector (`..name`, `..*`, `..[0]`).

## 6. Rejections (typed; RESP phrasing pinned at S11 against the oracle)

| Input shape | Error kind |
|---|---|
| `?(` where a selector may start | `FilterUnsupported` — message: `filter expressions are not supported (planned for M4.5)` |
| byte that fits no production | `UnexpectedChar { offset }` |
| unterminated `'…` / `"…` / missing `]` | `Unterminated { offset }` |
| bad escape / bad `\uXXXX` / lone surrogate | `BadEscape { offset }` |
| leading zeros, `-0`, > i64 magnitude | `BadNumber { offset }` |
| slice step 0 | `BadSlice { offset }` |
| empty union member, `*` in union, > 16 members | `BadUnionMember { offset }` |
| `..` with no selector | `TrailingDescend { offset }` |
| path text > `doc_max_path_bytes` (default 4 KiB, ceiling 64 KiB − 1) | `PathTooLong` |
| > 128 segments | `PathTooDeep` |
| invalid UTF-8 anywhere | `InvalidUtf8 { offset }` |

These limits (ADR-0217 D12) exist because compiled programs are durable
(`DocDelta` payloads) and every decoder is bounded (L9).

### The entry limit

An accepted path is still refused when it costs too much. Every loop of a
command over document data is charged by the entries it passes, read or
skipped (ADR-0217 D6):

| Selection | Charges |
|---|---|
| `.name` | the entries its search passes: up to the key, or all of them when it is absent |
| `[i]`, `i` ≥ 0 | `i` + 1, or the array's length when it is absent |
| `[i]`, `i` < 0 | the array's length, then the resolved index + 1 |
| a slice, step > 0 | the elements from the array's start to the slice's stop, selected or not; the array's length first when a bound is negative |
| a slice, step < 0 | the array's length, then index + 1 for each element it selects |
| `.*` | 1 for each child |
| `..` | 1 for each node it applies its selector to, and 1 for each child of one |
| a union | 1 for each member at each node it reaches, then the member's own |

A length (`JSON.ARRLEN`, `JSON.OBJLEN`) charges its container's entries, a
scan the elements it passes, and `JSON.MERGE` the entries of the target and
the patch it passes with their lookups. A string compare, a key compare past
its first block, a copy and a reply's text charge 1 for each 64 bytes.

A `JSON.*` command may spend 4,194,304 (2²²) charges on one cell. Past them
it answers

```text
ERR path examined too many entries
```

and changes nothing: no partial match set is served, and the refusing cell's
`json_path_walks_refused_cell` (`INFO stats`) counts it. The limit is a ceiling
that no build or configuration raises. A namespace created with
`INF.NS CREATE name PATH-ENTRIES-MAX n` (1 to 4194304) lowers it to n for
the namespace's life; `INF.NS SET` refuses the key. Every path and every key a command names on that cell
spends it together. A `JSON.MGET` whose keys lie on several cells spends one
limit on each, so whether it is refused depends on how its keys spread. A
write the log holds is replayed whatever its walk charges. A walk does not
yield: it ends, or it is refused.

Short paths that pass it: six nested `..name` over a 40-deep object; six
nested 16-member unions over a 40-deep nest; one `..` over about 1.4 million
entries; a negative index into about 2.1 million elements; a slice with a
negative step over about 2,900 elements.

## 7. Test contract

- ≥ 200-case table-driven suite (valid → expected AST/print; invalid →
  expected error kind and offset), **re-derived from the RedisJSON
  documentation and RFC 9535** — RedisJSON's own test files are
  RSALv2/SSPL-licensed and are not copied.
- Property: `parse(print(ast)) == ast` over generated ASTs (both modes).
- The `path_program` fuzz target (S09) also drives this parser: text →
  compile → decode ≡ intent, arbitrary bytes never panic. Each accepted
  program also runs against a reference walker of the AST, which holds its
  matches, its values and its charges, and under a lowered entry limit over
  documents that pass it.
