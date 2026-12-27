#!/usr/bin/env bash
# ADR-0144 D3 (absorbs ADR-0125's fn-length ratchet): one ratchet for every
# lint whose backlog is disclosed instead of denied.
#
#   * families: `fn_length` (clippy::too_many_lines at the clippy.toml
#     threshold, every production file), `cast` (the three cast lints) and
#     `arith` (clippy::arithmetic_side_effects) — the last two only on the
#     files docs/lint-scopes.tsv lists at tier `ratchet`;
#   * docs/lint-baseline.tsv is the disclosed backlog, one row per
#     (family, file): `family<TAB>count<TAB>file`. A file above its row is
#     red, a file below its row is red too ("lower the row"), so the number
#     in the docs is always the number in the tree;
#   * "never rises" is judged against approved copies of the table — HEAD,
#     the base branch tip and the table's introducing commit: a family's
#     total above any copy's is red, and a row may rise or appear only on a
#     file git shows as added or renamed against that copy (a split carries
#     its counts; a fix does not buy a violation). Moved rows are printed;
#   * the gates whose limit only comes down (ADR-0270 D3.3) are judged here
#     too: a FALLING id's threshold is at most the least one that any commit
#     reachable from HEAD or the base branch tip held, in whichever
#     *-gates.toml under docs/milestones held the id. A row that is gone, one
#     that is no ceiling, a limit that is no number and a clone without its
#     whole history are red: a CI checkout needs fetch-depth: 0;
#   * one clippy JSON pass per feature set, counted once per span (cargo
#     re-emits a crate's diagnostics per feature set — ADR-0125 A1);
#   * both passes keep their own target directory, `lint-ratchet-<key>` under
#     the checkout's target root (scripts/target-root.sh, ADR-0198 A2): cargo
#     fingerprints clippy's lint arguments, so passes that shared the recipe's
#     target with its `-D warnings` clippy would re-check every member twice
#     on each run, and the key keeps a copied checkout's passes, run alone on
#     the copied target, from reading the original's.
#
# INF_LINT_RATCHET_INPUT=<file> replaces the cargo run with captured
# `--message-format=json` output (the self-test's fixtures).
# INF_LINT_BASE_REF=<ref> names the base branch tip (default origin/main).
# INF_LINT_RATCHET_HOST=<uname -s>: the baseline is recorded on Linux; on
# another host a row whose cfg-gated file never compiled is disclosed.
# INF_CONTAINER_CENSUS=1 (check-lint-scopes.sh's census, which runs these
# passes through here): stdout carries the census's table alone, this
# ratchet's report goes to stderr, and its red verdict does not stop the
# census — with fixture input too, which then stands for the passes.

set -euo pipefail
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
cd "${INF_CHECK_ROOT:-$SCRIPT_DIR/..}"
CENSUS=${INF_CONTAINER_CENSUS:-0}
if [ "$CENSUS" = 1 ]; then
    exec 3>&1 1>&2
fi
work=$(mktemp -d)
trap '[ -n "$work" ] && [ -d "$work" ] && rm -rf "$work"' EXIT

LINTS="-W clippy::too_many_lines -W clippy::cast_possible_truncation -W clippy::cast_sign_loss -W clippy::cast_possible_wrap -W clippy::arithmetic_side_effects --force-warn clippy::disallowed_methods --force-warn clippy::disallowed_types"
# shellcheck source=target-root.sh
. "$SCRIPT_DIR/target-root.sh"
if [ -n "${INF_LINT_RATCHET_INPUT:-}" ]; then
    cp "$INF_LINT_RATCHET_INPUT" "$work/clippy.json"
else
    target_root_setup "$(pwd -P)" ||
        { echo "LINT-RATCHET SCOPE ERROR: scripts/target-root.sh gave no target root"; exit 1; }
    TARGET_DIR=$(target_root_kept lint-ratchet)
    if ! grep -Eq '^too-many-lines-threshold *= *70$' clippy.toml; then
        echo "LINT-RATCHET SCOPE ERROR: clippy.toml does not pin too-many-lines-threshold = 70"
        exit 1
    fi
    # The simulator's lib only builds under its `dst` feature (ADR-0107).
    # shellcheck disable=SC2086
    {
        cargo clippy --workspace --exclude inf-sim --lib --bins --message-format=json \
            --target-dir "$TARGET_DIR" -- $LINTS &&
        cargo clippy -p inf-sim --features dst --lib --bins --message-format=json \
            --target-dir "$TARGET_DIR" -- $LINTS
    } >"$work/clippy.json" 2>"$work/clippy.err" || {
        tail -n 40 "$work/clippy.err"
        echo "LINT-RATCHET SCOPE ERROR: cargo clippy failed"
        exit 1
    }
