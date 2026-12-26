"""The command-predicate ratchet's reader (scripts/check-command-predicates.sh holds the rule).

Run by the shell gate alone, in the tree it checks, with INF_SCRIPT_DIR, INF_MODE (check,
inventory or census), INF_CENSUS_FILE and INF_BASE_REF set. A Rust file is read in two layers:
comments and literal contents masked (a literal is `@S<n>@`, a character `@C@`, line breaks
kept), so braces, keywords and paths are read from code alone; and the literal list, which S4
and S5 read. Items (`mod`, `impl`, `trait`, `fn`, `const`, `static`) are found by brace
matching on the masked text, and a site belongs to the innermost one.

The shapes it counts, and what a text scan cannot see (held by review, L13's last rung), are
the shell gate's header, stated there alone.
"""

import os
import re
import subprocess
import sys
from collections import Counter, defaultdict

sys.path.insert(0, os.environ["INF_SCRIPT_DIR"])
from source_files import WalkError, git_listing, source_files  # noqa: E402

SELF = "scripts/check-command-predicates.sh"
BASELINE = "docs/command-predicates.tsv"
MODE, BASE_REF = os.environ["INF_MODE"], os.environ["INF_BASE_REF"]
SCOPE_DIRS = ("crates", "bins", "tests")
MUST_SCAN = ("bins/inf-sim/src/harness.rs", "tests/compat/tests/node_twin.rs")
PLANE = "crates/inf-server/src/plane/"
S4_MUST = (PLANE + "dispatch.rs", PLANE + "scatter.rs")
# Required in S4's set once they exist: the guard halves and the table lane.
S4_ONCE_BUILT = (PLANE + "guards.rs", PLANE + "table_lane.rs")
REGISTRY = "crates/inf-wire/src/command.rs"
TABLE_FILE = "crates/inf-wire/src/command/table.rs"
TABLE_DIR = "crates/inf-wire/src/command/"
FUZZ_TARGET = "crates/inf-server/fuzz/fuzz_targets/command_resolve.rs"
LEGACY_TYPES = ("CommandId", "CommandMeta")
TABLE_TYPES = ("TableId", "SubId", "Resolved", "Form", "Forms", "SubRow", "Listed", "CommandRow")
ID_ENUMS = {"CommandId": "legacy", "TableId": "table", "SubId": "table", "Forms": "table"}
# S9 counts every path of these, wherever it stands: a list, a tuple, `.eq`, `.contains`, an
# index. A `use` that renames one of ID_ENUMS or imports its variants, a `type` alias of one, and
# `Self::` inside an `impl` of one are refused: each hides the paths every shape reads.
PATH_ENUMS = ("CommandId", "TableId", "SubId")
# The table's row literals: in the table's file, a `static` or `const` item of these types.
ROW_LITERAL_TYPES = ("CommandRow", "SubRow", "Form", "Forms")
# The table's admitted matches (ADR-0143 A1.4, A2.3): (file, function, enum), each exactly one
# `match` on that enum, no wildcard arm. The lanes' matches on SubId join as they land: the
# table lane's handlers (ADR-0143 D4).
ADMITTED = (
    (TABLE_FILE, "resolve", "Forms"),
    (TABLE_FILE, "rows", "Forms"),
    (TABLE_FILE, "Forms::check", "Forms"),
    (TABLE_FILE, "check_rows", "Forms"),
    # check_rows's slot of a form: the enum refuses `as` casts, so its slot is a match, private.
    (TABLE_FILE, "SubId::slot", "SubId"),
    (PLANE + "table_lane.rs", "run", "SubId"),
)
# The sites a marker may sit on beside a baselined legacy site (ADR-0143 A1.4): the entry
# points that resolve a table name, and the oracles that judge `resolve` or name a registry row.
# Each is (file, function, shape, call or None, what it is) and admits exactly one site of its
# shape there, uncounted; any other marked site is red.
ENTRY_POINTS = (
    ("crates/inf-server/src/plane.rs", "ServerPlane::table_command", "S6", "resolve_name",
     "the fork, the inline lane's miss arm"),
    (PLANE + "dispatch.rs", "dispatch_one", "S6", "resolve_name", "the fork, the pump's miss arm"),
    (PLANE + "guards.rs", "admit", "S6", "resolve", "the table lane's entry"),
    (TABLE_DIR + "table_tests.rs", "Case::judge", "S6", "resolve",
     "P1 judges resolve against its literal model"),
    (TABLE_DIR + "table_tests.rs", "the_index_agrees_with_case_insensitive_equality", "S6",
     "resolve_name", "the name index judged against the shipped rows"),
    (FUZZ_TARGET, "<module>", "S6", "resolve", "the fuzz target drives resolve against its model"),
    (FUZZ_TARGET, "<module>", "S6", "resolve_name",
     "the name index fuzzed against the shipped rows"),
    (PLANE + "guard_parity_tests.rs", "halves", "S6", "resolve",
     "P2 resolves a program's argv as its owner would"),
    (PLANE + "guard_parity_tests.rs", "the_guard_halves_answer_as_the_old_lanes", "S5", None,
     "P2 finds the row of the GET its L4 lane parks behind"),
)
# The census (ADR-0143 D8, A1.4): the lists the ADR names, each
# a function or item of the baseline.
KNOWN = (
    ("crates/inf-server/src/plane/dispatch.rs", "is_scatter"),
    ("crates/inf-server/src/plane/dispatch.rs", "is_conn_state"),
    ("crates/inf-server/src/plane/dispatch.rs", "is_ns_ddl_sub"),
    ("crates/inf-server/src/plane/dispatch.rs", "dispatch_one_fast"),
    ("crates/inf-server/src/plane/dispatch.rs", "dispatch_one"),
    ("crates/inf-server/src/plane/scatter.rs", "keyspace_level"),
    ("crates/inf-server/src/plane/scatter.rs", "stages_despite_error"),
    ("crates/inf-server/src/exec.rs", "unavailable_default_allows"),
    ("crates/inf-server/src/pubsub.rs", "allowed_in_subscriber_mode"),
    ("crates/inf-server/src/pubsub.rs", "is_plane_pubsub"),
    ("crates/inf-server/src/pubsub.rs", "const SUBSCRIBE_FAMILY"),
    ("crates/inf-server/src/json.rs", "is_json_write"),
    ("crates/inf-server/src/json.rs", "static JSON_REPLY_SHAPES"),
    ("crates/inf-wire/src/command.rs", "keyspace_scope"),
    ("crates/inf-wire/src/command.rs", "key_spec"),
    ("tests/compat/src/matrixgen.rs", "static DECLARED"),
    ("crates/inf-server/src/plane/fabric.rs", "parse_stageable"),
    ("crates/inf-server/src/plane/fabric.rs", "handle_apply"),
    ("crates/inf-server/src/plane/shared.rs", "Shared::estimate_effect_bytes"),
    ("crates/inf-server/src/plane/shared.rs", "Shared::json_mutation_path"),
    ("bins/inf-sim/src/harness.rs", "is_scatter_class"),
    ("tests/compat/tests/node_twin.rs", "twin_check"),
)
# The table's ids as test data, per (file, function or item): fixture rows and the literal
# models that judge `resolve`. A count is exact; any other table id path is red.
TABLE_DATA = {
    ("crates/inf-server/fuzz/fuzz_targets/command_resolve.rs", "<module>"): 1,
    ("crates/inf-server/fuzz/fuzz_targets/command_resolve.rs", "const INDEX_MODEL"): 4,
    ("crates/inf-server/fuzz/fuzz_targets/command_resolve.rs", "const QL"): 1,
    ("crates/inf-server/fuzz/fuzz_targets/command_resolve.rs", "const QUERY_MODEL"): 2,
    ("crates/inf-server/fuzz/fuzz_targets/command_resolve.rs", "row"): 1,
    ("crates/inf-server/fuzz/fuzz_targets/command_resolve.rs", "static INDEX_SUBS"): 4,
    ("crates/inf-server/fuzz/fuzz_targets/command_resolve.rs", "static MODEL"): 4,
    ("crates/inf-server/fuzz/fuzz_targets/command_resolve.rs", "static QUERY_SUBS"): 2,
    ("crates/inf-server/src/plane/guard_parity_tests.rs", "table_rows"): 2,
    ("crates/inf-server/src/plane/table_lane_tests.rs", "static FIXTURES"): 7,
    ("crates/inf-server/src/plane/table_lane_tests.rs", "static IDX_SUBS"): 2,
    ("crates/inf-wire/src/command/table_tests.rs", "const EXACT_MODEL"): 1,
    ("crates/inf-wire/src/command/table_tests.rs", "const FEW_MODEL"): 2,
    ("crates/inf-wire/src/command/table_tests.rs", "const FULL_MODEL"): 16,
    ("crates/inf-wire/src/command/table_tests.rs", "const QUERY_MODEL"): 2,
    ("crates/inf-wire/src/command/table_tests.rs", "model_row"): 1,
    ("crates/inf-wire/src/command/table_tests.rs", "row"): 1,
    ("crates/inf-wire/src/command/table_tests.rs", "static EXACT"): 1,
    ("crates/inf-wire/src/command/table_tests.rs", "static FEW"): 2,
    ("crates/inf-wire/src/command/table_tests.rs", "static FIXTURES"): 9,
    ("crates/inf-wire/src/command/table_tests.rs", "static FULL"): 16,
    ("crates/inf-wire/src/command/table_tests.rs", "static QUERY"): 2,
    ("crates/inf-wire/src/command/table_tests.rs", "static SHIPPED_QL"): 2,
}
# The one function that reads a form's slot (`SubId::slot`, private to the table's module):
# check_rows's mark. A read anywhere else is a number a list can be keyed by.
SLOT_READER = (TABLE_FILE, "mark")
# A catch-all arm: `_`, or a lone binding (`other`, `ref x`, `x @ _`), a guard or not. Clippy's
# wildcard_enum_match_arm skips a `#[doc(hidden)]` variant, so a binding that catches only the
# uninhabited one builds until a form is added; the gate refuses it in an admitted match first.
CATCH_ALL = re.compile(r"\s*\|?\s*(?:_|(?:ref\s+)?(?:mut\s+)?(?!(?:true|false)\b)[a-z_]\w*"
                       r"(?:\s*@\s*_)?)\s*(?:if\b.*)?", re.S)


