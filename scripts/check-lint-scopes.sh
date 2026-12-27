#!/usr/bin/env bash
# ADR-0144 (architecture review 2026-09-17, W5): style rules the compiler
# carries need three things clippy cannot check about itself —
#
#   * D1: every crate root (`src/lib.rs`, `src/main.rs`, `src/bin/*.rs`
#     under crates/ and bins/) carries the wildcard deny, so a new crate
#     is born under it. So does it deny `print_stderr` and `print_stdout`:
#     one thread writes the node's lines (`inf_runtime::lines`), and neither
#     lint admits an allow. PRINT_EXEMPT names the four tools, whose output is
#     their product and which serve no client; no fifth is admitted;
#   * D2: no attribute silences a lint of the ADR except a reasoned
#     `#[allow]` at that lint's scope whose reason is in that lint's
#     classes. The audit is structural (ADR-0125 A3's): attributes are
#     read whole; an inner attribute, an `expect`, a `cfg_attr`, a group
#     (`clippy::pedantic`, `warnings`, …), a missing reason, a reason of
#     another class, or a wrong scope is a violation. A lint with no class
#     (`await_holding_invalid_type`, ADR-0144 A2) admits no allow at all;
#   * D1's frozen exemptions: the `ADR-0143:` allows are exactly the rows
#     of docs/lint-exemptions.tsv, one allow per row, at most
#     ADR0143_EXEMPTIONS_MAX, and the table only shrinks against its
#     approved copies (HEAD, the base branch tip, its introducing commit);
#   * ADR-0163 D2's container ban: a cell crate names a std `HashMap`,
#     `HashSet` or `VecDeque` only under a `container: <record>` allow whose
#     row of docs/container-exemptions.tsv counts what it covers — the
#     distinct primary spans of the resolved diagnostics inside the allowed
#     item. The table is generated from the tree (the census below), its
#     counts per file and record only shrink against the approved copies,
#     a row's expiry only moves earlier against them, or later up to its
#     record's date on the gate's CONTAINER_EXPIRY_MOVES line, or on its
#     CONTAINER_EXPIRY_MOVES_2 line where the record has one (ADR-0201 D1),
#     two lines whose own dates only move earlier and whose records only
#     leave, and `container: capped-backing` is allowed exactly
#     CAPPED_BACKING_SITES times, with no row. clippy.toml owns the banned
#     paths and the ban's sentence; this gate reads both from it. Every
#     `impl Lossy for` site of cell production code is printed on the OK
#     line: a payload that may be merged or dropped at a cap opts in by
#     name, and each opt-in is a reviewed line (ADR-0151 D2). So is every
#     `WrapWithProof` spelling of cell production code outside
#     `inf_foundation::bounded`, which defines it: a slab whose generations
#     wrap is legal only with its site's proof that no holder of an old
#     handle exists when a slot frees, and each is a reviewed line
#     (ADR-0171 D2). A banned
#     name in cell production code outside every `container:` allow is red
#     from the text too, so code this host's builds do not compile (another
#     `target_os`, a feature neither build enables) is held the same. Test
#     code is outside both: an inline test module's body, and the whole file
#     of an out-of-line one (`#[cfg(test)] mod x;`, its allow on that line)
#     unless production code also compiles that file. A `mod x;` (read in
#     code, comments removed) the audit does not resolve is red: one inside
#     an inline module, off a line of its own, or with its path in another
#     attribute than `#[path = "…"]`; so is an `include!` of an expression.
#   * ADR-0144 A2's await ban: every public type of `inf_foundation::bounded`
#     with a lifetime parameter borrows a capped container for its step (a
#     slot, or the answer that carries one), so it is an entry of
#     clippy.toml's `await-holding-invalid-types`, which the probe plants
#     one by one; the OK line counts them. The lint matches the outermost
#     type of a live local, so a wrapper of the caller's own is review's.
#
# The lint table below is the one home of "which attribute may silence
# which lint"; later slices add their lints as rows, not as new scans.
#
# INF_LINT_BASE_REF=<ref> names the base branch tip (default origin/main).
# INF_CONTAINER_CENSUS=1 prints docs/container-exemptions.tsv as the tree
# makes it (header, rows, each expiry carried from the working table) on
# stdout, from the ratchet's two clippy passes, and judges nothing else; its
# other output, the ratchet's verdict included, goes to stderr.

set -euo pipefail
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
cd "${INF_CHECK_ROOT:-$SCRIPT_DIR/..}"
EXEMPTIONS="${INF_LINT_EXEMPTIONS:-docs/lint-exemptions.tsv}"
CONTAINERS="${INF_CONTAINER_EXEMPTIONS:-docs/container-exemptions.tsv}"
BASE_REF="${INF_LINT_BASE_REF:-origin/main}"
# Only a lower number may replace this one (ADR-0144 D1).
ADR0143_EXEMPTIONS_MAX=15
# The sum of the container table's counts, exactly (a sum above or below it
# is red), and only a lower number may replace it. The approved copies read
# it from this one line, so it stays spelled `NAME=<digits>` alone. The
# capped-backing allows are exact: 1, on `struct CappedDeque` (ADR-0151 D6).
CONTAINER_EXEMPTIONS_MAX=50
CAPPED_BACKING_SITES=1
# ADR-0201 D1: the first move line, the later expiry each record's rows may
# move up to (a ceiling) where the second line below names no date for it.
# These dates only move earlier and a record only leaves, against HEAD, the
# base tip and the line's introducing commit; a record absent here admits no
# later date on either line. The line
# stays spelled `CONTAINER_EXPIRY_MOVES="<record>=<date> …"` alone, so every
# copy reads it.
CONTAINER_EXPIRY_MOVES="T=2026-11-30 D=2026-12-31 A=2026-12-31 R=2026-12-31 C=2026-12-31"
# ADR-0201 D1: the second move line, keyed to the first. A record on the first
# line may move its rows up to its later date here, which must follow its
# first-line date. This line only loses records or moves earlier, against
# HEAD, the base tip and its own introducing commit, and a later move is the
# ADR that supersedes ADR-0201; empty, it moves nothing. It stays spelled once
# and alone, as the first line is, and no third move line exists.
CONTAINER_EXPIRY_MOVES_2="R=2027-01-31 C=2027-01-31 A=2027-01-31 D=2027-01-31"
if [ "${INF_CONTAINER_CENSUS:-0}" = 1 ] && [ -z "${INF_LINT_API_DIAGNOSTICS:-}" ]; then
    # The census reads the ratchet's two passes; the ratchet calls back here.
    exec "$SCRIPT_DIR/check-lint-ratchet.sh"
fi
# Cell membership has one owner, shared with the runtime safety gates.
. "$SCRIPT_DIR/cell-crates.sh"
# The probe's target and its architecture have one owner, shared with the clock ban.
. "$SCRIPT_DIR/probe-target.sh"
CELL_DIRS=$(cell_crate_dirs)

for dir in crates bins; do
    [ -d "$dir" ] || { echo "LINT-SCOPES SCOPE ERROR: $dir/ is missing"; exit 1; }
done

INF_CELL_DIRS="$CELL_DIRS" INF_SCOPES="${INF_LINT_SCOPES:-docs/lint-scopes.tsv}" INF_EXEMPTIONS="$EXEMPTIONS" INF_BASE_REF="$BASE_REF" INF_MAX="$ADR0143_EXEMPTIONS_MAX" \
    INF_CONTAINERS="$CONTAINERS" INF_CONTAINER_MAX="$CONTAINER_EXEMPTIONS_MAX" INF_BACKING_SITES="$CAPPED_BACKING_SITES" \
    INF_CONTAINER_MOVES="$CONTAINER_EXPIRY_MOVES" INF_CONTAINER_MOVES_2="$CONTAINER_EXPIRY_MOVES_2" \
    INF_SELF="scripts/check-lint-scopes.sh" INF_SCRIPT_DIR="$SCRIPT_DIR" python3 -B - <<'PY'
import bisect
import datetime
import os
import json
import re
import subprocess
import sys
import textwrap
import tomllib
from pathlib import Path

sys.path.insert(0, os.environ["INF_SCRIPT_DIR"])
import fuzz_targets
import lint_scope_table as scope_table
from source_files import WalkError, listing, source_files, subdirectories, unreadable
from lint_scope_table import FN, attribute_end

EXEMPTIONS = os.environ["INF_EXEMPTIONS"]
BASE_REF = os.environ["INF_BASE_REF"]
MAX = int(os.environ["INF_MAX"])
SELF = os.environ["INF_SELF"]
CONTAINERS = os.environ["INF_CONTAINERS"]
CONTAINER_MAX = int(os.environ["INF_CONTAINER_MAX"])
BACKING_SITES = int(os.environ["INF_BACKING_SITES"])
CENSUS = os.environ.get("INF_CONTAINER_CENSUS") == "1"
# The census's stdout is the container table alone; everything else it says
# goes to stderr.
TABLE_OUT = sys.stdout
if CENSUS:
    sys.stdout = sys.stderr
# ADR-0163 D2: the site records that own an exempt row, and what each holds
# (ADR-0163 D3; the census prints this as the table's legend).
# `capped-backing` is the one sanctioned holder's allow (ADR-0151 D6) and has
# no row.
RECORDS = {"T": "tier write path", "E": "executor and gates", "M": "timers", "C": "cold reads",
           "A": "accept and connection", "D": "driver states", "R": "relocation and shadow",
           "F": "retirement and namespace lifetimes"}
BACKING, BACKING_ITEM, BACKING_HOME = "capped-backing", "struct CappedDeque", "crates/inf-foundation/src/bounded"
HOST_OS = {"linux": "linux", "darwin": "macos"}.get(sys.platform, sys.platform)