fi

verdict=0
INF_BASELINE="${INF_LINT_BASELINE:-docs/lint-baseline.tsv}" \
INF_SCOPES="${INF_LINT_SCOPES:-docs/lint-scopes.tsv}" \
INF_BASE_REF="${INF_LINT_BASE_REF:-origin/main}" \
INF_HOST="${INF_LINT_RATCHET_HOST:-$(uname -s)}" \
INF_SCRIPT_DIR="$SCRIPT_DIR" \
python3 -B - "$work/clippy.json" <<'PY' || verdict=$?
import json
import math
import os
import re
import subprocess
import sys
import tomllib
from collections import Counter

sys.path.insert(0, os.environ["INF_SCRIPT_DIR"])
import lint_scope_table as scope_table
import source_files

BASELINE, SCOPES = os.environ["INF_BASELINE"], os.environ["INF_SCOPES"]
BASE_REF, HOST = os.environ["INF_BASE_REF"], os.environ["INF_HOST"]
SELF = "scripts/check-lint-ratchet.sh"
FAMILY = {
    "clippy::too_many_lines": "fn_length",
    "clippy::cast_possible_truncation": "cast",
    "clippy::cast_sign_loss": "cast",
    "clippy::cast_possible_wrap": "cast",
    "clippy::arithmetic_side_effects": "arith",
}
PATH = re.compile(r"^(crates|bins|tests)/[^\t ]+\.rs$")
GATES = "docs/milestones"
# The gates whose limit only comes down (ADR-0270 D3.3). One way leads up: a superseding ADR,
# its number put beside the id here ("ADR-0000"). From then on the commits whose own copy of
# this script names that ADR beside the id judge it, and the older ones no more.
FALLING = {
    "idx_pair_ns_1": None,
    "idx_pair_ns_4": None,
}
errors, notes = [], []


def scope_error(msg):
    print(f"LINT-RATCHET SCOPE ERROR: {msg}")
    sys.exit(1)


def git(*args):
    return subprocess.run(["git", *args], capture_output=True, text=True)


def parse_baseline(text, label, strict):
    rows = {}
    for n, line in enumerate(text.split("\n"), 1):
        if not line.strip() or line.startswith("#"):
            continue
        cols = line.split("\t")
        ok = (
            len(cols) == 3
            and cols[0] in set(FAMILY.values())
            and re.fullmatch(r"[1-9][0-9]*", cols[1])
            and PATH.match(cols[2])
        )
        if not ok:
            if strict:
                scope_error(f"malformed baseline row {label}:{n}: {line}")
            continue
        key = (cols[0], cols[2])
        if key in rows and strict:
            scope_error(f"{label} lists {cols[0]} {cols[2]} twice")
        rows[key] = int(cols[1])
    return rows


# ---- which (scope, family) ratchets (docs/lint-scopes.tsv — read through
# the one parser the scope gate uses). An item scope is its function's lines.
if not os.path.isfile(SCOPES):
    scope_error(f"{SCOPES} is missing")
scopes_tbl = scope_table.load(SCOPES)
if scopes_tbl.errors:
    scope_error(scopes_tbl.errors[0])
spans = {}  # file -> [(first line, last line, {family: tier})]; whole file = (1, inf)
for (file, item), fams in sorted(scopes_tbl.scopes.items()):
    first, last = 1, float("inf")
    if item:
        if not os.path.isfile(file):
            scope_error(f"{SCOPES}: `{file}` does not exist")
        lines = open(file, encoding="utf-8", errors="replace").read().split("\n")
        found = scope_table.locate_item(lines, item)
        if isinstance(found, str):
            scope_error(f"{SCOPES}: `{file}::{item}`: {found}")
        _, first, last = found
    spans.setdefault(file, []).append((first, last, fams))


def tier_of(family, file, line):
    for first, last, fams in spans.get(file, ()):
        if first <= line <= last:
            return fams[family]
    return None


# ---- count, once per span
sites, denied_sites, finished = set(), set(), False
for raw in open(sys.argv[1], encoding="utf-8"):
    try:
        msg = json.loads(raw)
    except ValueError:
        continue
    if msg.get("reason") == "build-finished":
        finished = finished or bool(msg.get("success"))
    if msg.get("reason") != "compiler-message":
        continue
    d = msg["message"]
    family = FAMILY.get((d.get("code") or {}).get("code"))
    if family is None:
        continue
    for sp in d["spans"]:
        if sp.get("is_primary"):
            f = sp["file_name"]
            tier = "ratchet" if family == "fn_length" else tier_of(family, f, sp["line_start"])
            if tier == "ratchet":
                sites.add((family, f, sp["line_start"], sp["column_start"]))
            elif tier == "deny":
                denied_sites.add((family, f, sp["line_start"]))