def unattributed(pattern):
    """An arm's pattern without its leading outer attributes (`#[cfg(…)] _`), which CATCH_ALL
    reads past: an attribute keeps a catch-all a catch-all."""
    while True:
        m = re.match(r"\s*#\s*\[", pattern)
        if not m:
            return pattern
        depth, i = 1, m.end()
        while depth and i < len(pattern):
            depth += (pattern[i] == "[") - (pattern[i] == "]")
            i += 1
        pattern = pattern[i:]
# S9's detail for an `as` cast of a binding typed `CommandId`, counted as a path of its function.
CAST = "a cast of a binding typed CommandId"
# A binding typed `CommandId` (`id: CommandId`, `id: &mut inf_wire::CommandId`), not a path.
TYPED_ID = r"(?<![\w:])(\w+)\s*:\s*&?\s*(?:mut\s+)?(?:\w+\s*::\s*)*CommandId\b(?!\s*::)"
SHAPES = ("S1", "S2", "S3", "S4", "S5", "S6", "S7", "S8", "S9")
# S9 counts a function's paths only where no row of these counts them already.
PATH_COUNTED = ("S1", "S2", "S3", "S7")
CALL_SHAPES = ("S4", "S5", "S6")
MARKER = re.compile(r"command-predicate-allow:(.*)$")
errors, notes = [], []


def scope_error(msg):
    print(f"COMMAND-PREDICATES SCOPE ERROR: {msg}")
    sys.exit(2)


def git(*args):
    return subprocess.run(["git", *args], capture_output=True, text=True)


# ---- the lexer ------------------------------------------------------------------------------

TOKEN = re.compile(r"""
    (?P<lc>//[^\n]*)
  | (?P<bc>/\*)
  | (?P<raw>\bb?r(?P<hashes>\#*)")
  | (?P<str>\bb?"(?:\\.|[^"\\])*"|(?<![\w])"(?:\\.|[^"\\])*")
  | (?P<chr>\bb?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]{1,6}\}|.)|[^'\\\n])'
            |(?<![\w])'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]{1,6}\}|.)|[^'\\\n])')
""", re.X | re.S)


def lex(text):
    """(masked text, literals): each literal (is_bytes, value) at index n is `@S<n>@`."""
    out, lits, pos = [], [], 0
    while True:
        m = TOKEN.search(text, pos)
        if not m:
            out.append(text[pos:])
            break
        out.append(text[pos:m.start()])
        if m.group("lc") is not None:
            end = m.end()
            out.append(" " * (end - m.start()))
        elif m.group("bc") is not None:
            depth, i = 1, m.end()
            while depth and i < len(text):
                if text.startswith("/*", i):
                    depth, i = depth + 1, i + 2
                elif text.startswith("*/", i):
                    depth, i = depth - 1, i + 2
                else:
                    i += 1
            end = i
            out.append(re.sub(r"[^\n]", " ", text[m.start():end]))
        elif m.group("raw") is not None:
            close = '"' + m.group("hashes")
            j = text.find(close, m.end())
            end = len(text) if j < 0 else j + len(close)
            body = text[m.end():end - len(close)]
            lits.append((m.group("raw").startswith("b"), body))
            out.append(f"@S{len(lits) - 1}@" + "\n" * body.count("\n"))
        elif m.group("str") is not None:
            end = m.end()
            lit = m.group("str")
            is_bytes = lit.startswith("b")
            body = lit[2:-1] if is_bytes else lit[1:-1]
            lits.append((is_bytes, body))
            out.append(f"@S{len(lits) - 1}@" + "\n" * body.count("\n"))
        else:
            end = m.end()
            out.append("@C@")
        pos = end
    return "".join(out), lits


def pairs(masked):
    """Each opening bracket's position mapped to its closing one's, for (), [] and {}."""
    close_of, stack = {}, []
    for m in re.finditer(r"[(){}\[\]]", masked):
        ch = m.group()
        if ch in "({[":
            stack.append(m.start())
        elif stack:
            close_of[stack.pop()] = m.start()
    return close_of


# ---- items ----------------------------------------------------------------------------------