# lint -> (scope, reason classes). Scope `fn`: the attribute sits on a
# function.
LINTS = {
    "wildcard_enum_match_arm": ("fn", ("ADR-0143:", "foreign:")),
    "match_wildcard_for_single_variants": ("fn", ("ADR-0143:", "foreign:")),
    "cast_possible_truncation": ("fn", ("bound:",)),
    "cast_sign_loss": ("fn", ("bound:",)),
    "cast_possible_wrap": ("fn", ("bound:",)),
    "arithmetic_side_effects": ("fn", ("bound:",)),
    # ADR-0125 D2's opt-out, audited here since the ratchet absorbed it.
    "too_many_lines": ("fn", ("shape:",)),
    # ADR-0202 D7: `listing:` names a whole directory listing's directory
    # and its population's bound. ADR-0217 D6: `meter:` names whose meter a
    # start of the entry meter is; D8: `raw:` says why a read of inf-doc's raw
    # tier is one of its uses, on a statement, a function or a declared module
    # (its whole file), where check-raw-tier.sh's table says. ADR-0222 D3:
    # `hold:` names whose hold of a data directory is made or given back.
    # ADR-0189 D2: `catalog:` is the catalog writer's one `META` swap.
    # ADR-0225 D5: `receipt:` names whose receipt an add of a root's `ckpt`
    # is made behind.
    # ADR-0243 D2: `unlink:` names the receipt an unlink stands behind, or why
    # it needs none.
    # ADR-0261 D1: `driver:` names whose call reads a directory's number.
    "disallowed_methods": ("statement", ("clock:", "fs-seam:", "boot:", "control-thread:", "listing:",
                                         "meter:", "raw:", "manifest:", "hold:", "catalog:",
                                         "receipt:", "unlink:", "driver:")),
    "disallowed_types": ("item", ("fs-seam:", "boot:", "control-thread:", "container:")),
    # ADR-0144 A2: a reservation is consumed before any await; no class, so
    # no allow. clippy.toml's `await-holding-invalid-types` lists the types.
    "await_holding_invalid_type": ("none", ()),
    # One thread writes standard error (`inf_runtime::lines`), and standard
    # output is written by its `print`: a print at a site has no reason.
    "print_stderr": ("none", ()),
    "print_stdout": ("none", ()),
}
# Why a lint with no class admits no allow.
NO_ALLOW = {
    "await_holding_invalid_type": "a reservation is consumed before any await, and a resumed step "
                                  "reserves again (ADR-0144 A2)",
    "print_stderr": "one thread writes the node's lines: inf_runtime::lines::say or end",
    "print_stdout": "a node writes standard output by inf_runtime::lines::print alone",
}
# The crates whose output is their product and which serve no client.
PRINT_EXEMPT = ("bins/inf", "bins/inf-bench", "bins/inf-compare", "bins/inf-sim")
PRINT_EXEMPT_MAX = 4  # only a lower number may replace this one
if os.environ.get("INF_LINT_RULES") == "1":
    for lint, (scope, classes) in LINTS.items():
        example = next((cls for cls in classes if cls != "ADR-0143:"), "-")
        print(f"{lint}\t{scope}\t{example}")
    sys.exit(0)
# The banned container paths and their sentence: clippy.toml's
# `disallowed-types` under `std::collections::` (the probe's judge pins their
# number, so a lost or added path is red there too).
if not Path("clippy.toml").is_file():
    print("LINT-SCOPES SCOPE ERROR: clippy.toml is missing — the banned container paths cannot be read")
    sys.exit(1)
CONTAINER_REASON = {row["path"]: row.get("reason", "")
                    for row in tomllib.loads(Path("clippy.toml").read_text()).get("disallowed-types", [])
                    if row.get("path", "").startswith("std::collections::")}
if not CONTAINER_REASON:
    print("LINT-SCOPES SCOPE ERROR: clippy.toml bans no std::collections path — the container class has no scope")
    sys.exit(1)
CONTAINER_PATHS = set(CONTAINER_REASON)
# ADR-0144 A2: `await_holding_invalid_type` matches the outermost type of a
# local live across an await, so every public type of `inf_foundation::bounded`
# with a lifetime parameter (a slot, or the answer that carries one: each
# borrows a capped container for its step) is an entry of clippy.toml's
# `await-holding-invalid-types`; the probe's judge requires a plant per entry.
AWAIT_PATHS = {row["path"]
               for row in tomllib.loads(Path("clippy.toml").read_text()).get("await-holding-invalid-types", [])
               if isinstance(row, dict) and "path" in row}
BOUNDED_DIR = Path("crates/inf-foundation/src/bounded")
RESERVATION = re.compile(r"^\s*pub\s+(?:struct|enum)\s+([A-Za-z_][A-Za-z_0-9]*)\s*<\s*'")
reservation_types = []  # `inf_foundation::bounded::T` per public lifetime type of bounded/
CONTAINER_BY_NAME = {path.rsplit("::", 1)[1]: path for path in CONTAINER_PATHS}
API_LINTS = {lint for lint in LINTS if lint.startswith("disallowed_")}
CELL_DIRS = [Path(p) for p in os.environ["INF_CELL_DIRS"].splitlines()]
ITEM = re.compile(r"^\s*(pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?(impl|mod|trait|struct|enum|type|use|const|static|fn)\b")
IMPL = re.compile(r"^\s*(?:unsafe\s+)?impl\b")
TRAIT = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?trait\s+([A-Za-z_][A-Za-z_0-9]*)")
NAMED = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(struct|enum|union|const|static)\s+(?:mut\s+)?([A-Za-z_][A-Za-z_0-9]*)")
USE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?use\s+(.*)$")
SCOPES = os.environ["INF_SCOPES"]
GROUPS = ("clippy::pedantic", "clippy::restriction", "clippy::style", "clippy::all", "warnings")
ROOT_ATTR = re.compile(
    r"#!\[cfg_attr\(\s*not\(test\),\s*deny\(\s*clippy::wildcard_enum_match_arm,\s*"
    r"clippy::match_wildcard_for_single_variants,?\s*\)\s*,?\s*\)\]"
)
PRINT_ATTR = re.compile(
    r"^#!\[cfg_attr\(\s*not\(test\),\s*deny\(\s*clippy::print_stderr,\s*clippy::print_stdout,?\s*\)"
    r"\s*,?\s*\)\]", re.M
)
REASON = re.compile(r'reason\s*=\s*"((?:[^"\\]|\\.)*)"')

