#!/usr/bin/env bash
# The raw tier (ADR-0217 D8). Outside inf-doc a type holds it: document data is
# read only through views that charge a meter. Inside, a lint does, and a lint
# needs four things clippy cannot check about itself:
#
#   * the list is complete: every function of the tiers (tape.rs, arena.rs,
#     cursor.rs of crates/inf-doc/src) with a restricted visibility is an entry
#     of clippy.toml's `disallowed-methods`, and every entry names one. A
#     function compiled for tests or the fuzz crate alone has no production
#     call; one behind a feature is red, since the probe that resolves the
#     entries builds the default features;
#   * the lint sees calls, so nothing else reaches the bytes: a borrowing type
#     of the tiers (a struct or enum with a lifetime) has no visible field and
#     derives no comparison and no hash, but CanonicalDoc, a whole document;
#   * a `raw:` allow of the lint sits only where ALLOWED says, on a `mod x;`
#     for a whole file and on a function or a statement for the rest, and every
#     row of ALLOWED holds one. check-lint-scopes.sh holds that such an allow
#     covers this family of entries and no other;
#   * a string's text is lent to a sink (`StrSink`), so its impls are exactly
#     the index-key encoder's and one test's, in every Rust file of the
#     workspace, test code and fuzz crates included. An impl is read by its
#     trait path's last segment and any `StrSink as` is red, so no impl is
#     spelled another way; one a macro expands is review's.
#
# The OK line discloses what was read. A missing file, an empty list or a walk
# that fails is a failure. Code is what is left of a file with strings, chars
# and comments blanked by lint_scope_table.code_chars, the gates' one Rust
# lexer; test modules are blanked by strip-test-modules.awk.

set -euo pipefail
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
cd "${INF_CHECK_ROOT:-$SCRIPT_DIR/..}"

INF_SCRIPT_DIR="$SCRIPT_DIR" python3 -B - <<'PY'
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

sys.path.insert(0, os.environ["INF_SCRIPT_DIR"])
import lint_scope_table as scope_table
from source_files import WalkError, source_files

STRIPPER = str(Path(os.environ["INF_SCRIPT_DIR"]) / "strip-test-modules.awk")
SRC = Path("crates/inf-doc/src")
TIERS = ("tape", "arena", "cursor")
# A whole document, compared by the stores that hold it.
COMPARED = {"CanonicalDoc"}

# Where a `raw:` allow may sit: a module's whole file, or `file::function`.
# Each use is one pass over one body a command, O(1), the request's alone, or
# charged (ADR-0217 D8).
ALLOWED = {
    # the tiers themselves, the morph and the freeze among them
    "tape.rs", "arena.rs", "cursor.rs",
    # the serializer, the interning transforms and the reference model
    "ser.rs", "ser/step.rs", "intern.rs", "model.rs",
    # the parser's one receipt
    "json.rs::parse_into",
    # the delta decoder's operands, checked where they enter
    "delta.rs::text", "delta.rs::fragment", "delta.rs::number", "delta.rs::require_array",
    # apply: the scalar probe, the one merged pass that places every site, the
    # one that writes the output, the request's operand, and O(1) wraps
    "apply.rs::patch_scalar_in_place", "apply.rs::locate_child", "apply.rs::arr_len",
    "apply.rs::arr_nth_offset", "apply.rs::locate_all", "apply.rs::build_output",
    "apply.rs::array_operand", "apply.rs::check_depth", "apply.rs::plan_located",
    "apply.rs::merge_absent_document",
    # the located twins and the copy a write is planned with, each charged
    "apply.rs::element_range", "apply.rs::member_range", "apply/repl.rs::window",
    # the merge of a patch into nothing, and a patch's root: the request alone
    "merge.rs::merge_absent", "merge.rs::patch_root",
    # the linear merge's located twins, key index and copies, each charged, and
    # the compare of the bytes it charged
    "merge.rs::copy", "merge.rs::unchanged", "merge.rs::enter", "merge.rs::index_of",
    "merge.rs::target_step", "merge.rs::patch_step",
    # the walk's key search and its values past unread keys, charged, and the
    # re-run's identities, O(1)
    "path/eval.rs::select_child", "path/eval.rs::next_value",
    "path/eval.rs::assert_same_values",
}
# `impl StrSink` by file: the encoder's, and one test's.
SINKS = {"crates/inf-store/src/index_key.rs": "IndexKeySink",
         "crates/inf-doc/src/path/eval.rs": "CountingSink"}
TEST_SINK = "crates/inf-doc/src/path/eval.rs"

errors = []


def scope_error(message):
    print(f"RAW-TIER SCOPE ERROR: {message}")
    sys.exit(1)


def read(path):
    try:
        return Path(path).read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as err:
        scope_error(f"{path} cannot be read ({err}), so it is unscanned")


def code_of(text):
    """`text` with everything but code blanked, its lines kept."""
    lines = text.split("\n")
    out = [[" "] * len(line) for line in lines]
    for i, j, ch in scope_table.code_chars(lines):
        out[i][j] = ch
    return "\n".join("".join(line) for line in out)