ITEM = re.compile(r"\b(?:(mod)\s+(\w+)\s*\{|(impl)\b|(trait)\s+(\w+)|(fn)\s+(\w+)"
                  r"|(const|static)\s+(?:mut\s+)?([A-Z_][A-Z0-9_]*)\s*:)")


def first_of(masked, pos, chars):
    """The first of `chars` at bracket depth 0 from `pos` on, and its position."""
    depth = 0
    for i in range(pos, len(masked)):
        ch = masked[i]
        if ch in chars and depth == 0:
            return ch, i
        if ch in "([":
            depth += 1
        elif ch in ")]":
            depth -= 1
        elif ch == "{" and "{" not in chars:
            depth += 1
        elif ch == "}" and "{" not in chars:
            depth -= 1
    return None, len(masked)


# An `impl` after one of these is `impl Trait` in a type, the head of no block.
IN_TYPE = re.compile(r"(?:[:&<=]|->|\bmut|'\w+)\s*$")


def body_of(masked, close_of, pos):
    """Where the body of the head at `pos` opens, None at a `;`: the first `{` that is no const
    argument's (`Tr<{ 3 }>`)."""
    ch, at = first_of(masked, pos, "{;")
    while ch == "{":
        angles = re.sub(r"[-=]>|<<", "", masked[pos:at])
        if angles.count("<") <= angles.count(">"):
            return at
        ch, at = first_of(masked, close_of.get(at, len(masked) - 1) + 1, "{;")
    return None


def impl_self(header):
    """An impl header's self type: its last path segment, with no reference, lifetime, `mut`,
    parenthesis, generics or `where` clause."""
    head = re.sub(r"^impl\s*(<[^{]*?>)?\s*", "", header.strip())
    head = re.split(r"\bwhere\b", head)[0]
    if re.search(r"\sfor\s", " " + head):
        head = re.split(r"\sfor\s", " " + head)[-1]
    head = re.sub(r"<.*", "", head, flags=re.S)
    head = re.sub(r"^(?:[&(\s]|'\w+|mut\b)*", "", head)
    return head.split("::")[-1].strip(") \n") or "?"


def items(masked, close_of):
    """[(begin, end, kind, name, signature)] of every scope a site can sit in."""
    found = []
    for m in ITEM.finditer(masked):
        if m.group(1):
            brace = m.end() - 1
            found.append((brace, close_of.get(brace, len(masked)), "mod", m.group(2), ""))
        elif m.group(8):
            _, at = first_of(masked, m.end(), ";")
            found.append((m.start(), at, m.group(8), m.group(9), ""))
        else:
            if m.group(3) and IN_TYPE.search(masked[max(0, m.start() - 64):m.start()]):
                continue
            at = body_of(masked, close_of, m.end())
            if at is None:
                continue
            end = close_of.get(at, len(masked))
            header = masked[m.start():at]
            if m.group(3):
                found.append((at, end, "impl", impl_self(header), header))
            elif m.group(4):
                found.append((at, end, "trait", m.group(5), ""))
            else:
                found.append((m.start(), end, "fn", m.group(7), header))
    return found


class Source:
    def __init__(self, path, text):
        self.path, self.raw = path, text
        self.masked, self.lits = lex(text)
        self.close_of = pairs(self.masked)
        self.items = items(self.masked, self.close_of)
        self.line_at = [0]
        for i, ch in enumerate(self.masked):
            if ch == "\n":
                self.line_at.append(i + 1)
        self.local_types = set(re.findall(r"\b(?:struct|enum|type|trait|union)\s+(\w+)",
                                          self.masked))

    def line(self, pos):
        lo, hi = 0, len(self.line_at) - 1
        while lo < hi:
            mid = (lo + hi + 1) // 2
            if self.line_at[mid] <= pos:
                lo = mid
            else:
                hi = mid - 1
        return lo + 1

    def scope(self, pos):
        """The site's key, and the innermost fn's (begin, end, signature) if one holds it."""
        holding = sorted((it for it in self.items if it[0] <= pos <= it[1]), key=lambda it: it[0])
        names, inner_fn, item = [], None, None
        for begin, end, kind, name, sig in holding:
            if kind in ("mod", "impl", "trait", "fn"):
                names.append(name)
            if kind == "fn":
                inner_fn = (begin, end, sig)
            if kind in ("const", "static"):
                item = f"{kind} {name}"
        if inner_fn is None and item is not None:
            return item, None
        return ("::".join(names) if names else "<module>"), inner_fn

    def lit(self, token):
        return self.lits[int(token[2:-1])]


# ---- what a file binds ----------------------------------------------------------------------

def table_types(src):
    """The table type names that are the table's in this file (a local type of the name wins)."""
    if src.path.startswith(TABLE_DIR):
        return set(TABLE_TYPES)
    return {t for t in TABLE_TYPES if t not in src.local_types}


PARENTS = {}


def binds(src, name, homes, depth=0):
    """Whether a free call of `name` in this file reaches the registry's function: its defining
    module and its tests, a `use` item that names it (or globs) from inf_wire, or a parent
    module that binds it under `use super::*`."""
    if src.path in homes or any(src.path.startswith(h) for h in homes if h.endswith("/")):
        return True
    for use in re.finditer(r"\buse\b[^;]*;", src.masked):
        text = use.group()
        if re.search(r"\binf_wire\s*::\s*\*", text):
            return True
        if re.search(rf"\b{name}\b", text) and re.search(r"\binf_wire\b|\bcommand\b", text):
            return True
    if depth < 4 and re.search(r"\buse\s+super\s*::\s*\*\s*;", src.masked):
        here = os.path.dirname(src.path)
        for parent in (here + ".rs", os.path.join(here, "mod.rs")):
            if parent in PARENTS:
                return binds(PARENTS[parent], name, homes, depth + 1)
    return False


# A call: the name, a turbofish or none (`resolve_name::<>(…)`), then `(`.
CALLED = r"(?:\s*::\s*<[^;{}()]*>)?\s*\("
# A path to a lookup function not called there: the function taken as a value. A macro, a path
# through the name and a `name: Type` are none; a turbofish with no call after it is one.
NOT_CALLED = rf"\b(?!{CALLED})(?!\s*(?:!|:(?!:\s*<)))"
DECLARES = re.compile(r"\b(?:fn|mod|let|mut|struct|enum|const|static|type)\s*$")
# Read at any root: an alias of inf_wire, a `crate::` re-export, any path reaches
# the fork's function by its own name, which no other function of the tree bears.
ANY_ROOT = ("resolve_name",)


def lookup_path(src, name, homes, before, after):
    """A path to `name` as this file can spell one: any root for ANY_ROOT; a name the file binds
    free or through the registry's modules; else through `inf_wire::` (`crate::` in inf-wire)."""
    if name in ANY_ROOT:
        return re.compile(rf"{before}{name}{after}")
    if binds(src, name, homes):
        return re.compile(rf"{before}(?:(?:inf_wire|crate|super|command|table)\s*::\s*)*"
                          rf"{name}{after}")
    roots = "inf_wire|crate" if src.path.startswith("crates/inf-wire/") else "inf_wire"
    return re.compile(rf"\b(?:{roots})\s*::\s*(?:command\s*::\s*)?(?:table\s*::\s*)?"
                      rf"{name}{after}")


