#!/usr/bin/env bash
# Batch 44 (review 2026-08-30, F-L17-09; ADR-0121): the unsafe posture is
# mechanical. Every crate root (`src/lib.rs`, `src/main.rs`, `src/bin/*.rs`)
# under crates/, bins/ and tests/ carries `#![forbid(unsafe_code)]` or
# `#![deny(unsafe_code)]`; the set of `deny` roots equals the audited-leaf
# list below (drift either way is red — a leaf that lost its unsafe drops
# off the list by ADR, a new one joins by ADR); and every allow written
# exactly `allow(unsafe_code)` in shipped source is module-scoped: an outer
# `#[allow(unsafe_code)]` on a `mod` item (at a `deny` crate's root, or
# inside one of its module files), or an inner `#![allow(unsafe_code)]` at
# the top of a module file. An allow in another spelling (a reasoned
# `#[allow(unsafe_code, reason = …)]`, `#[expect(unsafe_code)]`, a grouped
# allow) is not read by this gate, including one on a function, impl or
# block. The compiler refuses new unsafe outside an allowed item, and
# `check-safety-inventory.sh` refuses a named module SAFETY.md omits.
#
# The audited list in docs/INFINITY_STYLE.md (the Posture rule's sub-list)
# is read, not trusted: every leaf below is named there, and in a crate it
# names by module (`inf_runtime::{affinity, …}`, `inf_doc::emit`,
# `a::b::c`) the modules the tree allows are exactly the listed ones, each
# way red. Every backticked span is read or refused, never dropped: a leaf
# crate named whole, `crate::path` or `crate::{path, …}`; any other span,
# or one inside a parenthetical (prose), is red.
#
# Scope is asserted (ADR-0106): missing directories, zero roots, a crate
# directory without a root, or a directory the walk cannot read
# (scripts/source_files.py) are failures, never skips.

set -euo pipefail
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
cd "${INF_CHECK_ROOT:-$SCRIPT_DIR/..}"

# The unsafe exception list (ADR-0121) — crate name → the
# roots that carry `deny`. Overridable for the self-test's fixtures.
LEAVES="${INF_UNSAFE_LEAVES-inf-simd inf-alloc inf-fabric inf-runtime inf-doc inf-server inf-probe inf-sim}"

INF_SCRIPT_DIR="$SCRIPT_DIR" INF_UNSAFE_LEAVES="$LEAVES" python3 - <<'PY'
import os, re, sys
from pathlib import Path

sys.path.insert(0, os.environ["INF_SCRIPT_DIR"])
from source_files import WalkError, listing, subdirectories, tree_listing


def walked(listed, *args):
    """A walk's listing, or the scope error: a directory the walk cannot read fails the gate."""
    try:
        return listed(*args)
    except WalkError as err:
        print(f"UNSAFE ROOTS SCOPE ERROR: {err}")
        sys.exit(2)


leaves = set(os.environ["INF_UNSAFE_LEAVES"].split())
attr = re.compile(r"^\s*#!\[(forbid|deny)\(unsafe_code\)\]\s*$", re.M)
inner_allow = re.compile(r"^\s*#!\[allow\(unsafe_code\)\]", re.M)
any_allow = re.compile(r"allow\(unsafe_code\)")
outer_allow_line = re.compile(r"^\s*#\[allow\(unsafe_code\)\]\s*$")
cfg_line = re.compile(r"^\s*#\[cfg\(.*\)\]\s*$")
mod_line = re.compile(r"^\s*(pub(\(\w+\))?\s+)?mod\s+(\w+)\s*[;{]")

errors, roots, denies, allows = [], 0, {}, 0
allowed = {}  # crate (underscored) -> module paths an allow names


def crate_key(name):
    return name.replace("-", "_")


def module_of(src, file):
    """A module file's path from its crate's src/: `a/b.rs` and `a/b/mod.rs` are `a::b`."""
    parts = list(file.relative_to(src).with_suffix("").parts)
    if parts[-1] == "mod":
        parts.pop()
    return "::".join(parts)