if not finished:
    scope_error("clippy reported no completed build — no count is not a clean count")
counts = Counter((fam, f) for fam, f, _, _ in sites)
for fam, f, line in sorted(denied_sites):
    errors.append(f"{f}:{line} has a {fam} site in a scope {SCOPES} denies — a row cannot buy it")

# ---- tree vs the working table, both directions
if not os.path.isfile(BASELINE):
    scope_error(f"{BASELINE} is missing")
table = parse_baseline(open(BASELINE, encoding="utf-8").read(), BASELINE, True)
for key, n in sorted(counts.items()):
    base = table.get(key)
    if base is None:
        errors.append(f"{key[1]} has {n} {key[0]} site(s) and no baseline row — fix them")
    elif n > base:
        errors.append(f"{key[1]} has {n} {key[0]} site(s), baseline {base} — fix the new one, never raise the row")
    elif n < base:
        errors.append(f"{key[1]} has {n} {key[0]} site(s), baseline {base} — lower the row in {BASELINE} to {n}")
skipped = 0
for key, base in sorted(table.items()):
    if key not in counts:
        if HOST == "Linux":
            errors.append(f"{key[1]} has no {key[0]} site, baseline {base} — delete the row in {BASELINE}")
        else:
            notes.append(f"{key[1]} ({key[0]} {base}) not compiled on {HOST}")
            skipped += 1

# ---- the working table vs its approved copies
if git("rev-parse", "--git-dir").returncode != 0:
    scope_error("not a git repository — the approved copies cannot be read")
intro = git("log", "--diff-filter=A", "--format=%H", "--", BASELINE).stdout.split()
copies = [("HEAD", "HEAD"), ("base tip", BASE_REF)]
copies += [("introducing commit", intro[-1])] if intro else []
totals = Counter()
for (fam, _), n in table.items():
    totals[fam] += n
moved = set()
for label, ref in copies:
    if git("rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}").returncode != 0:
        if label == "base tip":
            errors.append(f"SCOPE: base ref `{ref}` does not resolve (fetch it; CI needs fetch-depth: 0)")
        continue
    shown = git("show", f"{ref}:{BASELINE}")
    if shown.returncode != 0:
        if git("cat-file", "-e", f"{ref}:{SELF}").returncode == 0:
            errors.append(f"{label} ({ref}) has the gate and no {BASELINE} — a deleted table is not a bootstrap")
        else:
            notes.append(f"{label} predates the gate (bootstrap)")
        continue
    approved = parse_baseline(shown.stdout, label, False)
    approved_totals = Counter()
    for (fam, _), n in approved.items():
        approved_totals[fam] += n
    for fam in sorted(totals):
        if totals[fam] > approved_totals[fam]:
            errors.append(f"{fam} total {totals[fam]} exceeds the {label}'s {approved_totals[fam]} — the backlog only shrinks")
    fresh = {}
    for line in git("diff", "--name-status", "-M", ref, "--").stdout.split("\n"):
        cols = line.split("\t")
        if len(cols) == 3 and cols[0].startswith("R"):
            fresh[cols[2]] = cols[1]
        elif len(cols) == 2 and cols[0] == "A":
            fresh[cols[1]] = None
    for (fam, f), n in sorted(table.items()):
        was = approved.get((fam, f), approved.get((fam, fresh.get(f)), 0))
        if n > was:
            if f in fresh:
                moved.add(f"{fam} {f} ({was} → {n})")
            else:
                errors.append(f"{fam} row of {f} rose {was} → {n} against the {label} on a file that is neither added nor renamed — a fix does not buy a violation")

# ---- the limits that only come down vs every commit that held one
def limits(text, label):
    """(id, threshold) of each FALLING row in one gates file's text. A text that names an id and
    does not parse, or gives it no finite number, is an error: its limit is unknown, not absent."""
    if not any(name in text for name in FALLING):
        return []
    try:
        rows = tomllib.loads(text).get("gate", [])
    except tomllib.TOMLDecodeError as err:
        errors.append(f"{label} names a falling limit and does not parse: {err}")
        return []
    if '"""' in text or "'''" in text:  # inf-bench reads it a line at a time, a string's lines too
        errors.append(f"{label} names a falling limit and holds a string of several lines, whose lines the harness reads as fields")
    found = []
    for row in rows:
        name, value = row.get("id"), row.get("threshold")
        if name not in FALLING:
            continue
        if row.get("comparator") not in ("<=", "<"):
            errors.append(f"{label}: {name} is compared by {row.get('comparator')!r}, and a limit that only comes down is a ceiling")
        if type(value) in (int, float) and math.isfinite(value):
            found.append((name, value))
        else:
            errors.append(f"{label}: the threshold of {name} is {value!r}, not a number")
    return found