def calls(src, name, homes):
    for m in lookup_path(src, name, homes, r"(?<![\w.])", CALLED).finditer(src.masked):
        if re.search(r"\bfn\s*$", src.masked[max(0, m.start() - 8):m.start()]):
            continue
        yield m.start()


def renames_inf_wire(text):
    """Whether a `use` item renames the crate: `inf_wire as w`, or `self as w` at the top level
    of an `inf_wire::{…}` group."""
    if re.search(r"\binf_wire\s+as\b", text):
        return True
    for m in re.finditer(r"\binf_wire\s*::\s*\{", text):
        depth, top = 1, []
        for ch in text[m.end():]:
            depth += (ch == "{") - (ch == "}")
            if not depth:
                break
            top.append(ch if depth == 1 else " ")
        if re.search(r"(?<![\w:])self\s+as\b", "".join(top)):
            return True
    return False


def references(src, name, homes):
    """Each path to `name` taken as a value (`let f = resolve_name;`, `.map(resolve)`): a call
    through it later is no call of `name`. A `use` item, a declaration of the name, a method,
    a field, a macro and a path through `name` are not such a value."""
    pattern = lookup_path(src, name, homes, r"(?<![\w.$])", NOT_CALLED)
    uses = [(m.start(), m.end()) for m in re.finditer(r"\buse\b[^;]*;", src.masked)]
    for m in pattern.finditer(src.masked):
        if DECLARES.search(src.masked[max(0, m.start() - 8):m.start()]):
            continue
        if any(b <= m.start() < e for b, e in uses):
            continue
        yield m.start()


# ---- the shapes -----------------------------------------------------------------------------

# A variant after an id enum's `::`, or a macro variable standing for one (`CommandId::$v`).
VARIANT = r"(?:[A-Z]\w*|\$\w+)"
# A macro variable, `$crate` aside: in a `use`, it can name an id enum or rename one.
MACRO_VAR = re.compile(r"\$(?!crate\b)\w+")


def enum_paths(text, enums):
    return re.findall(rf"\b({'|'.join(enums)})\s*::\s*({VARIANT})", text)


def space_of(text, tables):
    """'table' if `text` names a table enum path, else 'legacy' if a CommandId path, else None."""
    named = {e for e, _ in enum_paths(text, ID_ENUMS)}
    if named & ({"TableId", "SubId", "Forms"} & tables):
        return "table"
    if "CommandId" in named:
        return "legacy"
    return None


def arm_patterns(masked, open_brace, close_brace, close_of):
    """The patterns of a match's arms: the text before each top-level `=>`, a guard included."""
    return [masked[s:e].strip().lstrip(",").strip()
            for s, _, e in arm_spans(masked, open_brace, close_brace, close_of)]


def arm_spans(masked, open_brace, close_brace, close_of):
    """Each arm's (start, guard, arrow): its pattern is [start, guard), its guard [guard, arrow).
    A nested group is skipped whole; an arm's body ends at its comma, or after a block that no
    `else`, method call, `?` or operator continues."""
    spans, i = [], open_brace + 1
    while i < close_brace:
        start, guard = i, None
        while i < close_brace and not masked.startswith("=>", i):
            if guard is None and re.match(r"\bif\b", masked[i:i + 3]) and \
                    not re.match(r"\w", masked[i - 1]):
                guard = i
            i = close_of.get(i, close_brace) + 1 if masked[i] in "([{" else i + 1
        if i >= close_brace:
            break
        spans.append((start, i if guard is None else guard, i))
        i += 2
        while i < close_brace:
            ch = masked[i]
            if ch == ",":
                i += 1
                break
            if ch not in "([{":
                i += 1
                continue
            i = close_of.get(i, close_brace) + 1
            if ch != "{":
                continue
            k = i
            while k < close_brace and masked[k].isspace():
                k += 1
            if masked.startswith("else", k) or (k < close_brace and masked[k] in ".?+-*/%&|^<>=!"):
                continue
            i = k + 1 if masked.startswith(",", k) else k
            break
    return spans