def production_of(path):
    """A file's text with its test modules blanked."""
    done = subprocess.run(["awk", "-f", STRIPPER, str(path)], capture_output=True, check=False)
    if done.returncode != 0:
        scope_error(f"{path}: strip-test-modules.awk exited {done.returncode}")
    return done.stdout.decode("utf-8")


FN = re.compile(r"\bpub\s*\(\s*([^)]*?)\s*\)\s*(?:(?:const|async|unsafe)\s+)*fn\s+(\w+)")
IMPL = re.compile(r"\bimpl\b\s*(?:<[^>]*>)?\s*(?:\w+\s*::\s*)*(\w+)")
MOD = re.compile(r"\bmod\s+(\w+)\s*$")
BORROWS = re.compile(r"\b(?:struct|enum)\s+(\w+)\s*<\s*'")
TEST_CFG = re.compile(r"#\s*\[\s*cfg\s*\(\s*(?:test|any\s*\(\s*test\s*,\s*fuzzing\s*\))\s*\)\s*\]")
DERIVED = re.compile(r"#\s*\[\s*derive\s*\(([^)]*)\)")
VISIBLE = re.compile(r"\bpub\b")


def tier_functions(module):
    """The paths of a tier's restricted functions; its borrowing types' shapes
    are judged as they are read."""
    path = SRC / f"{module}.rs"
    if not path.is_file():
        scope_error(f"{path} is missing")
    read(path)
    code = code_of(production_of(path))
    found, stack, header, start = [], [], "", 0
    for at, ch in enumerate(code):
        if ch == "{":
            kind = None
            inner = all(k in ("impl", "mod") for k, _ in stack)
            borrows = BORROWS.search(header)
            fn = FN.search(header)
            if (m := MOD.search(header.rstrip())):
                kind = ("mod", m.group(1))
            elif re.search(r"\bimpl\b", header) and not re.search(r"\bfn\b", header):
                kind = ("impl", None if re.search(r"\bfor\b", header) else IMPL.search(header).group(1))
            elif re.search(r"\bfn\b", header):
                kind = ("fn", None)
                if fn and inner and fn.group(1) not in ("self",):
                    note(module, stack, header, fn, code.count("\n", 0, at) + 1, found)
            elif borrows:
                kind = ("type", borrows.group(1))
                judge_type(path, header, borrows.group(1), body_of(code, at),
                           code.count("\n", 0, at) + 1)
            stack.append(kind or ("block", None))
            header = ""
        elif ch == "}":
            if not stack:
                scope_error(f"{path}: an unbalanced brace, so the scan lost its place")
            stack.pop()
            header = ""
        elif ch == ";" and not inside_brackets(header):
            tuple_type = re.search(r"\bstruct\s+(\w+)\s*<\s*'[^>]*>\s*\(([^;]*)\)\s*$", header)
            if tuple_type:
                judge_type(path, header, tuple_type.group(1), tuple_type.group(2),
                           code.count("\n", 0, at) + 1)
            header = ""
        else:
            header += ch
    if stack:
        scope_error(f"{path}: an unbalanced brace, so the scan lost its place")
    return found


def inside_brackets(header):
    """Whether a `;` behind `header` is an array type's or an array's (`[T; N]`),
    not the end of an item."""
    return any(header.count(o) > header.count(c) for o, c in ("[]", "()"))


def body_of(code, at):
    depth = 0
    for end in range(at, len(code)):
        depth += {"{": 1, "}": -1}.get(code[end], 0)
        if depth == 0:
            return code[at + 1:end]
    return code[at + 1:]


def note(module, stack, header, fn, line, found):
    if TEST_CFG.search(header):
        return
    if re.search(r"#\s*\[\s*cfg\s*\([^\]]*\bfeature\b", header):
        errors.append(f"{SRC}/{module}.rs:{line}: `{fn.group(2)}` is behind a feature, so its entry "
                      "cannot resolve in the probe: make it private or lift the feature")
        return
    names = [name for kind, name in stack if name]
    found.append("::".join(["inf_doc", module, *names, fn.group(2)]))


def judge_type(path, header, name, body, line):
    if re.search(r"\benum\b", header):
        body = ""  # a variant's fields have no visibility of their own
    if VISIBLE.search(body):
        errors.append(f"{path}:{line}: `{name}` borrows document bytes and has a visible field — the lint "
                      "sees calls, so a field is private to its module")
    derived = {d.strip() for m in DERIVED.finditer(header) for d in m.group(1).split(",")}
    compared = derived & {"PartialEq", "Eq", "PartialOrd", "Ord", "Hash"}
    if compared and name not in COMPARED:
        errors.append(f"{path}:{line}: `{name}` derives {', '.join(sorted(compared))} — the lint sees calls, "
                      "so a compare is a named function")


# ---- the list
if not Path("clippy.toml").is_file():
    scope_error("clippy.toml is missing")