MODULE_PATH = r"[a-z][a-z0-9_]*(?:::[a-z][a-z0-9_]*)*"


def style_list(path):
    """The Posture rule's sub-list: its leaf crates named whole, its crates' modules, and each
    span it refuses, as the gate's line (refused, never dropped)."""
    if not path.is_file():
        return None
    lines, inside, items = path.read_text().split("\n"), False, []
    for line in lines:
        if line.startswith("- **Posture**"):
            inside = True
        elif inside and (line.startswith("  - ") or (items and line.startswith("    "))):
            items.append(line.strip())
        elif inside and items:
            break
    if not items:
        return None
    # Split on backticks: even pieces are prose (their parentheses counted), odd ones spans.
    pieces = " ".join(items).split("`")
    whole, modules, unread, depth = set(), {}, [], 0
    if len(pieces) % 2 == 0:
        unread.append(f"UNSAFE LIST ENTRY UNREAD: `{pieces.pop()} in {path}: a span never closed")
    for at, piece in enumerate(pieces):
        if at % 2 == 0:
            depth = max(0, depth + piece.count("(") - piece.count(")"))
            continue
        if depth:
            unread.append(f"UNSAFE LIST ENTRY IN A PARENTHETICAL: `{piece}` in {path}: prose, write it without backticks")
            continue
        scoped = re.fullmatch(rf"([a-z][a-z0-9_]*)::(?:\{{([^{{}}]*)\}}|({MODULE_PATH}))", piece)
        if scoped:
            names = [n.strip() for n in scoped.group(2).split(",")] if scoped.group(3) is None else [scoped.group(3)]
            bad = [n for n in names if not re.fullmatch(MODULE_PATH, n)]
            if bad:
                unread.append(f"UNSAFE LIST ENTRY UNREAD: `{piece}` in {path}: {bad} are no module paths")
            else:
                modules.setdefault(scoped.group(1), set()).update(names)
        elif re.fullmatch(r"[a-z][a-z0-9_-]*", piece) and crate_key(piece) in {crate_key(n) for n in leaves}:
            whole.add(crate_key(piece))
        else:
            unread.append(f"UNSAFE LIST ENTRY UNREAD: `{piece}` in {path}: neither a leaf crate nor "
                          "`crate::path` / `crate::{path, …}`")
    return whole, modules, unread