def shapes(src, names_upper):
    """Every site in the file: (shape, space, key, line, count_paths, detail, fn_range)."""
    m_ = src.masked
    tables = table_types(src)
    gated_types = set(LEGACY_TYPES) | tables
    sites = []

    def add(shape, space, pos, detail):
        key, _ = src.scope(pos)
        sites.append((shape, space, key, src.line(pos), detail))

    # S1 and S8: signatures.
    for begin, end, kind, name, sig in src.items:
        if kind != "fn":
            continue
        params_m = re.search(r"\((.*)\)\s*(->\s*(.*))?$", sig, re.S)
        if not params_m:
            continue
        params, ret = params_m.group(1), (params_m.group(3) or "").strip()
        ret = re.split(r"\bwhere\b", ret)[0].strip()
        holder = None
        for b, e, k, n, _ in src.items:
            if k == "impl" and b <= begin <= e:
                holder = n
        named = {t for t in gated_types if re.search(rf"\b{t}\b", params)}
        if holder in gated_types and re.search(r"\bself\b", params):
            named.add(holder)
        if not named:
            continue
        space = "table" if named & tables else "legacy"
        if ret == "bool":
            add("S1", space, begin, f"fn {name}({', '.join(sorted(named))}) -> bool")
        if named & tables and re.search(r"\b(CommandId|CommandMeta)\b", ret):
            add("S8", "table", begin, f"fn {name} from a table type to {ret}")
    for m in re.finditer(r"\bimpl\b[^{;]*?\b(?:Try)?(?:From|Into)\s*<([^{;]*)>\s*for\s+([^{;]+)\{",
                         m_):
        inner, target = m.group(1), m.group(2)
        if "Into" in m.group(0).split("<")[0]:
            inner, target = target, inner
        if re.search(rf"\b({'|'.join(tables)})\b", inner) and \
                re.search(r"\b(CommandId|CommandMeta)\b", target):
            add("S8", "table", m.start(), "a conversion from a table type to a legacy one")

    # S2: matches!.
    for m in re.finditer(r"\bmatches!\s*\(", m_):
        close = src.close_of.get(m.end() - 1, len(m_))
        space = space_of(m_[m.end():close], tables)
        if space:
            add("S2", space, m.start(), "matches!")

    # S3: equality beside an id path.
    ids = "CommandId|" + "|".join(t for t in ("TableId", "SubId") if t in tables)
    for m in re.finditer(rf"(?:[=!]=\s*&?\s*\b(?:{ids})\s*::)|"
                         rf"(?:\b(?:{ids})\s*::\s*\$?\w+\s*[=!]=)", m_):
        space = "legacy" if "CommandId" in m.group() else "table"
        add("S3", space, m.start(), "equality")

    # S7: match arms, if let, while let, let … else.
    for m in re.finditer(r"\bmatch\b", m_):
        ch, at = first_of(m_, m.end(), "{;")
        if ch != "{":
            continue
        pats = arm_patterns(m_, at, src.close_of.get(at, len(m_)), src.close_of)
        space = space_of("\n".join(pats), tables)
        if space:
            enums = sorted({e for e, _ in enum_paths("\n".join(pats), ID_ENUMS)})
            wildcard = any(CATCH_ALL.fullmatch(unattributed(p)) for p in pats)
            add("S7", space, m.start(), f"match {'/'.join(enums)}" + (" _" if wildcard else ""))
    for m in re.finditer(r"\b(if|while)\s+let\b|(?<![\w.])let\b", m_):
        ch, at = first_of(m_, m.end(), "=;")
        if ch != "=" or m_.startswith("==", at) or m_.startswith("=>", at):
            continue
        if m.group(1) is None:
            _, stop = first_of(m_, at + 1, ";")
            if not re.search(r"\belse\s*\{", m_[at:stop + 1]):
                continue
            form = "let else"
        else:
            form = f"{m.group(1)} let"
        space = space_of(m_[m.end():at], tables)
        if space:
            add("S7", space, m.start(), form)

    # S4 and S5 read literals; S6 calls.
    for m in re.finditer(r"@S(\d+)@", m_):
        is_bytes, value = src.lits[int(m.group(1))]
        before = m_[max(0, m.start() - 40):m.start()]
        after = m_[m.end():m.end() + 40]
        compared = (re.search(r"[=!]=\s*&?\s*$", before)
                    or re.match(r"\s*(\[\.\.\]\s*)?[=!]=", after)
                    or re.search(r"eq_ignore_ascii_case\s*\(\s*&?\s*$", before)
                    or re.match(r"\s*(\[\.\.\]\s*)?\.\s*eq_ignore_ascii_case\s*\(", after)
                    or re.match(r"\s*(=>|\|(?!\|))", after)
                    or (re.search(r"(?<!\|)\|\s*$", before) and re.match(r"\s*if\b", after)))
        if compared and is_bytes:
            sites.append(("S4?", "legacy", *src.scope(m.start())[:1], src.line(m.start()),
                          f'b"{value[:24]}"'))
        is_name = value.upper() in names_upper
        if not is_name:
            continue
        if compared:
            add("S5", "legacy", m.start(), f'"{value}" compared')
            continue
        key, _ = src.scope(m.start())
        # A second registry: a static table's `name:` field, or a row constructor's first
        # argument (`d("GET", …)`), outside inf-wire.
        if re.search(r"(?:\bname\s*:|\w\s*\()\s*$", before) \
                and key.startswith(("static ", "const ")) \
                and not src.path.startswith("crates/inf-wire/"):
            add("S5", "legacy", m.start(), f'"{value}" in a static table')
    for m in re.finditer(r"\[", m_):
        close = src.close_of.get(m.start())
        if close is None or close - m.start() > 4000:
            continue
        body = m_[m.start() + 1:close].strip().rstrip(",")
        if not body:
            continue
        elems = [e.strip() for e in re.split(r",", body)]
        lits = [re.fullmatch(r"&?\s*@S(\d+)@(?:\s*\[\s*\.\.\s*\])?", e) for e in elems]
        if len(elems) >= 2 and all(lits) and \
                all(src.lits[int(x.group(1))][1].upper() in names_upper for x in lits):
            for x in lits:
                add("S5", "legacy", m.start(), f'"{src.lits[int(x.group(1))][1]}" in a list')
    # S9: every id path, outside the table's row literals and an admitted match (each a site of
    # its own, held by the S7 check).
    for m in re.finditer(rf"\b({'|'.join(path_enums(src, tables))})\s*::\s*({VARIANT})", m_):
        space = "legacy" if m.group(1) == "CommandId" else "table"
        if space == "table" and (row_literal(src, m.start()) or in_admitted_match(src, m.start())):
            continue
        add("S9", space, m.start(), f"{m.group(1)}::{m.group(2)}")
    # A form's slot read outside mark, and a cast of a binding typed `CommandId` (a function's or
    # a closure's parameter, a `let`, `self` in an impl of it): each the id as a number. A table
    # id's `as` cast does not build.
    if src.path.startswith(TABLE_DIR):
        for m in re.finditer(r"(?:\.|::)\s*slot\b", m_):
            if (src.path, src.scope(m.start())[0]) != SLOT_READER:
                add("S9", "table", m.start(), "SubId::slot")
    bound = []
    for begin, end, kind, name, sig in src.items:
        if kind != "fn" or "(" not in sig:
            continue
        params = sig[sig.index("("):]
        typed = re.findall(TYPED_ID, params)
        holder = None
        for b, e, k, n, _ in src.items:
            if k == "impl" and b <= begin <= e:
                holder = n
        if holder == "CommandId" and re.search(r"\bself\b", params):
            typed.append("self")
        bound += [(param, begin + len(sig), end) for param in typed]
    for m in re.finditer(r"\|([^|;{}]*)\|", m_):
        bound += [(param, m.end(), reach(src, m.start())) for param in
                  re.findall(TYPED_ID, m.group(1))]
    for m in re.finditer(r"(?<![\w.])let\s+(?:mut\s+)?(\w+\s*:[^=;]*)", m_):
        bound += [(param, m.end(), reach(src, m.start())) for param in
                  re.findall(TYPED_ID, m.group(1))]
    cast_at = set()
    for param, body, end in bound:
        cast_at |= {body + m.start()
                    for m in re.finditer(rf"(?<![\w.]){param}\s+as\b", m_[body:end])}
    for pos in sorted(cast_at):
        add("S9", "legacy", pos, CAST)
    # Refused in both spaces: what hides an id path from every shape.
    gated = "|".join(e for e in ID_ENUMS if e == "CommandId" or e in tables)
    for m in re.finditer(r"\buse\b[^;]*;", m_):
        text = m.group()
        if re.search(rf"\b(?:{gated})\s+as\b", text):
            add("R", "both", m.start(), "a `use` that renames an id enum")
        elif re.search(rf"\b(?:{gated})\s*::", text):
            add("R", "both", m.start(), "a `use` of an id enum's variants")
        elif MACRO_VAR.search(text):
            add("R", "both", m.start(), "a `use` whose path holds a macro variable")
        elif renames_inf_wire(text):
            add("R", "both", m.start(), "a `use` or `extern crate` that renames inf_wire")
        elif re.search(r"\bresolve_name\s+as\b", text) or \
                (re.search(r"\b(?:lookup|resolve)\s+as\b", text) and
                 re.search(r"\b(?:inf_wire|command|table)\b", text)):
            add("R", "both", m.start(), "a `use` that renames a lookup function")
    for m in re.finditer(r"\bextern\s+crate\s+inf_wire\s+as\b", m_):
        add("R", "both", m.start(), "a `use` or `extern crate` that renames inf_wire")
    for m in re.finditer(rf"\btype\s+\w+\s*(?:<[^=;]*>)?\s*=\s*(?:[\w:]*::)?(?:{gated})\s*;",
                         m_):
        add("R", "both", m.start(), "a `type` alias of an id enum")
    for begin, end, kind, name, _ in src.items:
        if kind == "impl" and name in ID_ENUMS and (name == "CommandId" or name in tables):
            for m in re.finditer(rf"\bSelf\s*::\s*{VARIANT}", m_[begin:end]):
                add("R", "both", begin + m.start(), f"`Self::` in an impl of {name}")
    homes_lookup = (REGISTRY,)
    homes_table = (TABLE_FILE, TABLE_DIR)
    for name, homes, space in (("lookup", homes_lookup, "legacy"),
                               ("resolve", homes_table, "table"),
                               ("resolve_name", homes_table, "table")):
        for pos in calls(src, name, homes):
            add("S6", space, pos, f"{name}(")
        for pos in references(src, name, homes):
            add("S6", space, pos, f"{name} as a value")
    return sites