def judges(commit, name):
    """Whether this commit's copy holds the id down: all do, until an ADR stands beside it."""
    adr = FALLING[name]
    return adr is None or f'"{name}": "{adr}"' in git("show", f"{commit}:{SELF}").stdout


if git("rev-parse", "--is-shallow-repository").stdout.strip() != "false":
    errors.append("SCOPE: a shallow clone holds a part of the history and reads as all of it (git fetch --unshallow; CI needs fetch-depth: 0)")
tree = {}
for path in source_files.tree_listing(GATES, "*-gates.toml") if os.path.isdir(GATES) else []:
    for name, value in limits(path.read_text(encoding="utf-8"), str(path)):
        if name in tree:
            errors.append(f"{path}: {name} has a second row — which one binds is unknown")
        tree[name] = max(value, tree.get(name, value))
tips = [ref for ref in ("HEAD", BASE_REF) if git("rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}").returncode == 0]
# Without --full-history git leaves out the side of a merge whose file the merge did not take.
walked = git("log", "--full-history", "--format=%H", *tips, "--", GATES)
if walked.returncode != 0:
    scope_error(f"the history of {GATES} cannot be read: {walked.stderr.strip()}")
commits = list(dict.fromkeys(tips + walked.stdout.split()))
copies_read, least = {}, {}  # blob -> its limits; id -> (its least limit, the commit that held it)
for commit in commits:
    listed = git("ls-tree", "-r", commit, f"{GATES}/")
    if listed.returncode != 0:
        scope_error(f"{commit}:{GATES} cannot be read: {listed.stderr.strip()}")
    for line in listed.stdout.splitlines():
        blob, path = line.split()[2], line.split("\t")[1]
        if not path.endswith("-gates.toml"):
            continue
        if blob not in copies_read:
            shown = git("cat-file", "blob", blob)
            if shown.returncode != 0:
                scope_error(f"{commit}:{path} cannot be read: {shown.stderr.strip()}")
            copies_read[blob] = limits(shown.stdout, f"{commit[:12]}:{path}")
        for name, value in copies_read[blob]:
            if judges(commit, name) and value < least.get(name, (math.inf,))[0]:
                least[name] = (value, commit[:12])
for name in FALLING:
    if name not in least:
        notes.append(f"{name}: " + (f"a first row, {tree[name]:g}" if name in tree else "no row, and no commit held one"))
    elif name not in tree:
        errors.append(f"{name} has no row in {GATES}, and {least[name][1]} held one at {least[name][0]:g} — a limit is not dropped")
    elif tree[name] > least[name][0]:
        errors.append(f"{name}'s limit is {tree[name]:g}, and {least[name][1]} held {least[name][0]:g} — it only comes down; the way up is a superseding ADR's number beside the id in {SELF}")

if errors:
    for e in errors:
        print(f"LINT-RATCHET violation: {e}")
    print(f"lint-ratchet FAILED: {len(errors)} violation(s)")
    sys.exit(1)
scope = ", ".join(f"{fam} {totals[fam]} in {sum(1 for k in table if k[0] == fam)} file(s)" for fam in sorted(totals))
print(f"lint-ratchet OK: {scope or 'no backlog'} (the baseline backlog); {len(scopes_tbl.families('ratchet'))} (scope, family) ratcheted, {len(scopes_tbl.families('deny'))} denied; {len([n for n in FALLING if n in tree])} of {len(FALLING)} falling limits held, over {len(copies_read)} copies in {len(commits)} commits")
for m in sorted(moved):
    print(f"    moved: {m}")
for n in notes:
    print(f"    note: {n}")
PY

# The compiler exposes suppressed API calls in these same two passes. Their
# exact classes/scopes have one audit, shared with the ordinary scope gate.
if [ "$CENSUS" = 1 ]; then
    INF_LINT_API_DIAGNOSTICS="$work/clippy.json" "$SCRIPT_DIR/check-lint-scopes.sh" >&3
    exit 0
fi
[ "$verdict" -eq 0 ] || exit "$verdict"
if [ -z "${INF_LINT_RATCHET_INPUT:-}" ]; then
    INF_LINT_API_DIAGNOSTICS="$work/clippy.json" "$SCRIPT_DIR/check-lint-scopes.sh"
fi