for top in [Path("crates"), Path("bins"), Path("tests")]:
    if not top.is_dir():
        errors.append(f"UNSAFE ROOTS SCOPE: missing {top}")
        continue
    for crate in walked(subdirectories, top):
        src = crate / "src"
        if not (crate / "Cargo.toml").is_file():
            continue  # not a workspace member (a fixture's excluded dir, a scratch dir)
        if not src.is_dir():
            errors.append(f"UNSAFE ROOTS SCOPE: {crate} has a manifest and no src/")
            continue
        crate_roots = [p for p in [src / "lib.rs", src / "main.rs"] if p.is_file()]
        crate_roots += walked(listing, src / "bin", "*.rs") if (src / "bin").is_dir() else []
        if not crate_roots:
            errors.append(f"UNSAFE ROOTS SCOPE: {crate} has a manifest and no crate root")
            continue
        levels = set()
        for root in crate_roots:
            roots += 1
            text = root.read_text()
            found = attr.findall(text)
            if not found:
                errors.append(f"UNSAFE ROOT UNGOVERNED: {root} carries neither forbid nor deny(unsafe_code)")
                continue
            levels.add(found[0])
            if found[0] == "forbid" and any_allow.search(text):
                errors.append(f"UNSAFE ALLOW UNDER FORBID: {root}")
        if "deny" in levels:
            denies[crate.name] = [r.as_posix() for r in crate_roots]
        # Module-scoped allows only, and only in deny crates.
        declared = set()
        for root in crate_roots:
            lines = root.read_text().split("\n")
            for i, line in enumerate(lines):
                if not outer_allow_line.match(line):
                    if any_allow.search(line) and not line.lstrip().startswith("//"):
                        errors.append(f"UNSAFE ALLOW NOT ON A MOD ITEM: {root}:{i + 1}")
                    continue
                j = i + 1
                while j < len(lines) and (cfg_line.match(lines[j]) or outer_allow_line.match(lines[j])):
                    j += 1
                m = mod_line.match(lines[j]) if j < len(lines) else None
                if not m:
                    errors.append(f"UNSAFE ALLOW NOT ON A MOD ITEM: {root}:{i + 1}")
                    continue
                allows += 1
                declared.add(m.group(3))
                allowed.setdefault(crate_key(crate.name), set()).add(m.group(3))
                if crate.name not in leaves:
                    errors.append(f"UNSAFE ALLOW OUTSIDE THE LEAF LIST: {root}:{i + 1} (crate {crate.name})")
        for file in walked(tree_listing, src, "*.rs"):
            if file in crate_roots:
                continue
            lines = file.read_text().split("\n")
            for i, line in enumerate(lines):
                if not any_allow.search(line) or line.lstrip().startswith("//"):
                    continue
                if inner_allow.match(line) and i < 40:
                    allows += 1  # the log_bytes.rs shape: a whole-file allow at the top
                    allowed.setdefault(crate_key(crate.name), set()).add(module_of(src, file))
                elif outer_allow_line.match(line):
                    j = i + 1
                    while j < len(lines) and (cfg_line.match(lines[j]) or outer_allow_line.match(lines[j])):
                        j += 1
                    inline = mod_line.match(lines[j]) if j < len(lines) else None
                    if inline:
                        allows += 1  # an inline `mod imp { .. }` per target arch
                        path = f"{module_of(src, file)}::{inline.group(3)}"
                        allowed.setdefault(crate_key(crate.name), set()).add(path)
                    else:
                        errors.append(f"UNSAFE ALLOW NOT ON A MOD ITEM: {file}:{i + 1}")
                        continue
                else:
                    errors.append(f"UNSAFE ALLOW NOT ON A MOD ITEM: {file}:{i + 1}")
                    continue
                if crate.name not in leaves:
                    errors.append(f"UNSAFE ALLOW OUTSIDE THE LEAF LIST: {file}:{i + 1} (crate {crate.name})")

for name in sorted(leaves - set(denies)):
    errors.append(f"UNSAFE LEAF LIST STALE: {name} is listed but carries no deny root (a forbid crate leaves the list by ADR)")
for name in sorted(set(denies) - leaves):
    errors.append(f"UNSAFE DENY OUTSIDE THE LEAF LIST: {name} ({', '.join(denies[name])}) — join the list by ADR or drop the unsafe")
if roots == 0:
    errors.append("UNSAFE ROOTS SCOPE: no crate roots found")
style = Path("docs/INFINITY_STYLE.md")
listed = style_list(style)
listed_modules = 0
if listed is None:
    errors.append(f"UNSAFE ROOTS SCOPE: no audited list read from {style} (the Posture rule's sub-list)")
else:
    whole, modules, unread = listed
    errors += unread
    for name in sorted(leaves):
        if crate_key(name) not in whole | set(modules):
            errors.append(f"UNSAFE LEAF NOT IN THE STYLE'S LIST: {name} is named by neither crate nor module in {style}")
    for crate_name, want in sorted(modules.items()):
        have = allowed.get(crate_name, set())
        listed_modules += len(want)
        for path in sorted(have - want):
            errors.append(f"UNSAFE MODULE NOT LISTED: {crate_name}::{path} is allowed and {style} does not list it")
        for path in sorted(want - have):
            errors.append(f"UNSAFE MODULE LIST STALE: {crate_name}::{path} is listed in {style} and no allow names it")
scope = f"{roots} crate roots, {len(denies)} deny crates ({', '.join(sorted(denies)) or 'none'}), {allows} module-scoped allows, {listed_modules} listed modules matched"
if errors:
    print("\n".join(errors))
    print(f"unsafe-roots FAILED: {scope}")
    sys.exit(1)
print(f"unsafe-roots OK: {scope}; every root governed, every `allow(unsafe_code)` a named module of a listed leaf")
PY