def reach(src, pos):
    """The end of the innermost function or item holding `pos`: how far a binding there reaches."""
    ends = [e for b, e, k, _, _ in src.items if k in ("fn", "const", "static") and b <= pos <= e]
    return min(ends) if ends else len(src.masked)


def path_enums(src, tables):
    return ["CommandId"] + [e for e in PATH_ENUMS[1:] if e in tables]


def row_literal(src, pos):
    """A table id in the table's own row literals: a `static` or `const` item of a row type."""
    if src.path != TABLE_FILE:
        return False
    for begin, end, kind, _, _ in src.items:
        if kind in ("static", "const") and begin <= pos <= end:
            head = src.masked[begin:src.masked.find("=", begin, end + 1)]
            return re.search(rf"\b({'|'.join(ROW_LITERAL_TYPES)})\b", head) is not None
    return False


def in_admitted_match(src, pos):
    """The path is in an arm's pattern, its guard left out, of a `match` in a function an
    ADMITTED row names (S7 holds the match there). An arm's body and guard are code like any
    other: a list or a comparison written there is a site."""
    key, fn = src.scope(pos)
    if fn is None or not any(a[0] == src.path and a[1] == key for a in ADMITTED):
        return False
    begin, end, _ = fn
    for m in re.finditer(r"\bmatch\b", src.masked[begin:end]):
        ch, at = first_of(src.masked, begin + m.end(), "{;")
        if ch != "{":
            continue
        spans = arm_spans(src.masked, at, src.close_of.get(at, end), src.close_of)
        if any(start <= pos < pattern_end for start, pattern_end, _ in spans):
            return True
    return False


def plane_entry(src):
    """Whether the file calls a guard half or the table's resolve (S4's derived set)."""
    if re.search(r"\b(?:OriginGuards|ExecGuards)\s*::\s*check\s*\(", src.masked):
        return True
    return any(True for _ in calls(src, "resolve", (TABLE_FILE, TABLE_DIR)))


# ---- markers --------------------------------------------------------------------------------

def markers(src):
    """{line: reason} for each marker, and the line each one admits (its own, or the next
    code line when the marker's line holds nothing but the comment)."""
    admitted, found = {}, []
    lines = src.raw.split("\n")
    masked_lines = src.masked.split("\n")
    for n, line in enumerate(lines, 1):
        m = MARKER.search(line)
        if not m or "//" not in line[:m.start()]:
            continue
        reason = m.group(1).strip()
        target = n
        if not masked_lines[n - 1].strip():
            target = n + 1
            while target <= len(lines) and not masked_lines[target - 1].strip():
                target += 1
        admitted[target] = reason
        found.append((n, reason, target))
    return admitted, found


# ---- the tree -------------------------------------------------------------------------------

def registry_names():
    if not os.path.isfile(REGISTRY):
        scope_error(f"{REGISTRY} is missing — the registry's names cannot be read")
    names = set(re.findall(r'\bcmd\(\s*CommandId::\w+\s*,\s*"([^"]+)"', open(REGISTRY).read()))
    if not names:
        scope_error(f"no `cmd(CommandId::…, \"NAME\", …)` row read in {REGISTRY}")
    table = set()
    if os.path.isfile(TABLE_FILE):
        row = r'CommandRow\s*\{\s*id\s*:\s*TableId::\w+\s*,\s*name\s*:\s*"([^"]+)"'
        table = set(re.findall(row,
                               open(TABLE_FILE).read()))
    return {n.upper() for n in names | table}, len(names), len(table)


def scan_tree():
    for d in SCOPE_DIRS:
        if not os.path.isdir(d):
            scope_error(f"{d}/ is missing — an absent scope is a failure")
    try:
        files = sorted(str(p) for p in source_files("*.rs", *SCOPE_DIRS))
    except WalkError as err:
        scope_error(f"the walk failed: {err}")
    if not files:
        scope_error("no .rs file under crates/, bins/ or tests/")
    for must in MUST_SCAN:
        if must not in files:
            scope_error(f"{must} is not in the scan — the scope must hold it")
    names_upper, legacy_n, table_n = registry_names()
    sources, lines = {}, 0
    for f in files:
        try:
            text = open(f, encoding="utf-8").read()
        except (OSError, UnicodeDecodeError) as err:
            scope_error(f"{f} cannot be read ({err}), so it is unscanned")
        lines += text.count("\n")
        sources[f] = Source(f, text)
    PARENTS.update(sources)
    return sources, names_upper, (len(files), lines, legacy_n, table_n)


def site_rows(sources, names_upper):
    """The sites, with S4's file set settled and the markers applied."""
    all_sites, s4_files, marks = [], set(), []
    per_file = {}
    for f, src in sources.items():
        per_file[f] = shapes(src, names_upper)
        if plane_entry(src) or any(s[0] == "S7" for s in per_file[f]):
            s4_files.add(f)
    for f, sites in per_file.items():
        admitted, found = markers(sources[f])
        marks += [(f, n, r, t) for n, r, t in found]
        for shape, space, key, line, detail in sites:
            if shape == "S4?":
                if f not in s4_files:
                    continue
                shape = "S4"
            all_sites.append([shape, space, f, key, line, detail, admitted.get(line)])
    return all_sites, s4_files, marks


def key_text(src, key):
    """The text of every function or item whose key is `key`."""
    if not hasattr(src, "by_key"):
        src.by_key = defaultdict(list)
        for begin, end, kind, _, _ in src.items:
            if kind in ("fn", "const", "static"):
                src.by_key[src.scope(begin)[0]].append((begin, end))
    return "".join(src.masked[b:e + 1] for b, e in src.by_key.get(key, ()))


def legacy_count(src, key):
    """The CommandId paths the function (or item) `key` names."""
    return len(enum_paths(key_text(src, key), ("CommandId",)))


def legacy_ids(src, key):
    return sorted(v for _, v in enum_paths(key_text(src, key), ("CommandId",)))


def tally(sources, sites):
    """{(shape, file, fn): count} of the legacy sites, a marker's included: a marker never
    takes a site out of its count. S9 is a row where no S1 to S3 or S7 row counts the paths; a
    path-counted row counts the function's casts of a binding typed `CommandId` beside them."""
    rows, seen = Counter(), set()
    at_key = Counter((shape, f, key) for shape, space, f, key, *_ in sites if space == "legacy")
    casts = Counter((f, key) for shape, space, f, key, line, detail, mark in sites
                    if detail == CAST)
    counted = {(f, key) for shape, space, f, key, *_ in sites
               if space == "legacy" and shape in PATH_COUNTED}
    for shape, space, f, key, line, detail, mark in sites:
        if space != "legacy" or (shape == "S9" and (f, key) in counted):
            continue
        if shape in CALL_SHAPES:
            rows[(shape, f, key)] += 1
        elif (shape, f, key) not in seen:
            seen.add((shape, f, key))
            # A site outside any function or item (a macro's body in a module or an impl)
            # counts itself.
            rows[(shape, f, key)] = (legacy_count(sources[f], key) + casts[(f, key)]
                                     if key_text(sources[f], key) else at_key[(shape, f, key)])
    return rows