rows = tomllib.loads(read("clippy.toml")).get("disallowed-methods", [])
listed = [row["path"] for row in rows if isinstance(row, dict) and "path" in row
          and re.match(rf"inf_doc::(?:{'|'.join(TIERS)})::", row["path"])]
functions = [path for module in TIERS for path in tier_functions(module)]
if not functions:
    scope_error(f"no restricted function found in {', '.join(TIERS)}")
if "inf_doc::tape::TapeDoc::body" not in functions:
    errors.append("inf_doc::tape::TapeDoc::body is no restricted function of the tape tier")
for path in sorted(set(functions) - set(listed)):
    errors.append(f"clippy.toml: `{path}` is a raw-tier function with no `disallowed-methods` entry")
for path in sorted(set(listed) - set(functions)):
    errors.append(f"clippy.toml: `{path}` names no raw-tier function")
for path in sorted({p for p in listed if listed.count(p) > 1}):
    errors.append(f"clippy.toml: `{path}` is listed twice")

# ---- the allows
ALLOW = re.compile(r"#\s*!?\s*\[\s*allow\s*\((?:[^\]\"]|\"(?:[^\"\\]|\\.)*\")*?reason\s*=\s*\"raw:")
OWNER = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:const|async|unsafe)\s+)*fn\s+(\w+)", re.M)
DECL = re.compile(r"\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;")


def allow_place(path, text, m):
    """What a `raw:` allow covers: a declared module's file, or the function it
    is on or in."""
    after = text[m.end():]
    end = re.search(r"\)\s*\]", after[after.index('"'):])
    rest = after[after.index('"') + end.end():]
    while (attr := re.match(r"\s*(?:#\[[^\]]*\]|//[^\n]*)", rest)):
        rest = rest[attr.end():]
    if (decl := DECL.match(rest)):
        base = path.parent if path.name in ("lib.rs", "mod.rs") else path.parent / path.stem
        return f"{(base / decl.group(1)).relative_to(SRC)}.rs"
    fn = OWNER.match(rest)
    owner = fn.group(1) if fn else ([None] + OWNER.findall(text[:m.start()]))[-1]
    return f"{path.relative_to(SRC)}::{owner}" if path.is_relative_to(SRC) else f"{path}::{owner}"


sites = {}
try:
    files = sorted(source_files("*.rs", *[d for d in ("crates", "bins", "tests") if Path(d).is_dir()]))
except WalkError as err:
    scope_error(str(err))
if not files:
    scope_error("no Rust file under crates/, bins/ or tests/")
sinks = []
for path in files:
    text = read(path)
    if "raw:" in text:
        for m in ALLOW.finditer(text):
            line = text.count("\n", 0, m.start()) + 1
            place = allow_place(path, text, m)
            sites.setdefault(place, []).append(f"{path}:{line}")
            if place not in ALLOWED:
                errors.append(f"{path}:{line}: a `raw:` allow at {place}, which is no place the raw tier is "
                              "read at (ALLOWED in scripts/check-raw-tier.sh)")
    if "StrSink" in text:
        code = code_of(text)
        for m in re.finditer(r"\bStrSink\s+as\b", code):
            errors.append(f"{path}:{code.count(chr(10), 0, m.start()) + 1}: `StrSink as` — a renamed trait is an "
                          "impl the scan cannot see")
        for m in re.finditer(r"\bimpl\b[^{};]*?\bStrSink\s*(?:<[^{};]*?>)?\s+for\s+(?:\w+\s*::\s*)*(\w+)", code):
            sinks.append((str(path), m.group(1), code.count("\n", 0, m.start()) + 1))
for place in sorted(ALLOWED - set(sites)):
    errors.append(f"ALLOWED: {place} holds no `raw:` allow — delete the row")

# ---- the sinks
for file, name, line in sinks:
    if SINKS.get(file) != name:
        errors.append(f"{file}:{line}: `impl StrSink for {name}` — a string's text is lent to the index-key "
                      "encoder alone")
    elif sum(s[:2] == (file, name) for s in sinks) > 1:
        errors.append(f"{file}:{line}: `impl StrSink for {name}` is written twice")
for file, name in SINKS.items():
    if not any(s[:2] == (file, name) for s in sinks):
        errors.append(f"{file}: `impl StrSink for {name}` is gone — the scan has nothing to hold")
if Path(TEST_SINK).is_file() and "StrSink for" in code_of(production_of(TEST_SINK)):
    errors.append(f"{TEST_SINK}: the test sink is outside a test module")

if errors:
    for e in errors:
        print(f"RAW-TIER violation: {e}")
    print(f"raw tier: FAILED ({len(errors)} problem(s))")
    sys.exit(1)
print(f"raw tier OK: {len(functions)} functions of {', '.join(TIERS)} listed; "
      f"{sum(len(s) for s in sites.values())} `raw:` allows at {len(ALLOWED)} places; "
      f"{len(sinks)} StrSink impls in {len(files)} files")
PY