errors, oks, deny_sites, api_sites = [], [], [], []
# (file, first line, last line, item key, record, site) per `container:` allow
container_sites = []
lossy_sites = []  # `file:line: impl Lossy for T` in cell production code
LOSSY = re.compile(r"^\s*impl(?:<[^>]*>)?\s+(?:[A-Za-z_][A-Za-z_0-9]*::)*Lossy\s+for\s+([^\s{]+)")
wrap_sites = []  # `file:line: code` per `WrapWithProof` spelling outside bounded/
WRAP = re.compile(r"\bWrapWithProof\b")
production_of = {}  # cell file -> its production lines (test modules blanked)
STRIPPER = str(Path(os.environ["INF_SCRIPT_DIR"]) / "strip-test-modules.awk")
TEST_ATTR = re.compile(r"^\s*#\[cfg\((?:test|all\(test,.*\))\)\]\s*$")  # the stripper's test-only attributes
# A `mod x;` anywhere in code, and the shape the audit resolves (rustc reads
# a raw identifier `r#x`'s file as x's).
MOD_TOKEN = re.compile(r"\bmod\s+(?:r#)?([A-Za-z0-9_]+)\s*;")
MOD_DECL = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(?:r#)?[A-Za-z0-9_]+\s*;\s*$")
PATH_ATTR = re.compile(r'^\s*#\[path\s*=\s*"([^"]+)"\s*\]\s*$')
PATH_NAMED = re.compile(r"\bpath\s*=")
INCLUDE = re.compile(r"\binclude!\s*[(\[{]")  # any of a macro's three delimiters
INCLUDE_LITERAL = re.compile(r'include!\s*[(\[{]\s*"([^"\\]+)"\s*[)\]}]')
strip_reports = {}  # cell file -> the stripper's report
test_module_files = {}  # the file of an out-of-line test module (test code whole) -> its declaration
production_files = set()  # the cell crates' roots and the files their other `mod x;` name
test_decls = {}  # cell file -> indexes of its lines that declare one


def next_item_at(lines, at):
    i = at
    while i < len(lines):
        s = lines[i].strip()
        if not s or s.startswith("//"):
            i += 1
        elif s.startswith("#[") or s.startswith("#!["):
            i = attribute_end(lines, i)
        else:
            return i
    return len(lines) - 1


def next_item(lines, at):
    return lines[next_item_at(lines, at)]


def impl_type(header):
    """`Type` of an `impl<…> [Trait<…> for] path::Type<…> … {` header."""
    s = re.sub(r"^\s*(?:unsafe\s+)?impl\s*", "", header)
    if s.startswith("<"):
        depth = 0
        for k, ch in enumerate(s):
            depth += (ch == "<") - (ch == ">")
            if depth == 0:
                s = s[k + 1:]
                break
    s = s.split("{", 1)[0]
    s = re.split(r"\s+for\s+", s, maxsplit=1)[-1].strip()
    m = re.match(r"[A-Za-z_][A-Za-z_0-9:]*", s)
    return m.group(0).rsplit("::", 1)[-1] if m else s


def item_key(lines, at, last):
    """The container table's key of the item at `lines[at]` (ADR-0163 D2):
    the keyword and name; a method qualified by its `impl` (or trait) type;
    a `use` by its path text, a brace group written `{…}` so a path added to
    the group is a higher count on the same row, not a new row."""
    text = lines[at]
    fn = FN.match(text)
    if fn:
        for i in range(at - 1, -1, -1):
            owner = TRAIT.match(lines[i])
            if not (owner or IMPL.match(lines[i])):
                continue
            end = scope_table._body_end(lines, i)
            if end is not None and end >= at:
                name = owner.group(1) if owner else impl_type(" ".join(lines[i:i + 8]))
                return f"fn {name}::{fn.group(9)}"
        return f"fn {fn.group(9)}"
    use = USE.match(text)
    if use:
        path = re.sub(r"\s+", " ", " ".join([use.group(1)] + lines[at + 1:last + 1]))
        path = re.sub(r"\{.*\}", "{…}", path).split(";", 1)[0].strip()
        return f"use {path}"
    named = NAMED.match(text)
    return f"{named.group(1)} {named.group(2)}" if named else text.strip()


def production_lines(path):
    key = str(path)
    if key not in production_of:
        production_of[key] = subprocess.check_output(["awk", "-f", STRIPPER, key], text=True).split("\n")
    return production_of[key]


def strip_report(path):
    key = str(path)
    if key not in strip_reports:
        strip_reports[key] = subprocess.check_output(["awk", "-v", "mode=report", "-f", STRIPPER, key], text=True)
    return strip_reports[key]


def line_depths(lines):
    """The brace depth of code at each line's start (comments, strings and
    char literals are not code)."""
    delta = [0] * len(lines)
    for i, _, ch in scope_table.code_chars(lines):
        delta[i] += (ch == "{") - (ch == "}")
    depths, depth = [], 0
    for step in delta:
        depths.append(depth)
        depth += step
    return depths


def blanked(lines, literals=False):
    """`lines` with comments blanked and, unless `literals`, string, raw-string
    and char literals too; every column kept (the gates' one lexer)."""
    out = [list(" " * len(line)) for line in lines]
    for i, j, ch in scope_table.code_chars(lines, literals=literals):
        out[i][j] = ch
    return ["".join(row) for row in out]


def own_attributes(text, at):
    """The (first, end) line ranges, in source order, of the outer attributes
    of the item at `text[at]` (comments blanked), read upward over blank and
    comment lines. At an item's level a line that ends in `]` ends an outer
    attribute, which starts at the nearest `#[` line above; an inner
    attribute (`#![`, the module's own) has none above it."""
    spans, k = [], at
    while k > 0:
        above = text[k - 1].strip()
        if not above:
            k -= 1
            continue
        if not above.endswith("]"):
            break
        first = next((m for m in range(k - 1, -1, -1) if text[m].lstrip().startswith("#[")), None)
        if first is None:
            break
        spans.append((first, k))
        k = first
    return spans[::-1]


def module_declarations(path):
    """Each `mod x;` in a cell file's code (comments are not code) and the
    file it names: the declaration's own `#[path]` (rustc reads the first),
    else Rust's, beside a crate root or mod.rs, else under the declaring
    file's stem; and each file an `include!` names, beside the declaring
    file. That holds for a declaration on its own line, at the file's own
    level, its attributes above it, and a path only `#[path = "…"]` names:
    any other declaration is red (its scope is not established; inside an
    inline module or a block rustc adds the module's name to the path), as
    is an `include!` of an expression. The stripper reports a `mod x;` under
    a test-only attribute (`modfile x`); with that attribute among its own,
    its file is test code whole, as an inline test module's body is: outside
    the API audit and the backstop, the declaration (which carries the
    module's allow) blanked like an inline module's `mod x {`, and red if
    not found. Any other declaration's file, and an included one, is
    production code."""
    lines = path.read_text(encoding="utf-8", errors="replace").split("\n")
    code = blanked(lines)
    joined = "\n".join(code)
    decls, includes = list(MOD_TOKEN.finditer(joined)), list(INCLUDE.finditer(joined))
    if not decls and not includes:
        return
    text = blanked(lines, literals=True)
    starts = [0]
    for line in code:
        starts.append(starts[-1] + len(line) + 1)
    for m in includes:
        i = bisect.bisect_right(starts, m.start()) - 1
        literal = INCLUDE_LITERAL.match(text[i], m.start() - starts[i])
        if not literal:
            errors.append(f"{path}:{i + 1}: `include!` names its file by an expression the audit does not "
                          "read — its scope is not established (name it by a string literal)")
            continue
        production_files.add(os.path.normpath(path.parent / literal.group(1)))
    names = {line.split()[1] for line in strip_report(path).splitlines() if line.startswith("modfile ")}
    depths = line_depths(lines)
    for m in decls:
        i, name = bisect.bisect_right(starts, m.start()) - 1, m.group(1)
        if depths[i]:
            errors.append(f"{path}:{i + 1}: `mod {name};` inside an inline module or a block — rustc nests "
                          "the enclosing module's name in its path, which the audit does not resolve: its "
                          "scope is not established (declare the enclosing module out of line)")
            continue
        if not MOD_DECL.match(code[i]):
            errors.append(f"{path}:{i + 1}: `mod {name};` is not on a line of its own, its attributes on the "
                          "lines above — the audit does not resolve its file: its scope is not established")
            continue
        spans = own_attributes(text, i)
        attrs = [" ".join(t.strip() for t in text[first:end]) for first, end in spans]
        if any(PATH_NAMED.search(" ".join(code[first:end])) and not PATH_ATTR.match(attr)
               for (first, end), attr in zip(spans, attrs)):
            errors.append(f"{path}:{i + 1}: `mod {name};` names its file through an attribute the audit does "
                          "not read (only `#[path = \"…\"]` alone) — its scope is not established")
            continue
        named = [m.group(1) for m in map(PATH_ATTR.match, attrs) if m]
        root_like = path.name in ("lib.rs", "main.rs", "mod.rs") or path.parent.name == "bin"
        base = path.parent if root_like else path.parent / path.stem
        candidates = [path.parent / named[0]] if named else [base / f"{name}.rs", base / name / "mod.rs"]
        found = next((c for c in candidates if c.is_file()), None)
        if not (name in names and any(TEST_ATTR.match(a) for a in attrs)):
            if found is not None:
                production_files.add(os.path.normpath(found))
            continue
        if found is None:
            errors.append(f"{path}:{i + 1}: test-only `mod {name};` names no file the audit can find "
                          f"({', '.join(map(str, candidates))}) — its scope is not established")
            continue
        test_module_files.setdefault(os.path.normpath(found), (f"{path}:{i + 1}", name))
        test_decls.setdefault(str(path), set()).add(i)


def declared_file(path, item):
    """The file an out-of-line `mod x;` names, as rustc resolves it without a
    `#[path]`, or None for any other item and for a module it cannot find."""
    if not MOD_DECL.match(item):
        return None
    name = MOD_TOKEN.search(item).group(1)
    base = path.parent if path.name in ("lib.rs", "main.rs", "mod.rs") else path.parent / path.stem
    return next((c for c in (base / f"{name}.rs", base / name / "mod.rs") if c.is_file()), None)


def container_names(lines):
    """(line, column, name, path), 1-based, of each banned name in the code of
    `lines` (comments, strings and char literals are not code) and of each use
    of a same-file `as` rename of one; the rename's own token is not a use.
    The text census of a file this host does not compile, and the backstop.
    A rename re-exported from another file is not followed (review's)."""
    banned = "|".join(map(re.escape, sorted(CONTAINER_BY_NAME)))
    if not re.search(rf"\b({banned})\b", "\n".join(lines)):
        return []
    code = blanked(lines)
    starts = [0]
    for line in code:
        starts.append(starts[-1] + len(line) + 1)
    paths, renames = dict(CONTAINER_BY_NAME), set()
    for m in re.finditer(rf"\b({banned})\s+as\s+([A-Za-z][A-Za-z0-9_]*|_[A-Za-z0-9_]+)\b", "\n".join(code)):
        paths[m.group(2)] = CONTAINER_BY_NAME[m.group(1)]
        i = bisect.bisect_right(starts, m.start(2)) - 1
        renames.add((i, m.start(2) - starts[i]))
    name = re.compile(r"\b(" + "|".join(map(re.escape, sorted(paths))) + r")\b")
    return [(i + 1, m.start() + 1, m.group(1), paths[m.group(1)])
            for i, line in enumerate(code) for m in name.finditer(line) if (i, m.start()) not in renames]


def host_gated(file):
    """The `target_os` this module file is declared under, if any: its
    `mod` item's attributes in the parent file (one level, as the tree
    declares `kqueue` and `uring`)."""
    p = Path(file)
    stem = p.parent.name if p.name == "mod.rs" else p.stem
    here = p.parent.parent if p.name == "mod.rs" else p.parent
    parents = [here / n for n in ("lib.rs", "main.rs", "mod.rs")] + [here.with_suffix(".rs")]
    for parent in parents:
        if not parent.is_file() or parent == p:
            continue
        lines = parent.read_text(encoding="utf-8", errors="replace").split("\n")
        for i, line in enumerate(lines):
            if re.match(rf"^\s*(pub(\([^)]*\))?\s+)?mod\s+{re.escape(stem)}\s*;", line):
                j = i
                while j > 0 and lines[j - 1].strip().startswith("#["):
                    j -= 1
                m = re.search(r'target_os\s*=\s*"([A-Za-z0-9_]+)"', " ".join(lines[j:i]))
                return m.group(1) if m else None
    return None


def audit(path, exempt_sites):
    lines = path.read_text(encoding="utf-8", errors="replace").split("\n")
    cell = any(path.is_relative_to(root) for root in CELL_DIRS) and str(path) not in test_module_files
    production = []
    if cell:
        if "unterminated" in strip_report(path):
            errors.append(f"{path}: test-only module never closed; API audit cannot establish scope")
        production = production_lines(path)
        for i in test_decls.get(str(path), ()):
            production[i] = ""
        joined = "\n".join(production)
        if path.name != "limits.rs" and ("Cap::entries" in joined or "Cap::derived" in joined):
            code = {(n, c) for n, c, _ in scope_table.code_chars(production)}
            for n, line in enumerate(production):
                for m in re.finditer(r"\bCap::(entries|derived)\b", line):
                    if (n, m.start()) in code:
                        errors.append(f"{path}:{n + 1}: `Cap::{m.group(1)}` outside a `limits.rs` — a cap "
                                      "is a named const of its crate's `limits` module, or derived from one "
                                      "there (ADR-0163 D2, ADR-0177 D1)")
        if "Lossy" in "\n".join(production):
            for n, line in enumerate(blanked(production)):
                m = LOSSY.match(line)
                if m:
                    lossy_sites.append(f"{path}:{n + 1}: impl Lossy for {m.group(1)}")
        if not path.is_relative_to(BOUNDED_DIR) and "WrapWithProof" in "\n".join(production):
            for n, line in enumerate(blanked(production)):
                if WRAP.search(line):
                    wrap_sites.append(f"{path}:{n + 1}: {line.strip()}")
        if path.is_relative_to(BOUNDED_DIR):
            for n, line in enumerate(blanked(production, literals=True)):
                m = RESERVATION.match(line)
                if not m:
                    continue
                qualified = f"inf_foundation::bounded::{m.group(1)}"
                reservation_types.append(qualified)
                if qualified not in AWAIT_PATHS:
                    errors.append(f"{path}:{n + 1}: `{m.group(1)}` has a lifetime parameter, so it borrows a capped "
                                  "container for its step and is an entry of clippy.toml's "
                                  "`await-holding-invalid-types`, with a plant in the probe (ADR-0144 A2)")
    i = 0
    while i < len(lines):
        s = lines[i].strip()
        if not (s.startswith("#[") or s.startswith("#![")):
            i += 1
            continue
        end = attribute_end(lines, i)
        text = " ".join(l.strip() for l in lines[i:end])
        site = f"{path}:{i + 1}"
        i = end
        head = REASON.sub("", text)  # lint names; never the reason text
        deny = scope_table.DENY.match(text)
        if deny and scope_table.denied([text], inner=bool(deny.group(1))):
            fn = FN.match(next_item(lines, end))
            deny_sites.append((str(path), int(site.rsplit(":", 1)[1]), bool(deny.group(1)), fn.group(9) if fn else ""))
        if not re.search(r"\b(allow|expect)\s*\(", head):
            continue
        named = [l for l in LINTS if re.search(rf"\b{l}\b", head)
                 and (l not in API_LINTS or (cell and production[next_item_at(lines, end)].strip()))]
        group = [g for g in GROUPS if re.search(rf"(^|[(,\s]){re.escape(g)}([),\s]|$)", head)]
        if not named and not group:
            continue
        if group:
            # A group that contains a lint of the table hides it.
            errors.append(f"{site}: group suppression `{group[0]}` hides the ADR-0144 lints")
            continue
        if s.startswith("#!["):
            errors.append(f"{site}: inner attribute silences {named[0]} for a whole scope")
        elif "cfg_attr" in head:
            errors.append(f"{site}: cfg_attr suppression of {named[0]} is conditional and hidden")
        elif re.search(r"\bexpect\s*\(", head):
            errors.append(f"{site}: `expect` silences {named[0]}; use allow with a reason")
        else:
            reason = REASON.search(text)
            item = next_item(lines, end)
            fn = FN.match(item)
            if not reason:
                errors.append(f"{site}: allow of {named[0]} without a reason")
            else:
                why = reason.group(1)
                valid = True
                for lint in named:
                    scope, classes = LINTS[lint]
                    if not classes:
                        errors.append(f"{site}: {lint} admits no allow — {NO_ALLOW[lint]}")
                        valid = False
                        continue
                    if not why.startswith(classes) or not why.partition(":")[2].strip():
                        errors.append(f"{site}: reason class of {lint} must be one of {', '.join(classes)}")
                        valid = False
                    if scope == "fn" and not fn:
                        errors.append(f"{site}: allow of {lint} is not on a function")
                        valid = False
                    if scope == "statement" and (fn or ITEM.match(item)) and not (
                            (fn and why.startswith(("clock:", "raw:")))
                            or (MOD_DECL.match(item) and why.startswith("raw:"))):
                        errors.append(f"{site}: {lint} needs a statement; only clock: and raw: permit a "
                                      "function, only raw: a declared module")
                        valid = False
                    kind = ITEM.match(item)
                    if scope == "item" and not fn and (not kind or kind.group(2) in ("impl", "mod", "trait", "type")):
                        errors.append(f"{site}: {lint} needs a narrow item, never a module, impl, trait or alias")
                        valid = False
                if valid:
                    oks.append(f"{site} — {why}")
                    api = set(named) & API_LINTS
                    if api:
                        first = next_item_at(lines, end)
                        declared = declared_file(path, item)
                        if declared is not None:
                            where, first, last = declared, 0, len(declared.read_text(encoding="utf-8").split("\n"))
                        else:
                            where, last = path, scope_table._body_end(lines, first, statement=not bool(fn))
                        if last is None or last < first:
                            errors.append(f"{site}: API allow has no narrow scope the audit can close")
                        else:
                            api_sites.append((str(where), first + 1, last + 1, api, why.split(":", 1)[0]))
                            if "disallowed_types" in api and why.startswith("container:"):
                                record = why.partition(":")[2].strip()
                                key = item_key(lines, first, last)
                                container_sites.append((str(path), first + 1, last + 1, key, record, site))
                    if why.startswith("ADR-0143:") and fn:
                        exempt_sites.append((str(path), fn.group(9), why.split("column", 1)[-1].strip()))


def git(*args):
    return subprocess.run(["git", *args], capture_output=True, text=True)


def rows_of(text, label):
    rows = []
    for n, line in enumerate(text.split("\n"), 1):
        if not line.strip() or line.startswith("#"):
            continue
        cols = line.split("\t")
        if len(cols) != 3 or not all(cols):
            errors.append(f"{label}:{n}: malformed row (file<TAB>fn<TAB>column)")
            continue
        rows.append(tuple(cols))
    return rows


def walked(listed, *args):
    """A walk's listing, or the scope error: a directory the walk cannot read fails the
    audit, never a shorter one (scripts/source_files.py)."""
    try:
        return listed(*args)
    except WalkError as err:
        print(f"LINT-SCOPES SCOPE ERROR: {err}")
        sys.exit(1)


# ---- D1: every crate root carries the attribute
roots = 0
for top in (Path("crates"), Path("bins")):
    for crate in walked(subdirectories, top):
        src = crate / "src"
        if not (crate / "Cargo.toml").is_file() or not src.is_dir():
            continue
        crate_roots = [p for p in (src / "lib.rs", src / "main.rs") if p.is_file()]
        crate_roots += walked(listing, src / "bin", "*.rs") if (src / "bin").is_dir() else []
        for root in crate_roots:
            roots += 1
            if not ROOT_ATTR.search(root.read_text()):
                errors.append(f"{root}: crate root lacks the ADR-0144 D1 wildcard deny")
            if crate.as_posix() not in PRINT_EXEMPT and not PRINT_ATTR.search(root.read_text()):
                errors.append(f"{root}: crate root lacks the print deny (print_stderr, print_stdout): "
                              "one thread writes the node's lines (inf_runtime::lines)")
if len(PRINT_EXEMPT) > PRINT_EXEMPT_MAX:
    errors.append(f"{SELF}: {len(PRINT_EXEMPT)} crates exempt from the print deny, over "
                  f"{PRINT_EXEMPT_MAX}: a new crate says its lines through inf_runtime::lines")
if roots == 0:
    print("LINT-SCOPES SCOPE ERROR: no crate root found under crates/ and bins/")
    sys.exit(1)

# ---- the cell crates' out-of-line test modules, before any file is audited.
# A file production code also compiles (a crate root, a production `mod`'s
# file: the mock swap's twin, a `#[path]` alias; an `include!`'s) stays
# production code.
for cell_dir in CELL_DIRS:
    cell_bins = walked(listing, cell_dir / "bin", "*.rs") if (cell_dir / "bin").is_dir() else []
    production_files.update(os.path.normpath(p) for p in [cell_dir / "lib.rs", cell_dir / "main.rs"]
                            + cell_bins if p.is_file())
    try:
        for dirpath, dirnames, names in os.walk(cell_dir, onerror=unreadable):
            dirnames.sort()
            for name in sorted(names):
                if name.endswith(".rs"):
                    module_declarations(Path(dirpath) / name)
    except WalkError as err:
        print(f"LINT-SCOPES SCOPE ERROR: {err}")
        sys.exit(1)
for file in sorted(production_files & set(test_module_files)):
    site, name = test_module_files.pop(file)
    errors.append(f"{site}: test-only `mod {name};` names {file}, which production code also compiles "
                  "(a crate root, the file of a `mod` with no test-only attribute, or an `include!`'s) — "
                  "its scope is not established")

# ---- D2: the suppression audit, over every .rs of the trees but a fuzz workspace's (its
# targets' scopes are the table's, below) and a build's output, a directory holding Cargo's
# CACHEDIR.TAG (scripts/source-files.sh's walk): never a directory left out by the name target.
files, exempt_sites = 0, []
for top in ("crates", "bins", "tests"):
    if not os.path.isdir(top):
        continue
    try:
        listed = source_files("*.rs", top)
    except WalkError as err:
        print(f"LINT-SCOPES SCOPE ERROR: {err}")
        sys.exit(1)
    for path in sorted(listed):
        if "fuzz" in path.parts[:-1]:
            continue
        files += 1
        audit(path, exempt_sites)

# ---- D2/D3: the scope table — every fuzz target is named by a row, every
# row's target and file exist, and the source reflects the table exactly:
# a scope's `deny` families are denied on that scope (the file's own inner
# attribute, or the outer attribute on the item), its `ratchet` families are
# not, and no decoder deny sits where no row names it. The targets are the
# `crates/*/fuzz` manifests' [[bin]] rows, read by the fuzz-target census's
# row reader (ADR-0198 D1), whose gate holds every file under fuzz_targets/ to
# a row; this gate runs none of the census's other checks.
targets = set()
for crate in walked(subdirectories, Path("crates")):
    manifest = crate / "fuzz" / "Cargo.toml"
    if manifest.is_file():
        try:
            rows = fuzz_targets.bin_rows(str(manifest))
        except fuzz_targets.CensusError as err:
            print(f"LINT-SCOPES SCOPE ERROR: {err}")
            sys.exit(1)
        targets |= {f"{crate.name}/{name}" for name, _ in rows if name}
if not Path(SCOPES).is_file():
    print(f"LINT-SCOPES SCOPE ERROR: {SCOPES} is missing")
    sys.exit(1)
scopes_tbl = scope_table.load(SCOPES)
errors += scopes_tbl.errors
for t in sorted(scopes_tbl.targets - targets):
    errors.append(f"{SCOPES}: fuzz target `{t}` does not exist")
for t in sorted(targets - scopes_tbl.targets):
    errors.append(f"fuzz target `{t}` is named by no row of {SCOPES} — a decoder chooses its lint scope")
if not targets:
    print("LINT-SCOPES SCOPE ERROR: no fuzz target found in the crates/*/fuzz manifests' [[bin]] rows")
    sys.exit(1)
reflected = set()  # (file, item) scopes whose source was read
for (file, item), fams in sorted(scopes_tbl.scopes.items()):
    where = f"{file}::{item}" if item else file
    if not Path(file).is_file():
        errors.append(f"{SCOPES}: `{file}` does not exist")
        continue
    lines = Path(file).read_text(encoding="utf-8", errors="replace").split("\n")
    if item:
        found = scope_table.locate_item(lines, item)
        if isinstance(found, str):
            errors.append(f"{SCOPES}: `{where}`: {found}")
            continue
        have = scope_table.denied(found[0], inner=False)
    else:
        have = scope_table.denied(scope_table.leading_attributes(lines), inner=True)
    reflected.add((file, item))
    want = {l for fam, tier in fams.items() if tier == "deny" for l in scope_table.FAMILIES[fam]}
    place = f"on `fn {item}`" if item else "among the file's own inner attributes"
    for lint in sorted(want - have):
        errors.append(f"{SCOPES}: `{where}` is tier deny for clippy::{lint} and lacks `cfg_attr(not(test), deny(…))` {place}")
    for lint in sorted(have - want):
        errors.append(f"{where}: denies clippy::{lint}, which {SCOPES} still ratchets — move the row to deny")
for file, line, inner, fn_name in deny_sites:
    scope = (file, "" if inner else fn_name)
    if scope not in scopes_tbl.scopes:
        errors.append(f"{file}:{line}: a decoder deny that no row of {SCOPES} names — the table is its one home")
    elif inner and scope in reflected:
        lines = Path(file).read_text(encoding="utf-8", errors="replace").split("\n")
        if line >= scope_table.first_item_line(lines):
            errors.append(f"{file}:{line}: a decoder deny inside a nested module — the row names the file")
denied_n, ratchet_n = len(scopes_tbl.families("deny")), len(scopes_tbl.families("ratchet"))

# ---- D5: the same audit checks resolved API paths from the ratchet's two
# existing JSON passes. --force-warn exposes even allowed calls, so a clock:
# allow cannot hide a file acquisition, nor a boot: allow an ambient clock.
diagnostics = os.environ.get("INF_LINT_API_DIAGNOSTICS")
container_spans = set()  # (file, line, column) of the banned paths, cell production code
unallowed = set()  # (file, line) of a banned path the audit already reports
reported = set()  # (file, line, path): a site both builds report is printed once
if diagnostics:
    completed, resolved, in_build = 0, set(), set()
    expected = {lint for _, _, _, lints, _ in api_sites for lint in lints}
    for raw in Path(diagnostics).read_text().splitlines():
        try:
            message = json.loads(raw)
        except ValueError:
            continue
        if message.get("reason") == "build-finished":
            completed += 1
            if message.get("success") is not True:
                errors.append(f"API audit build {completed} failed")
            missing = expected - in_build
            if missing:
                errors.append(f"API audit build {completed} lacks force-warn witnesses for {sorted(missing)}")
            in_build.clear()
        if message.get("reason") != "compiler-message":
            continue
        d = message["message"]
        code = (d.get("code") or {}).get("code", "").removeprefix("clippy::")
        if code not in API_LINTS:
            continue
        match = re.search(r"use of a disallowed (?:method|type) `([^`]+)`", d["message"])
        if not match:
            errors.append(f"resolved API diagnostic has no path: {d['message']}")
            continue
        path = match.group(1)
        fs = path.startswith(("std::fs::", "std::path::Path::", "std::os::unix::fs::"))
        clock = path.startswith(("std::time::", "core::arch::")) or path in {
            "libc::clock_gettime", "libc::gettimeofday", "libc::time"
        }
        container = code == "disallowed_types" and path in CONTAINER_PATHS
        # ADR-0221 D5: clippy.toml's two writes of a MANIFEST; ADR-0202 D7: its
        # other `inf_log::` entries are whole listings.
        manifest = path in {"inf_log::manifest_envelope", "inf_log::write_unit"}
        # ADR-0189 D2: the write of the catalog's `META`, the writer's swap's.
        catalog = path == "inf_log::meta::write_meta"
        # ADR-0225 D5: the one constructor of an add of a root's `ckpt`.
        receipt = path == "inf_log::root::RootAdd::new"
        # ADR-0261 D1: the number of a directory's descriptor.
        driver = path == "inf_foundation::DirFd::raw"
        # ADR-0243 D2: what takes a name away through the filesystem seam.
        unlink = path in {
            "inf_log::fs::SegmentFs::remove_file", "inf_log::fs::SegmentFs::unlink_tier",
            "inf_log::fs::remove_listed", "inf_log::flush::unlink_tier_file",
            "inf_log::blob::unlink_extent_file", "inf_log::blob::unlink_quarantined_file",
            "inf_log::scan::cut_segments", "inf_log::fs::DueUnlink::of",
            "inf_log::fs::SegmentFs::rename", "inf_log::blob::quarantine_extent_file",
            "inf_log::blob::revive_extent_file",
        }
        listing = (path.startswith("inf_log::") and not manifest and not catalog
                   and not receipt and not unlink)
        # ADR-0222 D3: what drops a data directory's lock, makes a hold, or
        # drops or frees a ring's entry of it.
        hold = path in {"std::fs::File::unlock", "libc::flock", "libc::syscall"} or path.startswith(
            ("inf_runtime::OwnerHold::", "io_uring::"))
        # ADR-0217 D6: clippy.toml's `EntryMeter` entries are a meter's starts;
        # D8: those of the three tiers are the raw tier's reads.
        meter = path.startswith("inf_doc::path::EntryMeter::")
        raw = path.startswith(("inf_doc::tape::", "inf_doc::arena::", "inf_doc::cursor::"))
        # ADR-0209 D3: the process environment, a named row with no class, so
        # no allow sanctions a cell production read or write of it.
        environment = path.startswith("std::env::") or path in {
            "libc::getenv", "libc::setenv", "libc::unsetenv", "libc::putenv"
        }
        # Standard error has one writer, and every exit of the node waits for
        # its line: an exit has no class (`inf_runtime::lines`).
        if environment or path == "std::process::exit":
            classes = set()
        elif path == "std::io::stderr":
            classes = {"control-thread"}
        elif hold:
            classes = {"hold"}
        elif fs:
            classes = {"fs-seam", "boot", "control-thread"}
        elif clock:
            classes = {"clock"}
        elif container:
            classes = {"container"}
        elif manifest:
            classes = {"manifest"}
        elif catalog:
            classes = {"catalog"}
        elif receipt:
            classes = {"receipt"}
        elif driver:
            classes = {"driver"}
        elif unlink:
            classes = {"unlink"}
        elif listing:
            classes = {"listing"}
        elif meter:
            classes = {"meter"}
        elif raw:
            classes = {"raw"}
        else:
            classes = set()
        for span in d["spans"]:
            file, line = span["file_name"], span["line_start"]
            if Path(file).is_absolute() and Path(file).is_relative_to(Path.cwd()):
                file = str(Path(file).relative_to(Path.cwd()))
            if not span.get("is_primary") or not any(Path(file).is_relative_to(root) for root in CELL_DIRS):
                continue
            resolved.add((file, line, code, path))
            if container:
                container_spans.add((file, line, span["column_start"]))
            in_build.add(code)
            if (file, line, path) in reported:
                continue  # the other build's report of the same site
            if not any(file == f and first <= line <= last and code in lints and cls in classes
                       for f, first, last, lints, cls in api_sites):
                reported.add((file, line, path))
                if environment:
                    errors.append(f"{file}:{line}: {path} reads or writes the process environment in "
                                  "cell code, which no allow admits (ADR-0209 D3): decode before any "
                                  "cell starts and pass the selection in")
                    continue
                why = (f" — {CONTAINER_REASON[path]}; a new `container:` allow is red too: the exemption "
                       "table only shrinks" if container else "")
                errors.append(f"{file}:{line}: {path} lacks a narrow allow of its own API class{why}")
                if container:
                    unallowed.add((file, line))
    if completed != 2:
        errors.append(f"API audit needs two completed feature-set builds, got {completed}")
    if in_build:
        errors.append("API audit has diagnostics after its last completed build")
    if not resolved:
        errors.append("API audit saw no resolved call; a missing force-warn carrier is not a clean audit")
    print(f"API call-class audit: {len(resolved)} resolved production sites, {completed} completed builds")

# ---- ADR-0163 D2: the container census. A `container:` allow covers the
# distinct primary spans (file, line, column) of the banned paths inside its
# item; a span inside two allowed items belongs to the narrower. A file this
# host does not compile (a `mod` under another `target_os`) is counted from
# its text instead (a same-file rename counted), and disclosed.
# ---- ADR-0163 D2: the container exemption table's rows.
# Columns: file, item, count, record, expiry. The census generates them,
# carrying each expiry, which is set by hand and only moves earlier.
DATE = re.compile(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$")
GATE_MAX = re.compile(r"^CONTAINER_EXEMPTIONS_MAX=([0-9]+)[ \t]*$", re.M)
# The approved copies read each ref's maximum with GATE_MAX, so this gate's
# own line is held to it: one line, the value in use. Respelled, a copy
# would read as predating the container gate and its comparison be skipped.
own_max = GATE_MAX.findall((Path(os.environ["INF_SCRIPT_DIR"]) / "check-lint-scopes.sh").read_text())
if own_max != [str(CONTAINER_MAX)]:
    print(f"LINT-SCOPES SCOPE ERROR: the gate spells CONTAINER_EXEMPTIONS_MAX on {len(own_max)} line(s) "
          f"the approved copies can read ({', '.join(own_max) or 'none'}), in use {CONTAINER_MAX}: keep it "
          "one line, `CONTAINER_EXEMPTIONS_MAX=<digits>` alone")
    sys.exit(1)
# ADR-0201 D1: record -> the later date its rows may move onto, read from each
# of the gate's two move lines, in this gate and in each approved copy, as
# GATE_MAX is. Each line is spelled once and alone, so every copy reads it.
GATE_MOVES = re.compile(r'^CONTAINER_EXPIRY_MOVES="([^"\n]*)"[ \t]*$', re.M)
FIRST_MOVES, SECOND_MOVES = "CONTAINER_EXPIRY_MOVES", "CONTAINER_EXPIRY_MOVES_2"
MOVE_LINES = {FIRST_MOVES: GATE_MOVES,
              SECOND_MOVES: re.compile(r'^CONTAINER_EXPIRY_MOVES_2="([^"\n]*)"[ \t]*$', re.M)}
# Every gate line that assigns a CONTAINER_EXPIRY_MOVES<suffix> name, whatever
# its suffix, indentation or declaring keyword: one not in MOVE_LINES is a
# third move line.
ANY_MOVES = re.compile(r"^[ \t]*(?:(?:export|readonly|declare|typeset)(?:[ \t]+-[A-Za-z]+)*[ \t]+)?"
                       r"(CONTAINER_EXPIRY_MOVES\w*)\+?=", re.M)


def moves_in(source, label, name=FIRST_MOVES):
    """The per-record dates a copy of this gate spells on its move line `name`, or None
    when it spells no such line."""
    found = MOVE_LINES[name].findall(source)
    if not found:
        return None
    if len(found) != 1:
        print(f"LINT-SCOPES SCOPE ERROR: {label} spells {name} on {len(found)} lines: "
              f"keep it one line, `{name}=\"<record>=<date> …\"` alone")
        sys.exit(1)
    moves = {}
    for entry in found[0].split():
        record, _, date = entry.partition("=")
        try:
            due = datetime.date.fromisoformat(date) if DATE.match(date) else None
        except ValueError:
            due = None
        if record not in RECORDS or due is None or record in moves:
            print(f"LINT-SCOPES SCOPE ERROR: {label}: {name} entry `{entry}` is not "
                  f"`<record>=<YYYY-MM-DD>` for a site record ({' '.join(RECORDS)}), once")
            sys.exit(1)
        moves[record] = due
    return moves


GATE_TEXT = (Path(os.environ["INF_SCRIPT_DIR"]) / "check-lint-scopes.sh").read_text()
# ADR-0251 D1: the day the rows are judged at is the UTC date, whatever the box's zone, or
# INF_CHECK_TODAY for a past tree. The OK line names it.
JUDGED = os.environ.get("INF_CHECK_TODAY", "")
try:
    if JUDGED and not DATE.fullmatch(JUDGED):
        raise ValueError
    today = datetime.date.fromisoformat(JUDGED) if JUDGED else datetime.datetime.now(datetime.timezone.utc).date()
except ValueError:
    print(f"LINT-SCOPES SCOPE ERROR: INF_CHECK_TODAY={JUDGED!r} is not YYYY-MM-DD")
    sys.exit(1)
JUDGED = f"rows judged on {today} ({'INF_CHECK_TODAY' if JUDGED else 'UTC'})"
MOVES = moves_in(GATE_TEXT, SELF)
if MOVES is None:
    print("LINT-SCOPES SCOPE ERROR: the gate spells no CONTAINER_EXPIRY_MOVES line")
    sys.exit(1)
if MOVES != moves_in(f'CONTAINER_EXPIRY_MOVES="{os.environ["INF_CONTAINER_MOVES"]}"', "INF_CONTAINER_MOVES"):
    print("LINT-SCOPES SCOPE ERROR: the gate's CONTAINER_EXPIRY_MOVES line is not the one in use")
    sys.exit(1)
# ADR-0201 D1: the second line is read as the first is, and is the one in use;
# empty, it moves nothing (its end state once its last record leaves).
MOVES_2 = moves_in(GATE_TEXT, SELF, SECOND_MOVES)
if MOVES_2 is None:
    print(f"LINT-SCOPES SCOPE ERROR: the gate spells no {SECOND_MOVES} line: keep it one line, "
          f"`{SECOND_MOVES}=\"\"` once its last record leaves")
    sys.exit(1)
if MOVES_2 != moves_in(f'CONTAINER_EXPIRY_MOVES_2="{os.environ["INF_CONTAINER_MOVES_2"]}"',
                       "INF_CONTAINER_MOVES_2", SECOND_MOVES):
    print(f"LINT-SCOPES SCOPE ERROR: the gate's {SECOND_MOVES} line is not the one in use")
    sys.exit(1)
third = sorted(set(ANY_MOVES.findall(GATE_TEXT)) - set(MOVE_LINES))
if third:
    print(f"LINT-SCOPES SCOPE ERROR: the gate spells {', '.join(third)}: a third expiry move is the ADR "
          f"that supersedes ADR-0201 (STOP rule 2), never a move line beside {FIRST_MOVES} and {SECOND_MOVES}")
    sys.exit(1)
# ADR-0201 D1: the second line is keyed to the first line in use: each of its
# entries raises a record the first line moves, past its first-line date.
for record, due in sorted(MOVES_2.items()):
    if record not in MOVES:
        errors.append(f"{SECOND_MOVES}: {record}={due} names a record the {FIRST_MOVES} line in use lacks "
                      "— the second line only raises a first-line record's date (ADR-0201 D1)")
    elif due <= MOVES[record]:
        errors.append(f"{SECOND_MOVES}: {record}={due} is not after its {FIRST_MOVES} date {MOVES[record]} "
                      "— the second line only raises a first-line record's date (ADR-0201 D1)")


def container_rows(text, label):
    rows = {}
    for n, line in enumerate(text.split("\n"), 1):
        if not line.strip() or line.startswith("#"):
            continue
        cols = line.split("\t")
        at = f"{label}:{n}"
        if len(cols) != 5 or not all(cols):
            errors.append(f"{at}: malformed row (file<TAB>item<TAB>count<TAB>record<TAB>expiry)")
            continue
        file, item, count, record, expiry = cols
        if not re.fullmatch(r"[1-9][0-9]*", count):
            errors.append(f"{at}: count `{count}` is not a positive integer")
            continue
        if record not in RECORDS:
            errors.append(f"{at}: record `{record}` is not a site record ({' '.join(RECORDS)})")
            continue
        try:
            due = datetime.date.fromisoformat(expiry) if DATE.match(expiry) else None
        except ValueError:
            due = None
        if due is None:
            errors.append(f"{at}: expiry `{expiry}` is not a date (YYYY-MM-DD)")
            continue
        if (file, item) in rows:
            errors.append(f"{at}: {file} `{item}` is listed twice")
            continue
        rows[(file, item)] = (int(count), record, due)
    return rows


def holder(file, line):
    """The key of the narrowest `container:`-allowed item of `file` holding
    `line`, or None."""
    holders = [s for s in container_sites if s[0] == file and s[1] <= line <= s[2]]
    return min(holders, key=lambda s: s[2] - s[1])[3] if holders else None


census, text_counted = {}, {}
if diagnostics:
    for f, _, _, key, _, _ in container_sites:
        census[(f, key)] = 0
    spans_of = {}
    for f, line, column in container_spans:
        spans_of.setdefault(f, set()).add((line, column))
    for f in sorted({site[0] for site in container_sites}):
        gate_os = host_gated(f)
        if gate_os and gate_os != HOST_OS:
            text_counted[f] = gate_os
            spans_of[f] = {(line, column) for line, column, _, _ in container_names(production_lines(f))}
    for f, spans in spans_of.items():
        for line, _ in spans:
            key = holder(f, line)
            if key is not None:
                census[(f, key)] += 1
    # The backstop inside an exempt item of a compiled file: its text names
    # no more containers than its compiled spans, so a field under a feature
    # neither build enables is not hidden by the row.
    for f in sorted({site[0] for site in container_sites} - set(text_counted)):
        written = {}
        for line, _, _, _ in container_names(production_lines(f)):
            key = holder(f, line)
            if key is not None:
                written[key] = written.get(key, 0) + 1
        for key, n in sorted(written.items()):
            if n > census[(f, key)]:
                errors.append(f"{f}: `{key}` names {n} container(s) in its text, {census[(f, key)]} in "
                              "the compiled spans — one neither build compiles is still a container, and a "
                              "container added to an exempt item is red: use a capped type")
TABLE_HEADER = """\
# ADR-0163 D2: the cell-crate items that still name a std container clippy.toml bans, each under
# a `container: <record>` allow. Generated whole, header included, by `INF_CONTAINER_CENSUS=1
# scripts/check-lint-scopes.sh >table.new`, then `mv table.new` over this file (the census reads
# each expiry here, so never redirect onto it). A merge conflict, a renamed or split item and a
# lowered count are resolved by regenerating. `count`: the distinct spans the allow covers.
# `expiry`, the one hand edit, only moves earlier, or later up to its record's date on the
# gate's CONTAINER_EXPIRY_MOVES line, or on its CONTAINER_EXPIRY_MOVES_2 line where the record
# has one; the census carries it by (file, item), else from the file and record's earliest
# date. Per file and record the counts only shrink against the approved copies, and their sum
# is CONTAINER_EXEMPTIONS_MAX exactly."""
if CENSUS:
    if not diagnostics:
        print("LINT-SCOPES SCOPE ERROR: the container census needs the ratchet's passes")
        sys.exit(1)
    working = {}
    if Path(CONTAINERS).is_file():
        if not Path(CONTAINERS).read_text().strip():
            print(f"LINT-SCOPES SCOPE ERROR: {CONTAINERS} is empty — write the census to another file "
                  "and move it over the table: the census reads each expiry from it")
            sys.exit(1)
        working = container_rows(Path(CONTAINERS).read_text(), CONTAINERS)
    earliest = {}
    for (f, _), (_, record, due) in working.items():
        earliest[(f, record)] = min(due, earliest.get((f, record), due))
    record_of = {(s[0], s[3]): s[4] for s in container_sites}
    rows = []
    for (f, key), n in sorted(census.items()):
        record = record_of[(f, key)]
        if record == BACKING:
            continue
        kept = working.get((f, key))
        due = kept[2] if kept and kept[1] == record else earliest.get((f, record))
        rows.append((f, key, n, record, due.isoformat() if due else "undated"))
    legend = " · ".join(f"{letter} {holds}" for letter, holds in RECORDS.items())
    print(TABLE_HEADER, file=TABLE_OUT)
    for line in textwrap.wrap(f"Records (ADR-0163 D3): {legend}.", width=96):
        print(f"# {line}", file=TABLE_OUT)
    print("# file\titem\tcount\trecord\texpiry", file=TABLE_OUT)
    for row in rows:
        print("\t".join(str(col) for col in row), file=TABLE_OUT)
    gated = "".join(f"; {f} counted from its text (compiled only on {os_name})"
                    for f, os_name in sorted(text_counted.items()))
    print(f"# container census: {len(rows)} rows, sum {sum(r[2] for r in rows)} "
          f"(CONTAINER_EXEMPTIONS_MAX = {CONTAINER_MAX}){gated}")
    sys.exit(0)

# ---- ADR-0163 D2's backstop, read from the text and so the same on every
# host: a banned name in cell production code (test modules stripped) outside
# every `container:` allow is red, whether or not either build compiles it.
# A line the audit above already reports is not reported twice.
backstop_files = 0
for f, production in sorted(production_of.items()):
    backstop_files += 1
    for line, _, name, path in container_names(production):
        if (f, line) not in unallowed and holder(f, line) is None:
            errors.append(f"{f}:{line}: `{name}` names {path} outside every `container:` allow (read from "
                          f"the text, whatever the host compiles) — {CONTAINER_REASON[path]}")

# ---- D1: the frozen exemption table
if not Path(EXEMPTIONS).is_file():
    print(f"LINT-SCOPES SCOPE ERROR: {EXEMPTIONS} is missing")
    sys.exit(1)
table = rows_of(Path(EXEMPTIONS).read_text(), EXEMPTIONS)
if len(table) != len(set(table)):
    errors.append(f"{EXEMPTIONS}: a row is listed twice")
if len(table) > MAX:
    errors.append(f"{EXEMPTIONS}: {len(table)} rows, the frozen maximum is {MAX}")
for row in sorted(set(table)):
    count = exempt_sites.count(row)
    if count == 0:
        errors.append(f"{EXEMPTIONS}: row {row[0]} {row[1]} has no `ADR-0143:` allow — delete it")
    elif count > 1:
        errors.append(f"{row[0]}: {count} `ADR-0143:` allows for the one row of fn {row[1]}")
for site in sorted(set(exempt_sites)):
    if site not in table:
        errors.append(f"{site[0]}: `ADR-0143:` allow on fn {site[1]} has no row — new exemptions are closed")

# approved copies: the table only shrinks (a renamed file keeps its row)
notes = []
if git("rev-parse", "--git-dir").returncode != 0:
    print("LINT-SCOPES SCOPE ERROR: not a git repository — the approved copies cannot be read")
    sys.exit(1)
intro = git("log", "--diff-filter=A", "--format=%H", "--", EXEMPTIONS).stdout.split()
copies = [("HEAD", "HEAD"), ("base tip", BASE_REF)] + ([("introducing commit", intro[-1])] if intro else [])
for label, ref in copies:
    if git("rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}").returncode != 0:
        if label == "base tip":
            errors.append(f"SCOPE: base ref `{ref}` does not resolve (fetch it; CI needs fetch-depth: 0)")
        continue
    shown = git("show", f"{ref}:{EXEMPTIONS}")
    if shown.returncode != 0:
        if git("cat-file", "-e", f"{ref}:{SELF}").returncode == 0:
            errors.append(f"{label} ({ref}) has the gate and no {EXEMPTIONS} — a deleted table is not a bootstrap")
        else:
            notes.append(f"{label} predates the gate (bootstrap)")
        continue
    renames = {}
    diff = git("diff", "--name-status", "-M", ref, "--").stdout
    for line in diff.split("\n"):
        cols = line.split("\t")
        if len(cols) == 3 and cols[0].startswith("R"):
            renames[cols[2]] = cols[1]
    approved = set(rows_of(shown.stdout, f"{label}:{EXEMPTIONS}"))
    for row in table:
        was = (renames.get(row[0], row[0]), row[1], row[2])
        if row not in approved and was not in approved:
            errors.append(f"{EXEMPTIONS}: row {row[0]} {row[1]} is not in the {label}'s table — the table only shrinks (a renamed file keeps its row once the rename is staged)")

if not Path(CONTAINERS).is_file():
    print(f"LINT-SCOPES SCOPE ERROR: {CONTAINERS} is missing")
    sys.exit(1)
crows = container_rows(Path(CONTAINERS).read_text(), CONTAINERS)
backing = [s for s in container_sites if s[4] == BACKING]
if len(backing) != BACKING_SITES:
    where = ", ".join(s[5] for s in backing) or "none"
    errors.append(f"{len(backing)} `container: {BACKING}` allow(s) ({where}); the gate wants exactly "
                  f"{BACKING_SITES}: the one sanctioned holder's backing (ADR-0151 D6)")
for f, _, _, key, _, site in backing:
    if key != BACKING_ITEM or not Path(f).is_relative_to(BACKING_HOME):
        errors.append(f"{site}: `container: {BACKING}` on `{key}` in {f} — the one backing is "
                      f"`{BACKING_ITEM}` under {BACKING_HOME}/ (ADR-0151 D6)")
    elif diagnostics and census.get((f, key), 0) != 1:
        errors.append(f"{site}: the backing `{key}` holds {census.get((f, key), 0)} container span(s) — "
                      "exactly one (ADR-0151 D6)")
exempt = [s for s in container_sites if s[4] != BACKING]
keys = {}
for f, _, _, key, record, site in exempt:
    if record not in RECORDS:
        errors.append(f"{site}: `container: {record}` names no site record ({' '.join(RECORDS)}) "
                      f"and is not `{BACKING}`")
    keys.setdefault((f, key), []).append(site)
for (f, key), sites in sorted(keys.items()):
    if len(sites) > 1:
        errors.append(f"{f}: {len(sites)} `container:` allows share the item key `{key}` "
                      f"({', '.join(sites)}) — the table cannot tell them apart")
orphan_rows, orphan_allows = {}, {}  # (file, record) -> row keys with no allow; allows with no row
for (f, key), (count, record, due) in sorted(crows.items()):
    sites = [s for s in exempt if (s[0], s[3]) == (f, key)]
    if not sites:
        orphan_rows.setdefault((f, record), []).append(key)
    elif sites[0][4] != record:
        errors.append(f"{sites[0][5]}: `container: {sites[0][4]}` but its row says record {record}")
    if due < today:
        errors.append(f"{CONTAINERS}: row {f} `{key}` expired on {due} — migrate its site")
    if diagnostics and sites:
        n = census.get((f, key), 0)
        if n == 0:
            errors.append(f"{sites[0][5]}: the allow on `{key}` covers no container — delete it and its row")
        elif n > count:
            errors.append(f"{f}: `{key}` holds {n} container span(s), its row says {count} — a container "
                          "added to an exempt item is red: use a capped type")
        elif n < count:
            errors.append(f"{f}: `{key}` holds {n} container span(s), its row says {count} — lower the row to {n}")
for f, _, _, key, record, site in exempt:
    if (f, key) not in crows:
        orphan_allows.setdefault((f, record), []).append((key, site))
# One row and one allow of a file and record that miss each other are an
# item whose key moved (a rename, an import joining a `use` line): say so.
for f, record in sorted(set(orphan_rows) | set(orphan_allows)):
    lost, found = orphan_rows.get((f, record), []), orphan_allows.get((f, record), [])
    if len(lost) == 1 and len(found) == 1:
        errors.append(f"{found[0][1]}: the allow on `{found[0][0]}` has no row and row {f} `{lost[0]}` "
                      f"has no allow — rename the row's item to `{found[0][0]}` (the census prints it: "
                      "INF_CONTAINER_CENSUS=1)")
        continue
    for key in lost:
        errors.append(f"{CONTAINERS}: row {f} `{key}` has no `container:` allow — delete it")
    for key, site in found:
        errors.append(f"{site}: `container: {record}` allow on `{key}` has no row in {CONTAINERS} — "
                      "new exemptions are closed")
csum =sum(count for count, _, _ in crows.values())
if csum > CONTAINER_MAX:
    errors.append(f"{CONTAINERS}: counts sum to {csum}, above CONTAINER_EXEMPTIONS_MAX = {CONTAINER_MAX}")
elif csum < CONTAINER_MAX:
    errors.append(f"{CONTAINERS}: counts sum to {csum}, below CONTAINER_EXEMPTIONS_MAX = {CONTAINER_MAX} — "
                  f"lower the maximum to {csum} in {SELF}")

# approved copies: per file and record the counts only shrink, a pair the
# copy lacks is red, a date only moves earlier or later up to its record's
# date on the CONTAINER_EXPIRY_MOVES_2 line where it has one, else on the
# CONTAINER_EXPIRY_MOVES line (ADR-0201 D1), the maximum only falls. A
# copy whose gate has no CONTAINER_EXEMPTIONS_MAX predates the container gate
# (bootstrap); one whose gate has it and no table is red.
cintro = git("log", "--diff-filter=A", "--format=%H", "--", CONTAINERS).stdout.split()
ccopies = [("HEAD", "HEAD"), ("base tip", BASE_REF)] + ([("introducing commit", cintro[-1])] if cintro else [])
csums = {}
for (f, _), (count, record, _) in crows.items():
    csums[(f, record)] = csums.get((f, record), 0) + count
for label, ref in ccopies:
    if git("rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}").returncode != 0:
        continue  # an unresolvable base tip is already a scope error above
    gate = git("show", f"{ref}:{SELF}")
    copy_max = GATE_MAX.search(gate.stdout) if gate.returncode == 0 else None
    if not copy_max:
        notes.append(f"{label} predates the container gate (bootstrap)")
        continue
    if CONTAINER_MAX > int(copy_max.group(1)):
        errors.append(f"CONTAINER_EXEMPTIONS_MAX = {CONTAINER_MAX} is above the {label}'s "
                      f"{copy_max.group(1)} — only a lower number may replace it")
    shown = git("show", f"{ref}:{CONTAINERS}")
    if shown.returncode != 0:
        errors.append(f"{label} ({ref}) has the container gate and no {CONTAINERS} — a deleted table "
                      "is not a bootstrap")
        continue
    approved = container_rows(shown.stdout, f"{label}:{CONTAINERS}")
    renames = {}
    for line in git("diff", "--name-status", "-M", ref, "--").stdout.split("\n"):
        cols = line.split("\t")
        if len(cols) == 3 and cols[0].startswith("R"):
            renames[cols[2]] = cols[1]
    approved_sums, approved_dates = {}, {}
    for (f, key), (count, record, due) in approved.items():
        approved_sums[(f, record)] = approved_sums.get((f, record), 0) + count
        approved_dates[(f, key, record)] = due
        approved_dates[(f, "", record)] = max(due, approved_dates.get((f, "", record), due))
    for (f, record), n in sorted(csums.items()):
        was = approved_sums.get((renames.get(f, f), record))
        if was is None:
            errors.append(f"{CONTAINERS}: {f} has record {record} rows and the {label}'s table has none — "
                          "an exemption never moves to a new file or record (a renamed file keeps its "
                          "rows once the rename is staged: `git add -A`)")
        elif n > was:
            errors.append(f"{CONTAINERS}: {f} record {record} counts sum to {n}, above the {label}'s {was} — "
                          "the table only shrinks")
    for (f, key), (_, record, due) in sorted(crows.items()):
        old = renames.get(f, f)
        was = approved_dates.get((old, key, record), approved_dates.get((old, "", record)))
        # The ceiling is the record's second-line date where it has one, else
        # its first-line date, and the red names the line it read.
        onto_line = SECOND_MOVES if record in MOVES_2 else FIRST_MOVES
        onto = MOVES_2.get(record, MOVES.get(record))
        if was is not None and due > was and (onto is None or due > onto):
            errors.append(f"{CONTAINERS}: row {f} `{key}` expiry {due} is later than the {label}'s {was} — "
                          "a date only moves earlier"
                          + (f", or up to {record}'s {onto} ({onto_line}, ADR-0201 D1)"
                             if onto else
                             f"; record {record} has no CONTAINER_EXPIRY_MOVES date — a record "
                             "joins the line only by the ADR that changes this rule (ADR-0201 D1)"))

# ADR-0201 D1: each move line's own ratchet, against HEAD, the base tip and
# the commit that introduced the line, the oldest that `git log -S'<name>="'`
# lists for the gate (the table's introducing commit predates both lines). A
# copy's line date only moves earlier, and a record the copy's line lacks is
# red, so each line only loses records or moves earlier, forever: a record
# joins a line only by the ADR that changes this rule. A copy with no line is
# a bootstrap, disclosed on the OK line.
def line_ratchet(name, moves, intro):
    copies = [("HEAD", "HEAD"), ("base tip", BASE_REF)] + ([("line's introducing commit", intro[-1])] if intro else [])
    for label, ref in copies:
        if git("rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}").returncode != 0:
            continue  # an unresolvable base tip is already a scope error above
        gate = git("show", f"{ref}:{SELF}")
        copy_moves = moves_in(gate.stdout, f"{label} ({ref})", name) if gate.returncode == 0 else None
        if copy_moves is None:
            notes.append(f"{label} spells no {name} (bootstrap)")
            continue
        for record, due in sorted(moves.items()):
            if record not in copy_moves:
                errors.append(f"{name}: {record}={due} is absent from the {label}'s line — "
                              "a record joins the line only by the ADR that changes this rule (ADR-0201 D1)")
            elif due > copy_moves[record]:
                errors.append(f"{name}: {record}={due} is later than the {label}'s "
                              f"{copy_moves[record]} — a move date only moves earlier (ADR-0201 D1)")


lintro = git("log", "-S", 'CONTAINER_EXPIRY_MOVES="', "--format=%H", "--", SELF).stdout.split()
line_ratchet(FIRST_MOVES, MOVES, lintro)
lintro_2 = git("log", "-S", 'CONTAINER_EXPIRY_MOVES_2="', "--format=%H", "--", SELF).stdout.split()
line_ratchet(SECOND_MOVES, MOVES_2, lintro_2)

if errors:
    for e in errors:
        print(f"LINT-SCOPES violation: {e}")
    print(f"lint-scopes FAILED: {len(errors)} violation(s)")
    sys.exit(1)
scope = f"{roots} crate roots under the wildcard deny, {len(PRINT_EXEMPT)}/{PRINT_EXEMPT_MAX} crates exempt from the print deny ({', '.join(PRINT_EXEMPT)}), {files} files audited, {len(oks)} reasoned allow(s), {len(table)}/{MAX} ADR-0143 exemptions, {len(targets)} fuzz targets scoped, {len(scopes_tbl.scopes)} scope(s): {denied_n} (scope, family) denied, {ratchet_n} ratcheted, {len(lossy_sites)} Lossy payload(s), {len(wrap_sites)} WrapWithProof site(s), {len(reservation_types)} reservation type(s) under the await ban"
scope += (f"; container exemptions: {len(crows)} row(s), counts {csum}/{CONTAINER_MAX}, "
          f"{len(backing)}/{BACKING_SITES} capped-backing, "
          + ("counts judged against the census" if diagnostics else "counts judged in the ratchet's API pass")
          + f", {backstop_files} cell file(s) read as text for a banned name outside an allow"
          + f"; {JUDGED}; expiry moves " + (", ".join(f"{r}={d}" for r, d in sorted(MOVES.items())) or "none")
          + "; second move " + (", ".join(f"{r}={d}" for r, d in sorted(MOVES_2.items())) or "none"))
scope += "".join(f"; {f} counted from its text (compiled only on {os_name})" for f, os_name in sorted(text_counted.items()))
if test_module_files:
    scope += ("; out-of-line test module file(s) outside the API audit and the backstop: "
              + ", ".join(sorted(test_module_files)))
if notes:
    scope += "; " + "; ".join(notes)
print(f"lint-scopes OK: {scope}")
for ok in oks:
    print(f"    allow: {ok}")
for lossy in lossy_sites:
    print(f"    lossy: {lossy}")
for wrap in wrap_sites:
    print(f"    wrap: {wrap}")
PY

if [ "${INF_LINT_RULES:-0}" = 1 ] || [ -n "${INF_LINT_API_DIAGNOSTICS:-}" ]; then
    exit 0
fi

# ---- the probe: every planted line draws its lint, by name, on its line
# (ADR-0144 D2/D5: a plant that fails to build for another reason is red).
PROBE_SRC="${INF_LINT_PROBE_SRC:-$SCRIPT_DIR/lint-scope-probe}"
if [ -n "${INF_CHECK_ROOT:-}" ] && [ "${INF_LINT_PROBE:-off}" = off ]; then
    exit 0
fi
if [ ! -f "$PROBE_SRC/src/lib.rs" ]; then
    echo "LINT-SCOPES SCOPE ERROR: probe crate missing at $PROBE_SRC"
    exit 1
fi
WS_ROOT=$(cd "$SCRIPT_DIR/.." && pwd)
mkdir -p "$WS_ROOT/target"
pwork=$(mktemp -d "$WS_ROOT/target/lint-scope-probe.XXXXXX")
[ -n "$pwork" ] && [ -d "$pwork" ] || { echo "LINT-SCOPES SCOPE ERROR: mktemp failed"; exit 2; }
trap '[ -n "$pwork" ] && [ -d "$pwork" ] && rm -rf "$pwork"' EXIT
source_copy "$PROBE_SRC" "$pwork/probe" || {
    echo "LINT-SCOPES SCOPE ERROR: the probe crate at $PROBE_SRC was not copied (scripts/source-files.sh, above)"
    exit 2
}
# The await and discard plants hold the engine's own slot types, the listing
# plants call its whole listings (ADR-0202 D7), the manifest plants its writes
# of a MANIFEST (ADR-0221 D5), the add plant makes a root's add with no receipt
# (ADR-0225 D5), the meter plants start its entry meter
# (ADR-0217 D6) and the hold plants make a data directory's hold (ADR-0222 D3):
# the copy depends on crates/inf-foundation, crates/inf-log, crates/inf-doc and
# crates/inf-runtime by the workspace's absolute path.
for crate in inf-foundation inf-log inf-doc inf-runtime; do
    [ -f "$WS_ROOT/crates/$crate/Cargo.toml" ] ||
        { echo "LINT-SCOPES SCOPE ERROR: $WS_ROOT/crates/$crate is missing; the probe's plants need it"; exit 1; }
    sed -i.bak "s|path = \"../../crates/$crate\"|path = \"$WS_ROOT/crates/$crate\"|" "$pwork/probe/Cargo.toml"
    rm -f "$pwork/probe/Cargo.toml.bak"
    grep -q "path = \"$WS_ROOT/crates/$crate\"" "$pwork/probe/Cargo.toml" ||
        { echo "LINT-SCOPES SCOPE ERROR: the probe's $crate dependency was not rewritten to $WS_ROOT"; exit 1; }
done
# Fixture mutations may supply their own config; both judges read the exact
# config Clippy uses. The shipped probe inherits the production config.
if [ ! -f "$pwork/probe/clippy.toml" ]; then
    cp "$WS_ROOT/clippy.toml" "$pwork/probe/clippy.toml"
fi
pin=$(python3 -B - "$WS_ROOT/rust-toolchain.toml" <<'PY'
import re, sys, tomllib
pin = tomllib.loads(open(sys.argv[1]).read())["toolchain"]["channel"]
if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", pin):
    sys.exit("LINT-SCOPES SCOPE ERROR: filesystem probes need a pinned stable compiler")
print(pin)
PY
)
# ADR-0106 D18: the probe compiles for an explicit target, so the
# architecture the judge discloses is the one Clippy resolved against.
probe_target "$pin" || { echo "LINT-SCOPES SCOPE ERROR: the probe's target architecture is unknown"; exit 1; }
# The probe builds cold, in a directory no earlier run wrote (ADR-0204 D4): exit
# 2 is that check's refusal with nothing run, a scope error; any other status is
# clippy's, which the judge reads.
# shellcheck source=target-root.sh
. "$SCRIPT_DIR/target-root.sh"
probe_status=0
(cd "$pwork/probe" && target_root_cargo_fresh "$pwork/target" env -u CLIPPY_CONF_DIR -u RUSTC_BOOTSTRAP cargo +"$pin" clippy --quiet --target "$PROBE_TARGET" \
    --message-format=json >"$pwork/diag.json" 2>"$pwork/stderr") || probe_status=$?
[ "$probe_status" -ne 2 ] || { echo "LINT-SCOPES SCOPE ERROR: the probe did not run:"; sed 's/^/    | /' "$pwork/stderr"; exit 1; }
# The unresolved entries probe-target.sh defers to their own leg; the judge
# fails every other one.
foreign=
while IFS= read -r row; do
    entry=${row#\`}
    entry=${entry%%\`*}
    if probe_foreign "$entry"; then foreign="$foreign $entry"; fi
done < <(grep -o '`[^`]*` does not refer to a reachable' "$pwork/diag.json" | sort -u)
unstable_exit=0
env -u RUSTC_BOOTSTRAP rustc +"$pin" --edition=2021 --crate-type=lib --emit=metadata \
    --error-format=json --out-dir "$pwork" "$pwork/probe/unstable/set_times.rs" \
    >"$pwork/unstable.stdout" 2>"$pwork/unstable.json" || unstable_exit=$?
python3 -B "$SCRIPT_DIR/lint-scope-probe/judge.py" "$pwork/probe/src/lib.rs" \
    "$pwork/diag.json" "$pwork/probe/clippy.toml" "$pwork/unstable.json" "$unstable_exit" "$PROBE_ARCH" "${foreign# }"