def entry_sites(sites, scanned):
    """Take out the one site each ENTRY_POINTS row admits; a row with none or two is red (a row
    whose file the tree does not hold is skipped: a fixture tree holds few of them)."""
    keep, listed, found = [], [], defaultdict(list)
    for s in sites:
        shape, space, f, key, line, detail, mark = s
        hit = next((e for e in ENTRY_POINTS if (e[0], e[1], e[2]) == (f, key, shape)
                    and (e[3] is None or detail == f"{e[3]}(")), None)
        if hit:
            found[hit].append(s)
        else:
            keep.append(s)
    for entry in ENTRY_POINTS:
        got = found.get(entry, [])
        if entry[0] not in scanned:
            continue
        if len(got) != 1:
            errors.append(f"{entry[0]} {entry[1]}: the entry point ({entry[4]}) admits one "
                          f"{entry[2]} site and finds {len(got)}")
        keep += got[1:]
        listed += [f"{entry[0]}:{got[0][4]} {entry[1]} ({entry[4]})"] if got else []
    return keep, listed, {(s[2], s[4]) for got in found.values() for s in got[:1]}


ROW = re.compile(r"^(S[1-9])\t(0|[1-9][0-9]*)\t((?:crates|bins|tests)/[^\t ]+\.rs)\t([^\t]+)$")


def parse_baseline(text, label, strict):
    rows = {}
    for n, line in enumerate(text.split("\n"), 1):
        if not line.strip() or line.startswith("#"):
            continue
        m = ROW.match(line)
        if not m:
            if strict:
                scope_error(f"malformed baseline row {label}:{n}: {line}")
            continue
        key = (m.group(1), m.group(3), m.group(4))
        if key in rows and strict:
            scope_error(f"{label} lists {' '.join(key)} twice")
        rows[key] = int(m.group(2))
    return rows


def census(text, label):
    rows = parse_baseline(text, label, False)
    held = {(f, fn) for _, f, fn in rows}
    missing = [f"{f} {fn}" for f, fn in KNOWN if (f, fn) not in held]
    for m in missing:
        errors.append(f"census: {label} holds no row for the known list {m} — a census that "
                      "misses a known list is broken")
    return not missing


GATE_MAX = re.compile(r"^COMMAND_PREDICATE_ROWS_MAX=([0-9]+)[ \t]*$", re.M)


def own_max(text, label):
    found = GATE_MAX.findall(text)
    if len(found) != 1:
        scope_error(f"{label} spells COMMAND_PREDICATE_ROWS_MAX on {len(found)} line(s); "
                    "it is one line, `COMMAND_PREDICATE_ROWS_MAX=<digits>` alone")
    return int(found[0])


def copy_rows(ref, f, names_upper, s4_files, cache):
    """This gate's rows of `f` as `ref` holds it: a row an older gate could not see is admitted
    where the copy's own source holds its site, at no lower count."""
    if (ref, f) not in cache:
        shown = git("show", f"{ref}:{f}")
        rows = Counter()
        if shown.returncode == 0:
            src = Source(f, shown.stdout)
            sites = []
            for shape, space, key, line, detail in shapes(src, names_upper):
                if shape == "S4?":
                    if f not in s4_files:
                        continue
                    shape = "S4"
                sites.append([shape, space, f, key, line, detail, None])
            rows = tally({f: src}, sites)
        cache[(ref, f)] = rows
    return cache[(ref, f)]


def approved_copies(table, rows_max, names_upper, s4_files):
    if git("rev-parse", "--git-dir").returncode != 0:
        scope_error("not a git repository — the approved copies cannot be read")
    intro = git("log", "--diff-filter=A", "--format=%H", "--", BASELINE).stdout.split()
    try:
        dirty = git_listing("status", "--porcelain", "--", ".").strip() != b""
    except WalkError as err:
        scope_error(f"the tree's status cannot be read: {err}")
    copies = ([("HEAD", "HEAD")] if dirty else []) + [("base tip", BASE_REF)]
    copies += [("introducing commit", intro[-1])] if intro else []
    for label, ref in copies:
        if git("rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}").returncode != 0:
            if label == "base tip":
                errors.append(f"SCOPE: base ref `{ref}` does not resolve (fetch it)")
            continue
        gate = git("show", f"{ref}:{SELF}")
        shown = git("show", f"{ref}:{BASELINE}")
        if gate.returncode != 0 or not GATE_MAX.search(gate.stdout):
            notes.append(f"{label} predates the gate (bootstrap)")
            continue
        copy_max = own_max(gate.stdout, f"{label}:{SELF}")
        if shown.returncode != 0:
            errors.append(f"{label} ({ref}) has the gate and no {BASELINE} — a deleted table "
                          "is not a bootstrap")
            continue
        approved = parse_baseline(shown.stdout, label, False)
        renamed = {}
        for line in git("diff", "--name-status", "-M", ref, "--").stdout.split("\n"):
            cols = line.split("\t")
            if len(cols) == 3 and cols[0].startswith("R"):
                renamed[cols[2]] = cols[1]
        cache, seen_new = {}, 0
        for (shape, f, fn), n in sorted(table.items()):
            was = approved.get((shape, f, fn), approved.get((shape, renamed.get(f), fn)))
            if was is not None and n <= was:
                continue
            old = renamed.get(f, f)
            seen = copy_rows(ref, old, names_upper, s4_files, cache).get((shape, old, fn))
            if seen is not None and n <= seen:
                seen_new += int(was is None)
            elif was is None:
                errors.append(f"{shape} {f} {fn}: a row the {label} does not hold, nor its "
                              "source — a row cannot arrive with its site")
            else:
                errors.append(f"{shape} {f} {fn}: {n} above the {label}'s {was} — a count "
                              "never rises")
        if rows_max > copy_max + seen_new:
            errors.append(f"COMMAND_PREDICATE_ROWS_MAX = {rows_max} is above the {label}'s "
                          f"{copy_max} and the {seen_new} row(s) its source holds — only a "
                          "lower number may replace it")
        elif seen_new:
            notes.append(f"{seen_new} row(s) the {label}'s gate did not read, its source holds")


def ids_moved(sources, table):
    """The functions with a row whose named ids differ from the base tip's."""
    moved, cache = [], {}
    if git("rev-parse", "--verify", "--quiet", f"{BASE_REF}^{{commit}}").returncode != 0:
        return moved
    for shape, f, fn in sorted({(s, f, fn) for s, f, fn in table if s not in CALL_SHAPES}):
        if (f, fn) in cache:
            continue
        old = git("show", f"{BASE_REF}:{f}")
        before = legacy_ids(Source(f, old.stdout), fn) if old.returncode == 0 else []
        now = legacy_ids(sources[f], fn)
        cache[(f, fn)] = True
        if before and before != now:
            gone = sorted((Counter(before) - Counter(now)).elements())
            came = sorted((Counter(now) - Counter(before)).elements())
            moved.append(f"{f} {fn}: -{','.join(gone) or '0'} +{','.join(came) or '0'}")
    return moved


def admitted_matches(sites):
    """Split the table-space S7 matches the table admits from the rest; check each admission."""
    keep, listed = [], []
    by_key = defaultdict(list)
    for s in sites:
        shape, space, f, key, line, detail, mark = s
        hit = next((a for a in ADMITTED if a[0] == f and a[1] == key
                    and detail.startswith(f"match {a[2]}")), None)
        if shape == "S7" and space == "table" and hit and detail == f"match {hit[2]}":
            by_key[hit].append(s)
        else:
            keep.append(s)
    for adm, found in sorted(by_key.items()):
        if len(found) > 1:
            for s in found[1:]:
                keep.append(s)
        listed.append(f"{adm[0]}:{found[0][4]} {adm[1]} (match {adm[2]})")
    return keep, listed


def main():
    if MODE == "census":
        path = os.environ["INF_CENSUS_FILE"]
        if not os.path.isfile(path):
            scope_error(f"{path} is missing")
        ok = census(open(path, encoding="utf-8").read(), path)
        for e in errors:
            print(f"COMMAND-PREDICATES violation: {e}")
        print(f"command-predicates census {'OK' if ok else 'FAILED'}: {len(KNOWN)} known lists")
        sys.exit(0 if ok else 1)
    sources, names_upper, (nfiles, nlines, legacy_n, table_n) = scan_tree()
    sites, s4_files, marks = site_rows(sources, names_upper)
    for f, n, reason, _ in marks:
        if not reason:
            errors.append(f"{f}:{n}: a command-predicate-allow marker with no reason")
    sites, listed = admitted_matches(sites)
    sites, entries, entry_lines = entry_sites(sites, sources)
    data = Counter((f, key) for shape, space, f, key, *_ in sites
                   if shape == "S9" and space == "table")
    rows = tally(sources, sites)
    if MODE == "inventory":
        for (shape, f, fn), n in sorted(rows.items()):
            print(f"{shape}\t{n}\t{f}\t{fn}")
        for (f, key), n in sorted(data.items()):
            print(f"# table data\t{n}\t{f}\t{key}")
        for shape, space, f, key, line, detail, mark in sites:
            if space != "legacy" and shape != "S9":
                print(f"# {space} {shape} {f}:{line} {key}: {detail}")
        return
    for (f, key), n in sorted(data.items()):
        held = TABLE_DATA.get((f, key))
        if held != n:
            errors.append(f"{f} {key}: {n} table id path(s), TABLE_DATA holds {held} — a "
                          "table command's behavior is a column of its row (ADR-0143 A1.4)")
    for (f, key), held in sorted(TABLE_DATA.items()):
        if f in sources and (f, key) not in data:
            errors.append(f"{f} {key}: TABLE_DATA holds {held} path(s) and the tree none — "
                          "delete its entry")
    for shape, space, f, key, line, detail, mark in sorted(sites):
        if shape == "R":
            errors.append(f"{f}:{line} {key}: {detail} — it hides an id path from every shape; "
                          "spell the enum's name at each path")
        if space != "table" or shape == "S9":
            continue
        why = " (a marker admits no table-type site of this shape)" if mark is not None else ""
        if shape == "S7" and detail.endswith(" _"):
            why += " (a wildcard arm)"
        errors.append(f"{f}:{line} {key}: {shape} over the table's types, {detail}{why} — "
                      "a table command's behavior is a column of its row (ADR-0143 A1.4)")
    for must in S4_MUST:
        if must not in s4_files:
            scope_error(f"S4's derived file set does not hold {must}")
    absent = []
    for later in S4_ONCE_BUILT:
        if os.path.isfile(later):
            if later not in s4_files:
                scope_error(f"S4's derived file set does not hold {later}")
        else:
            absent.append(later)
    if not os.path.isfile(BASELINE):
        scope_error(f"{BASELINE} is missing")
    table = parse_baseline(open(BASELINE, encoding="utf-8").read(), BASELINE, True)
    if not os.path.isfile(SELF):
        scope_error(f"{SELF} is missing — the row maximum is the tree's gate's")
    rows_max = own_max(open(SELF, encoding="utf-8").read(), SELF)
    for key, n in sorted(rows.items()):
        base = table.get(key)
        if base is None:
            errors.append(f"{key[1]} {key[2]}: a {key[0]} site with no row (count {n}) — "
                          "a new list, arm or call; put the decision in the row")
        elif n > base:
            errors.append(f"{key[1]} {key[2]}: {key[0]} counts {n}, the row {base} — a count "
                          "never rises")
        elif n < base:
            errors.append(f"{key[1]} {key[2]}: {key[0]} counts {n}, the row {base} — lower "
                          f"the row in {BASELINE} to {n}")
    for key, base in sorted(table.items()):
        if key not in rows:
            errors.append(f"{key[1]} {key[2]}: the {key[0]} row ({base}) has no site — delete "
                          f"the row in {BASELINE}")
    if len(table) > rows_max:
        errors.append(f"{BASELINE} holds {len(table)} rows, above COMMAND_PREDICATE_ROWS_MAX "
                      f"= {rows_max}")
    elif len(table) < rows_max:
        errors.append(f"{BASELINE} holds {len(table)} rows, below COMMAND_PREDICATE_ROWS_MAX "
                      f"= {rows_max} — lower the maximum to {len(table)} in {SELF}")
    baselined = {(f, key) for _, f, key in table}
    on_line = defaultdict(list)
    for shape, space, f, key, line, *_ in sites:
        on_line[(f, line)].append((space, key))
    for f, n, reason, target in marks:
        if (f, target) in entry_lines:
            continue
        if not any(space == "legacy" and (f, key) in baselined for space, key in
                   on_line.get((f, target), [])):
            errors.append(f"{f}:{n}: a marker admits only a baselined legacy site or an entry "
                          "point (ENTRY_POINTS), and this one marks neither")
    approved_copies(table, rows_max, names_upper, s4_files)
    if errors:
        for e in errors:
            print(f"COMMAND-PREDICATES violation: {e}")
        print(f"command-predicates gate FAILED: {len(errors)} violation(s)")
        sys.exit(1)
    per = Counter(shape for shape, _, _ in table)
    print(f"command-predicates gate OK ({nfiles} files, {nlines} lines under crates/ bins/ tests/; "
          f"{legacy_n} legacy and {table_n} table names; baseline {len(table)} rows = "
          f"COMMAND_PREDICATE_ROWS_MAX, "
          f"{', '.join(f'{s} {per[s]}' for s in SHAPES if per[s])}; table types 0)")
    print(f"    S4 set ({len(s4_files)}): {' '.join(sorted(s4_files))}")
    for a in absent:
        print(f"    S4 set: {a} not built yet")
    for line in listed:
        print(f"    admitted: {line}")
    for line in entries:
        print(f"    entry point: {line}")
    print(f"    table data: {len(data)} items, {sum(data.values())} id paths "
          "(fixture rows and models)")
    for f, n, reason, _ in marks:
        print(f"    marker: {f}:{n}: {reason}")
    for m in ids_moved(sources, table):
        print(f"    ids moved since {BASE_REF}: {m}")
    for n in notes:
        print(f"    note: {n}")


main()
