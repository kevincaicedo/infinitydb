#!/usr/bin/env bash
# The tests run under cargo-nextest, one process a test (ADR-0200 D1), so a
# static lock inside a test target no longer keeps that target's tests apart.
# Each isolation rule has one owner per runner, and this gate pairs them
# (ADR-0207 D1-D3): the lock or marker in the source for `cargo test`, an
# override in .config/nextest.toml for nextest; a long test's marker and its
# override give it an early start. It also holds the install rule (ADR-0200
# D4), two oracle scans (ADR-0200 D7) and the clock rule (ADR-0240 D2). Red,
# each with its file and line:
#
#   config   a key outside this list: the top level holds `nextest-version =
#            { required = "<x.y.z>" }`, `[test-groups]` and `[profile.default]`
#            only; a group is `{ max-threads = 1 }`; the profile holds
#            `leak-timeout = { period = "100ms", result = "fail" }` and its
#            overrides only; an override is `filter`, `priority` and one of
#            three shapes: `threads-required = "num-test-threads"` (a run-alone
#            one, priority -100), `test-group` (a group's, priority 50) or
#            nothing more (a long one, below). Each value is a string but the
#            priority, an integer, and every run-alone override comes before
#            every group's (nextest takes each setting from the first override
#            that matches, and queues by priority, then in list order). So no
#            filter, retry or timeout setting narrows or softens a run.
#   filter   one of `binary_id(<package>)`, `binary_id(<package>::<test
#            target>)`, `binary_id(<package>::bin/<name>)` or
#            `package(<package>)`, optionally `& test(=<name>)`, naming a
#            package and a target `cargo metadata` lists; a long override's is
#            a `binary_id(…) & test(=<name>)`, one test.
#   lock     a `static` whose type names Mutex, RwLock or Condvar, in a .rs
#            file under crates/, bins/ or tests/, carries on the comment line
#            above it (attributes between) `nextest-group: <group>` or
#            `nextest-in-process: <reason>`. A group marker's group exists, and
#            a group override selects every test binary that holds the lock:
#            each that compiles the file (its root, or a file it includes by
#            `mod` or `#[path]`) and, for a library's file, each test binary of
#            its package and of every workspace package that links it (through
#            normal dependencies, then one normal or dev edge). Every group is
#            named by a marker, and each binary a group override selects holds a
#            lock marked with that group.
#   alone    a test target or one test that must run alone in its lane
#            carries `nextest-alone: <reason>` in its file's leading comments
#            or on the comments above its `#[test]`, and the reason gives its
#            time in seconds ("3.5 s"): each such test adds that time to every
#            run. A run-alone override selects each marked target or test, and
#            selects nothing unmarked.
#   long     a test of 15 s or more at the box's 10 test threads, run neither
#            alone nor in a group, may carry `nextest-long: <n> s` on the
#            comments above its `#[test]`, n an integer of 15 or more: its
#            time. A long override selects each marked test at priority n, 49
#            at most, under a group's 50: each chain starts with the line and
#            the long tests take the other slots, the longest first; the
#            run-alone tests start once all of them ended. It selects nothing
#            unmarked and no test another override selects, so the first match
#            never gives a test two shapes. A long test's start order changes
#            no verdict, so no rule here reads a test's time: a missing or
#            stale marker costs seconds, and review holds it.
#   install  a `cargo install` of cargo-nextest in .github/workflows names
#            `--locked` and `--version` with the floor of `nextest-version`, and
#            each job that runs `cargo nextest` has one (a comment is none).
#   oracle   no file of an integration-test target names statvfs, statfs,
#            f_bavail or f_bfree, and no library file such a target links reads
#            one in code (its comments may name them): free space is every
#            process's, so a test reads what its own process holds (D7). A
#            file system's type is no free space and no process moves it: a
#            library's reads of one are a row of TYPE_READS, its lines counted;
#            a row names such a file that an integration test links.
#   stall    a .rs file under bins/*/tests/, crates/*/tests/ or tests/ that
#            names MEM-BUDGET outside its comments states TAIL-STALL-TIMEOUT
#            (the key as a string literal of its own, `b"TAIL-STALL-TIMEOUT"`)
#            or carries `nextest-stall-default: <reason>` in its leading
#            comments: a tiered namespace's stall bound is a hang bound the
#            test states, or the reason says why no write of the file can park
#            (D7).
#   clock    a file of an integration-test target, or a file such a target
#            compiles, bins/infinityd/tests/support/hang.rs aside: a wait
#            position takes a `Deadline`'s `.left()` or `hang::HANG`, and any
#            other argument there is red unless a `nextest-clock: <reason>`
#            marker on the comment line above binds it as a poll's interval
#            inside a loop a `Deadline` bounds. A wait position is the
#            argument of `set_read_timeout(`, `set_write_timeout(`,
#            `recv_timeout(` or `wait_timeout(`, the second of
#            `connect_timeout(` and `wait_timeout_while(`, the right side of a
#            comparison with `.duration_since(` an `Instant`, the right side of a `+` or `.checked_add(` on
#            `Instant::now()`, on a name a `let` binds to it or on a call of a
#            function of the file that returns `Instant`, and the right side of
#            a comparison with `.elapsed()`. Red too unless marked: a
#            `for _ in 0..` loop whose body sleeps (a deadline spelled as a
#            count of naps), a literal
#            but 0 as the milliseconds of a `libc::poll(`, a `const`
#            or `static` of type `Duration`, a `Deadline::subject(`, and the
#            value after a `--shutdown-timeout-ms` or `TAIL-STALL-TIMEOUT`
#            literal of its own, on its line or the next, in any form (a
#            literal, a name, a call) but one that names
#            `hang::STOP_DEADLINE_MS` or `hang::STALL_MS`. A marked
#            `Deadline::subject(` or stop value sits in a test or target that
#            carries `nextest-alone` (ADR-0200 D7: a bound that is its test's
#            subject runs alone); a marked stall value's reason begins
#            `provokes`. A stated stall value is `hang::STALL_MS`, or a literal
#            under a `nextest-clock: provokes ...` marker; any other name or
#            call after a `TAIL-STALL-TIMEOUT` literal is red. So no value a
#            caller picks passes through a helper, and the scan reads no
#            function's extent. A string literal naming a field whose name ends
#            in a time unit, `_ns`, `_us`, `_ms` or `_secs`, before an optional
#            `_max`, `_min` or `_p` and digits (the style's units-last names),
#            is red unless a `nextest-clock: <reason>` marker binds it. The
#            reason says why it is no wall-clock bound: printed; an engagement
#            above zero; an order; an identity among the product's own times; a
#            namespace's `ns` (the style's abbreviation). A marker whose
#            reason says `subject`, of whatever form, is a subject bound too,
#            and its test runs alone. A
#            name a `let` binds to `.elapsed()` (alone or with a conversion:
#            `.as_secs_f64()`, `.as_millis()`) in the file, on either side of
#            `<`, `<=`, `>` or `>=`, is red unless a `nextest-clock: <reason>`
#            marker binds the comparison's line. A wait takes `hang::Deadline`
#            or `hang::HANG`, a stated value `hang::STOP_DEADLINE_MS` or
#            `hang::STALL_MS` (ADR-0240 D2). Whether a marked bound is the
#            test's subject is review's: no text scan decides it. Review's too,
#            as the scan does not read them (ADR-0240 D2): a deadline from
#            `SystemTime`, from an `Instant` held in a field, a parameter or a
#            tuple, or by `checked_sub`, `.add(` or `.lt(`; `park_timeout`; a
#            `poll(` imported by name, or given a name; a counted loop whose
#            counter is named; one sleep before the verdict; a stop flag passed
#            through a `let`; and a type or an alias in `Deadline`'s place.
#   marker   the markers are six words, `nextest-group`, `nextest-in-process`,
#            `nextest-alone`, `nextest-stall-default`, `nextest-long` and
#            `nextest-clock`, each a
#            `//` comment line of its own; a comment that starts like one in
#            another spelling, or with `nextest` then `-`, `_` or `.` and any
#            other word, is red. Every marker binds what its rule names; one
#            that binds nothing is stale.
#
# Whether an assertion's input is box-wide, or a stated bound a hang bound,
# is a property of the program that no text scan decides: review holds it.
# The source scan reads comments and string literals as blank, follows
# `mod` and `#[path]` from each target's root as rustc resolves them, and
# reads each file once. Scope failures exit 2: no config, no `cargo
# metadata`, no test binary, no .rs file, a `mod` that resolves to no file,
# no workflow, no cargo-nextest install in any workflow. INF_CHECK_ROOT names another checkout (the self-test's
# fixtures).
#
# `--print-alone` prints the run-alone overrides' filters as this gate parses
# them, one a line, `<binary id>|<package>|<test>` (the binary id empty for a
# `package(…)` filter, the package empty for a `binary_id(…)` one, the test
# empty when the filter names none), and judges nothing else: the canary lane
# schedules by them. A run-alone filter in none of the forms is a scope error
# there, as a missing or unreadable config is.
set -euo pipefail
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
cd "${INF_CHECK_ROOT:-$SCRIPT_DIR/..}"

INF_SCRIPT_DIR="$SCRIPT_DIR" exec python3 -I - "$@" <<'PY'
import json
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

sys.path.insert(0, os.environ["INF_SCRIPT_DIR"])
from source_files import WalkError, git_listing, listing, present

NAME = "nextest-config"
CONFIG = Path(".config/nextest.toml")
# A run-alone test starts once every other test has ended (ADR-0207 A1): at a line's start its clock
# reads the disk still writing what the line has linked.
ALONE_PRIORITY = -100
GROUP_PRIORITY = 50
# A long test starts at the line's start, with the groups' chains.
LONG_PRIORITY_MAX = GROUP_PRIORITY - 1
LONG_MIN_S = 15
LONG_SECONDS = re.compile(r"([1-9][0-9]*) s")
ALL_THREADS = "num-test-threads"
LEAK = {"period": "100ms", "result": "fail"}
SECONDS = re.compile(r"(?<![\w.])[0-9]+(?:\.[0-9]+)? s\b")
LOCK_TYPES = re.compile(r"\b(?:Mutex|RwLock|Condvar)\b")
FREE_SPACE = ("statvfs", "statfs", "f_bavail", "f_bfree")
# The library files that ask `fstatfs` for a file system's `f_type` and read no
# figure of it, with the lines of each that name the call or its struct.
TYPE_READS = {"crates/inf-runtime/src/hold.rs": 2}
# A test states a namespace's stall bound as an argument: the key, a literal of its own.
STATES_STALL = re.compile(r'(?<![A-Za-z0-9_])b?"TAIL-STALL-TIMEOUT"')
# A marker is a `//` comment line of its own that starts with its kind and a
# colon; a prose mention later in a comment is no marker. A comment that starts
# like one in any other spelling (no colon, capitals, a doc or block comment,
# beside code, a word outside the six) is red: it would read as a marker and
# bind nothing.
MARKER = re.compile(r"^\s*//(?![/!])\s*nextest-(group|in-process|alone|stall-default|long|clock):(.*)$")
NEAR_MARKER = re.compile(
    r"(?i)^nextest\s*(?:[-_.]\s*\w"
    r"|(?:group|in\s*[-_ ]?\s*process|alone|stall\s*[-_ ]?\s*default|long|clock)\b)"
)
FILTER = re.compile(
    r"^(?:binary_id\((?P<binary>[A-Za-z0-9_-]+(?:::(?:bin/)?[A-Za-z0-9_-]+)?)\)"
    r"|package\((?P<package>[A-Za-z0-9_-]+)\))"
    r"(?: & test\(=(?P<test>[A-Za-z0-9_:]+)\))?$"
)
reds = []


def scope_error(message):
    print(f"{NAME} SCOPE ERROR: {message}")
    sys.exit(2)


def red(message):
    reds.append(f"{NAME}: {message}")


# ---- the config -------------------------------------------------------------
try:
    config = tomllib.loads(CONFIG.read_text(encoding="utf-8"))
except FileNotFoundError:
    scope_error(f"{CONFIG} is missing")
except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as err:
    scope_error(f"cannot read {CONFIG} ({err})")

for key in sorted(set(config) - {"nextest-version", "test-groups", "profile"}):
    red(f"{CONFIG}: top-level key `{key}` is outside the list")
floor = None
version = config.get("nextest-version")
if (isinstance(version, dict) and set(version) == {"required"}
        and isinstance(version["required"], str)
        and re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version["required"])):
    floor = version["required"]
else:
    red(f'{CONFIG}: `nextest-version` is not {{ required = "<x.y.z>" }}')
groups = config.get("test-groups", {})
if not isinstance(groups, dict):
    red(f"{CONFIG}: `test-groups` is not a table")
    groups = {}
for group, value in sorted(groups.items()):
    if value != {"max-threads": 1}:
        red(f"{CONFIG}: test group `{group}` is not {{ max-threads = 1 }}")
profile = config.get("profile", {})
if not isinstance(profile, dict) or set(profile) != {"default"}:
    red(f"{CONFIG}: `profile` holds a profile other than `default`, or none")
default = profile.get("default", {}) if isinstance(profile, dict) else {}
if not isinstance(default, dict):
    default = {}
for key in sorted(set(default) - {"leak-timeout", "overrides"}):
    red(f"{CONFIG}: profile key `{key}` is outside the list")
if default.get("leak-timeout") != LEAK:
    red(f'{CONFIG}: `leak-timeout` is not {{ period = "100ms", result = "fail" }}')
overrides = default.get("overrides", [])
if not isinstance(overrides, list):
    red(f"{CONFIG}: `overrides` is not an array of tables")
    overrides = []

if sys.argv[1:] == ["--print-alone"]:
    for index, entry in enumerate(overrides):
        if not isinstance(entry, dict) or entry.get("threads-required") != ALL_THREADS:
            continue
        match = FILTER.match(str(entry.get("filter", "")))
        if not match:
            scope_error(f"{CONFIG}: run-alone override {index + 1}'s filter "
                        f"{entry.get('filter')!r} is in none of the forms")
        print(f"{match['binary'] or ''}|{match['package'] or ''}|{match['test'] or ''}")
    sys.exit(0)
if sys.argv[1:]:
    scope_error(f"usage: check-nextest-config.sh [--print-alone], not {' '.join(sys.argv[1:])}")

# ---- the workspace's test binaries ------------------------------------------
try:
    metadata = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--offline", "--format-version", "1"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
except OSError as err:
    scope_error(f"cannot run cargo metadata ({err})")
if metadata.returncode:
    scope_error(f"cargo metadata exited {metadata.returncode}: {metadata.stderr.strip()[:300]}")
try:
    packages = json.loads(metadata.stdout)["packages"]
    root = Path.cwd().resolve()
    binaries = {}  # binary id -> (package, root file, kind)
    lib_roots = {}  # package -> the root of the library other targets link
    for package in packages:
        for target in package["targets"]:
            kinds = target["kind"]
            if set(kinds) & {"lib", "rlib", "dylib"}:
                lib_roots[package["name"]] = Path(os.path.normpath(target["src_path"])).relative_to(root)
            if "custom-build" in kinds or not target.get("test", False):
                continue
            if "bin" in kinds:
                binary = f"{package['name']}::bin/{target['name']}"
            elif "test" in kinds:
                binary = f"{package['name']}::{target['name']}"
            elif any(kind.endswith("lib") or kind == "proc-macro" for kind in kinds):
                binary = package["name"]
            else:
                binary = f"{package['name']}::{kinds[0]}/{target['name']}"
            source = Path(os.path.normpath(target["src_path"]))
            binaries[binary] = (package["name"], source.relative_to(root), kinds)
    package_names = {package["name"] for package in packages}
    # Workspace edges a test binary links through: normal and dev, not build.
    depends = {package["name"]: {(dep["name"], dep.get("kind")) for dep in package["dependencies"]
                                 if dep["name"] in package_names and dep.get("kind") != "build"}
               for package in packages}
except (ValueError, KeyError, TypeError) as err:
    scope_error(f"invalid cargo metadata ({err})")
if not binaries:
    scope_error("cargo metadata lists no test binary")


def selects(match):
    """The binary ids a parsed filter selects."""
    if match["package"]:
        return {b for b, (package, _, _) in binaries.items() if package == match["package"]}
    return {match["binary"]} & set(binaries)


parsed = []  # (index, kind, selected ids, test or None, group or None)
for index, entry in enumerate(overrides):
    where = f"{CONFIG}: override {index + 1}"
    if not isinstance(entry, dict):
        red(f"{where} is not a table")
        continue
    keys = set(entry)
    wrong = [key for key in sorted(keys & {"filter", "test-group", "threads-required"})
             if not isinstance(entry[key], str)]
    if "priority" in entry and (type(entry["priority"]) is not int):
        wrong.append("priority")
    if wrong:
        red(f"{where}: {', '.join(wrong)} has the wrong type (a string each; priority an integer)")
        continue
    if keys == {"filter", "priority"}:
        kind = "long"
    elif keys == {"filter", "test-group", "priority"}:
        kind = "group"
        if entry["test-group"] not in groups:
            red(f"{where} names test group `{entry['test-group']}`, which [test-groups] lacks")
        if entry["priority"] != GROUP_PRIORITY:
            red(f"{where}: a group's override sets priority {GROUP_PRIORITY}, not {entry['priority']}")
    elif keys == {"filter", "threads-required", "priority"}:
        kind = "alone"
        if entry["threads-required"] != ALL_THREADS:
            red(f'{where}: `threads-required` is not "{ALL_THREADS}"')
        if entry["priority"] != ALONE_PRIORITY:
            red(f"{where}: a run-alone override sets priority {ALONE_PRIORITY}, not {entry['priority']}")
    else:
        red(f"{where} holds keys {sorted(keys)}: a group's is filter, test-group, priority; "
            "a run-alone one's filter, threads-required, priority; a long one's filter, priority")
        continue
    match = FILTER.match(entry["filter"])
    if not match:
        red(f"{where}: filter {entry['filter']!r} is in none of the forms")
        continue
    if match["package"] and match["package"] not in package_names:
        red(f"{where}: filter names package `{match['package']}`, which cargo metadata lacks")
        continue
    if match["binary"] and match["binary"] not in binaries:
        red(f"{where}: filter names test binary `{match['binary']}`, which cargo metadata lacks")
        continue
    if kind == "long" and not (match["binary"] and match["test"]):
        red(f"{where}: a long override's filter is one test, `binary_id(…) & test(=<name>)`, "
            f"not {entry['filter']!r}")
        continue
    parsed.append((index, kind, selects(match), match["test"], entry.get("test-group")))
alone_at = [index for index, kind, *_ in parsed if kind == "alone"]
group_at = [index for index, kind, *_ in parsed if kind == "group"]
if alone_at and group_at and max(alone_at) > min(group_at):
    red(f"{CONFIG}: run-alone override {max(alone_at) + 1} comes after group override "
        f"{min(group_at) + 1}; every run-alone override comes first")
for index, kind, chosen, wanted, _ in parsed:
    for other, _, theirs, their_test, _ in parsed if kind == "long" else ():
        if other != index and chosen & theirs and their_test in (None, wanted):
            red(f"{CONFIG}: long override {index + 1} selects `{min(chosen)}` test `{wanted}`, "
                f"which override {other + 1} also selects: a test takes one shape")


# ---- the sources --------------------------------------------------------------
STRIP = re.compile(r"//|/\*|(?<![A-Za-z0-9_])[bc]?r#*\"|\"|'")
CHAR = re.compile(r"'(?:[^'\\\n]|\\(?:[nrt\\0'\"]|x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]{1,6}\}))'")


def blank(text):
    return re.sub(r"[^\n]", " ", text)


def strip(text, keep_strings=False, comments=None, strings=None):
    """The text with comments and the insides of literals blanked, offsets kept;
    with `keep_strings`, comments only. Each comment's span (start, end, token)
    goes to `comments` and each string literal's to `strings` when one is given."""
    out, at = [], 0
    while True:
        found = STRIP.search(text, at)
        if not found:
            out.append(text[at:])
            return "".join(out)
        start, token = found.start(), found.group()
        out.append(text[at:start])
        if token == "//":
            end = text.find("\n", start)
            end = len(text) if end < 0 else end
        elif token == "/*":
            depth, end = 1, start + 2
            while depth and end < len(text):
                if text.startswith("/*", end):
                    depth, end = depth + 1, end + 2
                elif text.startswith("*/", end):
                    depth, end = depth - 1, end + 2
                else:
                    end += 1
        elif token == "'":
            char = CHAR.match(text, start)
            if not char:  # a lifetime or a label
                out.append("'")
                at = start + 1
                continue
            end = char.end()
        elif token == '"':
            end = start + 1
            while end < len(text) and text[end] != '"':
                end += 2 if text[end] == "\\" else 1
            end = min(end + 1, len(text))
        else:  # a raw string: r"…", r#"…"#, with a b or c prefix
            close = '"' + "#" * token.count("#")
            end = text.find(close, found.end())
            end = len(text) if end < 0 else end + len(close)
        is_comment = token in ("//", "/*")
        if is_comment and comments is not None:
            comments.append((start, end, token))
        if not is_comment and token != "'" and strings is not None:
            strings.append((start, end, token))
        out.append(text[start:end] if keep_strings and not is_comment else blank(text[start:end]))
        at = end


class Source:
    """One .rs file, read once: its lines, its code with comments and literals
    blanked, its text with comments blanked, its comments, the inline module
    path at each line, and its `mod <name>;` declarations."""

    def __init__(self, path):
        self.path = path
        self.text = path.read_text(encoding="utf-8", errors="replace")
        self.raw = self.text.split("\n")
        spans, self.strings = [], []
        self.blanked = strip(self.text, comments=spans, strings=self.strings)
        self.code = self.blanked.split("\n")
        self.uncommented = strip(self.text, keep_strings=True)
        self.comments = [(self.text.count("\n", 0, start), token, self.text[start + 2:end])
                         for start, end, token in spans]  # (line index, token, the text after it)
        self.inline = []  # the inline module path at each line's start
        self.declared = []  # (line index, inline path, name, #[path] or None)
        frames, depth = [], 0
        for number, line in enumerate(self.code):
            self.inline.append(tuple(name for name, _ in frames))
            opened = re.search(r"(?:^|[^\w])mod\s+([A-Za-z_]\w*)\s*\{", line)
            declared = re.search(r"(?:^|[^\w])mod\s+([A-Za-z_]\w*)\s*;", line)
            if declared:
                path = self.path_attribute(number)
                self.declared.append((number, self.inline[-1], declared.group(1), path))
            if opened:
                before = line[:opened.end()]
                depth += before.count("{") - before.count("}")
                frames.append((opened.group(1), depth))
                rest = line[opened.end():]
                depth += rest.count("{") - rest.count("}")
            else:
                depth += line.count("{") - line.count("}")
            while frames and frames[-1][1] > depth:
                frames.pop()

    def is_comment(self, number):
        return self.code[number].strip() == "" and self.raw[number].strip().startswith("//")

    def attribute_above(self, number):
        """The first line of the attribute that ends on `number`, or None."""
        code = self.code[number].strip()
        if code.startswith("#[") and code.count("[") == code.count("]"):
            return number
        if not code.endswith("]"):
            return None
        for up in range(number - 1, max(number - 30, -1), -1):
            if self.code[up].strip().startswith("#["):
                return up
        return None

    def path_attribute(self, number):
        """`#[path = "…"]` on the declaration's line or the attributes above it."""
        found = re.search(r'#\s*\[\s*path\s*=\s*"([^"]+)"\s*\]', self.raw[number])
        up = number - 1
        while not found and up >= 0:
            if self.is_comment(up):
                up -= 1
                continue
            first = self.attribute_above(up)
            if first is None:
                break
            found = re.search(r'#\s*\[\s*path\s*=\s*"([^"]+)"\s*\]', " ".join(self.raw[first:up + 1]))
            up = first - 1
        return found.group(1) if found else None

    def attribute_end(self, number):
        """The last line of the attribute that starts on `number`: where its
        brackets, counted from its first line, balance (an attribute spans
        lines, `#![allow(\\n…\\n)]`), or the file's last line."""
        end, balance = number, 0
        while True:
            balance += self.code[end].count("[") - self.code[end].count("]")
            if balance <= 0 or end + 1 >= len(self.code):
                return end
            end += 1

    def leading(self):
        """The line numbers of the file's leading block: comments, blank lines and
        inner attributes before its first item."""
        number, block = 0, []
        while number < len(self.raw):
            code = self.code[number].strip()
            if code == "":
                block.append(number)
                number += 1
            elif code.startswith("#!["):
                end = self.attribute_end(number)
                block.extend(range(number, end + 1))
                number = end + 1
            else:
                break
        return set(block)


sources = {}


def source(path):
    if path not in sources:
        sources[path] = Source(path)
    return sources[path]


# git_listing (scripts/source_files.py): a directory git cannot open fails the gate, never a
# shorter listing.
try:
    listed = git_listing("ls-files", "-co", "--exclude-standard", "-z", "--", "crates", "bins",
                         "tests").decode().split("\0")
except WalkError as err:
    scope_error(f"git cannot list the sources ({err})")
# A listed file is kept when it is there (present: a file it cannot stat is a scope error, not
# a file gone from the work tree).
try:
    rust_files = sorted(Path(name) for name in listed if name.endswith(".rs") and present(name))
except WalkError as err:
    scope_error(f"git lists a source it cannot read ({err})")
if not rust_files:
    scope_error("git lists no .rs file under crates/, bins/ or tests/")

unresolved = []  # each `mod` declaration that resolves to no file


def walk(root_file):
    """Every file a crate root compiles, by `mod` and `#[path]`, with its module
    paths. As rustc resolves them: `mod x;` in a root, a `mod.rs` or a file
    loaded by `#[path]` reads `x.rs` or `x/mod.rs` beside it, in any other file
    `<stem>/x.rs`; a `#[path]` is relative to the declaring file's directory,
    inside an inline module to that module's directory."""
    files, todo = {}, [(root_file, (), True)]
    while todo:
        path, module, owns_dir = todo.pop()
        if module in files.get(path, set()):
            continue
        if not path.is_file():
            unresolved.append(f"{path} (a crate root cargo metadata names)")
            continue
        files.setdefault(path, set()).add(module)
        for number, inline, name, attribute in source(path).declared:
            base = path.parent if owns_dir else path.parent / path.stem
            if attribute is not None:
                start = base.joinpath(*inline) if inline else path.parent
                child = Path(os.path.normpath(start / attribute))
            else:
                start = base.joinpath(*inline)
                child = start / f"{name}.rs"
                if not child.is_file():
                    child = start / name / "mod.rs"
            if not child.is_file():
                unresolved.append(f"{path}:{number + 1}: `mod {name};` resolves to no file ({child})")
                continue
            todo.append((child, module + inline + (name,), attribute is not None or child.name == "mod.rs"))
    return files


# Which test binaries compile each file, and at which module path.
compiled_by = {}  # file -> {(binary id, module path)}
for binary, (_, root_file, kinds) in sorted(binaries.items()):
    for path, modules in walk(root_file).items():
        compiled_by.setdefault(path, set()).update((binary, module) for module in modules)


def linkers(package):
    """The packages whose test binaries link `package`'s library: itself, each
    that reaches it through normal dependencies, and each that depends on one
    of those, dev dependencies included."""
    normal, grew = {package}, True
    while grew:
        grew = False
        for name, edges in depends.items():
            if name not in normal and any(dep in normal and kind is None for dep, kind in edges):
                normal.add(name)
                grew = True
    return normal | {name for name, edges in depends.items() if any(dep in normal for dep, _ in edges)}


# Which test binaries hold each file's statics: those that compile it, and for a
# library's file every test binary that links the library.
linked_by = {path: {binary for binary, _ in users} for path, users in compiled_by.items()}
for package, lib_root in sorted(lib_roots.items()):
    reach = linkers(package)
    users = {binary for binary, (owner, _, _) in binaries.items() if owner in reach}
    for path in walk(lib_root):
        linked_by.setdefault(path, set()).update(users)
if unresolved:
    scope_error("a module this gate cannot find would go unread: " + "; ".join(unresolved[:5]))

integration = {path for path, users in compiled_by.items()
               if any("test" in binaries[b][2] for b, _ in users)}
linked = {path for path, users in linked_by.items()
          if path not in integration and any("test" in binaries[b][2] for b in users)}
scanned = sorted(set(rust_files) | set(linked_by))
bound = set()  # (file, line) of each marker that binds
locks = []  # (file, line, verdict, group or reason)
holders = {}  # group -> the test binaries that hold a lock marked with it
alone_marks = []  # (file, line, test path or None)

for path in scanned:
    here = source(path)
    for number, line in enumerate(here.code):
        found = re.match(r"\s*(?:pub(?:\([^)]*\))?\s+)?static\s+(?:mut\s+)?[A-Za-z_]\w*\s*:(.*)$", line)
        if not found:
            continue
        kind_text, end = found.group(1), number
        while "=" not in kind_text and ";" not in kind_text and end + 1 < len(here.code):
            end += 1
            kind_text += here.code[end]
        if not LOCK_TYPES.search(kind_text.split("=")[0]):
            continue
        above = number - 1
        while above >= 0:
            first = here.attribute_above(above)
            if first is None:
                break
            above = first - 1
        mark = MARKER.search(here.raw[above]) if above >= 0 and here.is_comment(above) else None
        if not mark or mark.group(1) not in ("group", "in-process"):
            red(f"{path}:{number + 1}: a static lock with no `nextest-group: <group>` or "
                "`nextest-in-process: <reason>` on the comment line above it")
            continue
        bound.add((path, above))
        reason = mark.group(2).strip()
        if mark.group(1) == "in-process":
            if not reason:
                red(f"{path}:{above + 1}: `nextest-in-process:` gives no reason")
            locks.append((path, number, "in-process", reason))
            continue
        if not re.fullmatch(r"[A-Za-z0-9_-]+", reason):
            red(f"{path}:{above + 1}: `nextest-group:` names no group ({reason!r})")
            continue
        locks.append((path, number, "group", reason))
        if reason not in groups:
            red(f"{path}:{above + 1}: names test group `{reason}`, which [test-groups] lacks")
        users = sorted(linked_by.get(path, set()))
        holders.setdefault(reason, set()).update(users)
        if not users:
            red(f"{path}:{number + 1}: a grouped lock in a file no test binary compiles")
        for binary in users:
            if not any(kind == "group" and group == reason and binary in chosen and test is None
                       for _, kind, chosen, test, group in parsed):
                red(f"{path}:{number + 1}: test binary `{binary}` compiles this lock, and no "
                    f"override puts it in group `{reason}`")



def marked_test(here, number):
    """The module path of the test whose `#[test]` the comments and attributes
    below line `number` lead to, or None."""
    below, is_test = number + 1, False
    while below < len(here.raw):
        if here.is_comment(below):
            below += 1
            continue
        code = here.code[below].strip()
        if not code.startswith("#["):
            break
        end = here.attribute_end(below)
        is_test |= re.fullmatch(r"#\[test\]", code) is not None
        below = end + 1
    function = re.match(r"\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([A-Za-z_]\w*)",
                        here.code[below]) if below < len(here.code) else None
    return here.inline[below] + (function.group(1),) if is_test and function else None


def alone_mark(here, path, number, mark, lead):
    reason, follow = mark.group(2), number + 1
    while (follow < len(here.raw) and here.is_comment(follow)
           and here.raw[follow].strip() not in ("//", "///") and not MARKER.search(here.raw[follow])):
        reason += " " + here.raw[follow].strip().lstrip("/").strip()
        follow += 1
    if not SECONDS.search(reason):
        red(f"{path}:{number + 1}: a `nextest-alone:` reason gives no time in seconds "
            "(\"3.5 s\"): each run-alone test adds its time to every run")
    test = marked_test(here, number)
    if test is None and number not in lead:
        red(f"{path}:{number + 1}: a `nextest-alone:` marker neither above a `#[test]` nor "
            "in its file's leading comments binds nothing")
        return
    alone_marks.append((path, number, test))
    bound.add((path, number))


def long_mark(here, path, number, mark):
    test = marked_test(here, number)
    if test is None:
        red(f"{path}:{number + 1}: a `nextest-long:` marker above no `#[test]` binds nothing")
        return
    bound.add((path, number))
    seconds = LONG_SECONDS.fullmatch(mark.group(2).strip())
    if not seconds or int(seconds.group(1)) < LONG_MIN_S:
        red(f"{path}:{number + 1}: a `nextest-long:` marker reads `<n> s`, n an integer of "
            f"{LONG_MIN_S} or more, not {mark.group(2).strip()!r}")
        return
    long_marks.append((path, number, test, int(seconds.group(1))))


long_marks = []  # (file, line, test path, seconds)
for path in scanned:
    here = source(path)
    lead = here.leading()
    for number, raw in enumerate(here.raw):
        mark = MARKER.search(raw) if here.is_comment(number) else None
        if mark and mark.group(1) == "alone":
            alone_mark(here, path, number, mark, lead)
        elif mark and mark.group(1) == "long":
            long_mark(here, path, number, mark)

expected = set()  # (binary id, test name or None)
for path, number, test in alone_marks:
    users = sorted(compiled_by.get(path, set()))
    if not users:
        red(f"{path}:{number + 1}: a `nextest-alone:` marker in a file no test binary compiles")
    for binary, module in users:
        name = "::".join(module + test) if test else None
        expected.add((binary, name))
        if not any(kind == "alone" and binary in chosen and wanted == name
                   for _, kind, chosen, wanted, _ in parsed):
            shown = f"`{binary}` test `{name}`" if name else f"test binary `{binary}`"
            red(f"{path}:{number + 1}: {shown} is marked to run alone, and no run-alone "
                "override selects it")
for index, kind, chosen, wanted, _ in parsed:
    for binary in sorted(chosen):
        if kind == "alone" and (binary, wanted) not in expected:
            shown = f"`{binary}` test `{wanted}`" if wanted else f"test binary `{binary}`"
            red(f"{CONFIG}: override {index + 1} runs {shown} alone, and no `nextest-alone:` "
                "marker names it")
expected_long = {}  # (binary id, test name) -> the priority its marker asks
for path, number, test, seconds in long_marks:
    users = sorted(compiled_by.get(path, set()))
    if not users:
        red(f"{path}:{number + 1}: a `nextest-long:` marker in a file no test binary compiles")
    for binary, module in users:
        name, wants = "::".join(module + test), min(seconds, LONG_PRIORITY_MAX)
        expected_long[(binary, name)] = wants
        found = [index for index, kind, chosen, wanted, _ in parsed
                 if kind == "long" and binary in chosen and wanted == name]
        if not found:
            red(f"{path}:{number + 1}: `{binary}` test `{name}` is marked long, and no long "
                "override selects it")
        for index in found:
            if overrides[index]["priority"] != wants:
                red(f"{CONFIG}: override {index + 1} starts `{binary}` test `{name}` at priority "
                    f"{overrides[index]['priority']}; its marker's {seconds} s asks {wants} "
                    f"({LONG_PRIORITY_MAX} at most)")
for index, kind, chosen, wanted, _ in parsed:
    for binary in sorted(chosen) if kind == "long" else ():
        if (binary, wanted) not in expected_long:
            red(f"{CONFIG}: override {index + 1} starts `{binary}` test `{wanted}` early, and no "
                "`nextest-long:` marker names it")
for index, kind, chosen, _, group in parsed:
    for binary in sorted(chosen - holders.get(group, set())) if kind == "group" else ():
        red(f"{CONFIG}: override {index + 1} puts `{binary}` in group `{group}`, and no lock that "
            f"binary holds is marked `nextest-group: {group}`")
named = {reason for _, _, verdict, reason in locks if verdict == "group"}
for group in sorted(set(groups) - named):
    red(f"{CONFIG}: test group `{group}` is named by no lock's `nextest-group:` marker")

# ---- D7: free space and the stall bound ----------------------------------------
free_space_files = 0
for path in sorted(integration):
    free_space_files += 1
    for number, raw in enumerate(source(path).raw):
        for word in FREE_SPACE:
            if word in raw:
                red(f"{path}:{number + 1}: names `{word}` in an integration-test target: free "
                    "space is every process's, so read what this process holds")
for name in sorted(set(TYPE_READS) - {path.as_posix() for path in linked}):
    red(f"{name}: a row of TYPE_READS names it, and no integration test links such a library file")
# A library an integration test links reads none in code; its comments may name them.
for path in sorted(linked):
    lines = source(path).uncommented.split("\n")
    typed = TYPE_READS.get(path.as_posix())
    if typed is not None:
        named = sum("statfs" in line for line in lines)
        if named != typed:
            red(f"{path}: {named} line(s) name `statfs`, and its row of TYPE_READS says {typed}")
    for number, line in enumerate(lines):
        for word in FREE_SPACE:
            if word in line and not (word == "statfs" and typed is not None):
                red(f"{path}:{number + 1}: reads `{word}` in a library integration tests link: "
                    "free space is every process's, so read what this process holds")


def under_tests(path):
    parts = path.parts
    return parts[0] == "tests" or (len(parts) > 3 and parts[0] in ("bins", "crates")
                                   and parts[2] == "tests")


budget_files = stated = defaulted = 0
for path in scanned:
    here = source(path)
    lead = here.leading()
    names_budget = under_tests(path) and "MEM-BUDGET" in here.uncommented
    has_marker = False
    for number, raw in enumerate(here.raw):
        mark = MARKER.search(raw) if here.is_comment(number) else None
        if not mark or mark.group(1) != "stall-default":
            continue
        if not names_budget or number not in lead or not mark.group(2).strip():
            red(f"{path}:{number + 1}: a `nextest-stall-default:` marker binds nothing (it "
                "belongs, with its reason, in the leading comments of a test file naming MEM-BUDGET)")
            continue
        has_marker = True
        bound.add((path, number))
    if not names_budget:
        continue
    budget_files += 1
    if STATES_STALL.search(here.uncommented):
        stated += 1
    elif has_marker:
        defaulted += 1
    else:
        red(f"{path}: names MEM-BUDGET, and neither states TAIL-STALL-TIMEOUT (a literal of its "
            "own) nor carries `nextest-stall-default: <reason>` in its leading comments")

# ---- D2: a test's waits take one hang bound ------------------------------------
HELPER = Path("bins/infinityd/tests/support/hang.rs")
HANG_ARGUMENT = re.compile(r"[&*]*(?:(?:\w+::)*HANG|[\w.:&\[\]()]+\.left\(\))")
NAP_LOOP = re.compile(r"\bfor\s+_\w*\s+in\s+0\s*\.\.=?[^{;]*\{")
WAIT_WHILE = re.compile(r"\bwait_timeout_while\s*\(")
STOP_FLAG = "--shutdown-timeout-ms="
POLL_CALL = re.compile(r"\blibc::poll\s*\(")
WAIT_CALL = re.compile(r"\b(?:set_read_timeout|set_write_timeout|recv_timeout|wait_timeout|connect_timeout)\s*\(")
INSTANT_NOW = r"(?:\w+::)*Instant::now\(\)"
INSTANT_FN = re.compile(r"\bfn\s+(\w+)\s*\([^)]*\)\s*->\s*(?:\w+::)*Instant\b")
LET = r"\blet\s+(?:mut\s+)?(\w+)\s*(?::[^=;]+)?=\s*"
ELAPSED = r"\.elapsed\(\)(?:\s*\.\w+\(\))*"
LET_ELAPSED = re.compile(LET + r"[^;{}]*?" + ELAPSED + r"\s*;")
COMPARE = r"(?<![-=<>])(?:<=|>=|<|>)(?![<>])"
SINCE = re.compile(r"\.(?:saturating_)?duration_since\((?!\s*(?:\w+::)*UNIX_EPOCH)[^()]*(?:\(\))?\)"
                   r"(?:\s*\.\w+\(\))*\s*" + COMPARE)
DURATION_CONST = re.compile(r"\b(?:const|static)\s+(?:mut\s+)?\w+\s*:\s*(?:\w+::)*Duration\s*=")
SUBJECT = re.compile(r"\bDeadline::subject\s*\(")
STATED = re.compile(r'(?<![A-Za-z0-9_])b?"(--shutdown-timeout-ms|TAIL-STALL-TIMEOUT)"')
STATED_NEXT = re.compile(r"(?:\.\w+\(\))*(?:\s*,|\s*\)\s*\.arg\()\s*(?=[^\s\])}])")
STATED_AS = {"--shutdown-timeout-ms": "STOP_DEADLINE_MS", "TAIL-STALL-TIMEOUT": "STALL_MS"}
LITERAL = re.compile(r'&?b?"[^"]*"')
TIME_FIELD = re.compile(r'\w+_(?:ns|us|ms|secs)(?:_max|_min|_p[0-9]+)?[:=]?')


def argument_end(code, at):
    """Where the expression that starts at `at` ends: the first `,`, `;`, `{` or
    `&&`, `||` outside its own brackets, or the bracket that closes around it."""
    depth = 0
    while at < len(code):
        char = code[at]
        if char in "([":
            depth += 1
        elif char in ")]}":
            if depth == 0:
                return at
            depth -= 1
        elif depth == 0 and (char in ",;{" or code.startswith(("&&", "||"), at)):
            return at
        at += 1
    return at


def arguments(code, at):
    """The arguments of the call whose bracket opens just before `at`."""
    found = []
    while True:
        end = argument_end(code, at)
        text = code[at:end].strip()
        if text:
            found.append(text)
        if end >= len(code) or code[end] != ",":
            return found
        at = end + 1


def hang_bound(text):
    """Whether an argument is a `Deadline`'s `.left()` or `hang::HANG`."""
    text = "".join(text.split())
    some = re.fullmatch(r"Some\((.*)\)", text)
    return HANG_ARGUMENT.fullmatch(some.group(1) if some else text) is not None


def block_end(code, at):
    """The offset past the `}` of the block whose body begins at `at`."""
    depth = 1
    while depth and at < len(code):
        depth += {"{": 1, "}": -1}.get(code[at], 0)
        at += 1
    return at


def clock_sites(here):
    """Each clock form of a file that is not the hang bound's: (the offsets of the
    lines a marker may sit above, the kind, what it is)."""
    code, sites = here.blanked, []
    for call in WAIT_CALL.finditer(code):
        if re.search(r"\bfn\s+$", code[max(call.start() - 8, 0):call.start()]):
            continue
        given = arguments(code, call.end())
        clock.positions += 1
        if not given or not hang_bound(given[-1]):
            sites.append(((call.start(),), "wait", f"`{call.group().rstrip('( ')}` takes no hang bound"))
    for loop in NAP_LOOP.finditer(code):
        if re.search(r"\bsleep\s*\(", code[loop.end():block_end(code, loop.end())]):
            clock.positions += 1
            sites.append(((loop.start(),), "wait", "a counted loop that sleeps is a deadline"))
    for read in SINCE.finditer(code):
        clock.positions += 1
        if not hang_bound(code[read.end():argument_end(code, read.end())]):
            sites.append(((read.start(),), "wait", "`.duration_since` compared with no hang bound"))
    for call in WAIT_WHILE.finditer(code):
        clock.positions += 1
        given = arguments(code, call.end())
        if len(given) < 2 or not hang_bound(given[1]):
            sites.append(((call.start(),), "wait", "`wait_timeout_while` takes no hang bound"))
    for call in POLL_CALL.finditer(code):
        clock.positions += 1
        given = arguments(code, call.end())
        if given and re.fullmatch(r"\s*-?[0-9_]*[1-9][0-9_]*\s*", given[-1]):
            sites.append(((call.start(),), "wait", "`libc::poll` waits a literal's milliseconds"))
    starts = [name for name in INSTANT_FN.findall(code)]
    made = "|".join([INSTANT_NOW] + [rf"\b{name}\([^()]*\)" for name in starts])
    named = set(re.findall(LET + rf"(?:{made})\s*;", code))
    begins = "|".join([made] + [rf"(?<![\w.]){name}\b" for name in sorted(named)])
    for added in re.finditer(rf"(?:{begins})\s*(?:\+=?|\.checked_add\()", code):
        clock.positions += 1
        if not hang_bound(code[added.end():argument_end(code, added.end())]):
            sites.append(((added.start(),), "wait", "a deadline built on an `Instant` of the test's own"))
    for read in re.finditer(ELAPSED + rf"\s*{COMPARE}", code):
        clock.positions += 1
        if not hang_bound(code[read.end():argument_end(code, read.end())]):
            sites.append(((read.start(),), "wait", "`.elapsed()` compared with no hang bound"))
    for read in re.finditer(rf"{COMPARE}\s*[\w.:()]*?\.elapsed\(\)", code):
        clock.positions += 1
        sites.append(((read.start(),), "wait", "a bound compared with `.elapsed()`"))
    for name in sorted(set(LET_ELAPSED.findall(code))):
        for read in re.finditer(rf"(?<![\w.])(?<!fn ){name}\b(?:\s*\.\w+\(\))*\s*{COMPARE}|{COMPARE}\s*{name}\b", code):
            clock.positions += 1
            sites.append(((read.start(),), "wait", f"`{name}`, an elapsed time, is compared"))
    for const in DURATION_CONST.finditer(code):
        sites.append(((const.start(),), "const", "a `Duration` constant"))
    for subject in SUBJECT.finditer(code):
        sites.append(((subject.start(),), "subject", "a subject bound"))
    for key in STATED.finditer(here.uncommented):
        value = STATED_NEXT.match(here.uncommented, key.end())
        if not value:
            continue
        begin = value.end()
        text = "".join(here.uncommented[begin:argument_end(code, begin)].split())
        name = STATED_AS[key.group(1)]
        if re.fullmatch(rf"&?(?:\w+::)*{name}(?:\.to_string\(\)(?:\.as_(?:bytes|str)\(\))?)?", text):
            clock.stated[name] += 1
            continue
        kind = "stop" if name == "STOP_DEADLINE_MS" else "stall" if LITERAL.fullmatch(text) else "stall-name"
        sites.append(((begin, key.start()), kind, f"`{key.group(1)}` is stated as {text[:40]}, not `hang::{name}`"))
    for start, end, token in here.strings:
        text = here.text[start + len(token):end - (len(token) - token.find('"') if '"' in token else 1)]
        if text.startswith(STOP_FLAG):
            sites.append(((start,), "stop", f"`{text[:40]}` states a stop value in one string"))
        if TIME_FIELD.fullmatch(text):
            sites.append(((start,), "field", f'"{text}" names a time the product measured'))
    return sites


class clock:
    """The clock rule's populations, for its OK line."""
    positions = 0
    stated = {"STOP_DEADLINE_MS": 0, "STALL_MS": 0}
    marked = {}


alone_targets = {binary for binary, test in expected if test is None}


def runs_alone(path, line):
    """Whether `line` sits in a test marked to run alone, or in a file whose every
    target is."""
    users = {binary for binary, _ in compiled_by.get(path, set())}
    if users and users <= alone_targets:
        return True
    here = source(path)
    for marked, number, test in alone_marks:
        if marked != path or test is None or number > line:
            continue
        at = sum(len(text) + 1 for text in here.code[:number])
        begin = re.compile(r"\bfn\s+" + re.escape(test[-1]) + r"\b").search(here.blanked, at)
        body = here.blanked.find("{", begin.end())
        if number <= line <= here.blanked.count("\n", 0, block_end(here.blanked, body + 1)):
            return True
    return False


for path in scanned:
    here = source(path)
    marks = {}  # the line a marker sits above -> (the marker's line, its reason)
    for number, raw in enumerate(here.raw):
        mark = MARKER.search(raw) if here.is_comment(number) else None
        if not mark or mark.group(1) != "clock":
            continue
        below = number + 1
        while below < len(here.raw) and (here.is_comment(below) or here.code[below].strip().startswith("#[")):
            below = below + 1 if here.is_comment(below) else here.attribute_end(below) + 1
        marks[below] = (number, mark.group(2).strip())
    sites = clock_sites(here) if path in integration and path != HELPER else []
    for offsets, kind, what in sites:
        lines = [here.blanked.count("\n", 0, offset) for offset in offsets]
        found = next((marks[line] for line in lines if line in marks), None)
        shown = f"{path}:{lines[0] + 1}"
        if kind == "stall-name":
            red(f"{shown}: {what} nor a literal under a `nextest-clock: provokes` marker")
        elif found is None:
            red(f"{shown}: {what}, with no `nextest-clock: <reason>` on the comment line above: "
                "a wait takes a `hang::Deadline` or `hang::HANG`")
        if found is None:
            continue
        number, reason = found
        bound.add((path, number))
        clock.marked[kind] = clock.marked.get(kind, 0) + 1
        if not reason:
            red(f"{path}:{number + 1}: `nextest-clock:` gives no reason")
        elif kind == "stall" and not reason.startswith("provokes"):
            red(f"{shown}: a stated stall value's marker begins `provokes`: the test provokes the "
                f"stall, or states `hang::STALL_MS` ({reason[:40]!r})")
        elif (kind in ("subject", "stop") or re.search(r"\bsubject\b", reason)) and not runs_alone(path, lines[0]):
            red(f"{shown}: a subject bound not alone: its test or target carries no "
                "`nextest-alone:` marker")
    for number, _ in marks.values():
        if (path, number) not in bound:
            red(f"{path}:{number + 1}: a `nextest-clock:` marker binds no clock form on the line "
                "below it (stale)")

for path in scanned:
    here = source(path)
    for number, raw in enumerate(here.raw):
        mark = MARKER.search(raw) if here.is_comment(number) else None
        if mark and (path, number) not in bound and mark.group(1) in ("group", "in-process"):
            red(f"{path}:{number + 1}: a `nextest-{mark.group(1)}:` marker on no static lock")
    for line, token, body in here.comments:
        for offset, part in enumerate(body.split("\n")):
            text = part.lstrip("/!* \t")
            if not NEAR_MARKER.match(text):
                continue
            number = line + offset
            if token == "//" and MARKER.match(here.raw[number]):
                continue
            red(f"{path}:{number + 1}: a comment spelled like a marker (`{text[:40].rstrip()}`) "
                "is not read: a marker is a comment line of its own, `// nextest-<kind>: <reason>`")

# ---- D4: the install step ---------------------------------------------------------
# A workflow directory the walk cannot read is a scope error, never an empty one.
try:
    workflows = listing(".github/workflows", "*.y*ml") if Path(".github/workflows").is_dir() else []
except WalkError as err:
    scope_error(str(err))
if not workflows:
    scope_error("no workflow under .github/workflows")
installs = nextest_jobs = 0
for path in workflows:
    in_jobs, job, job_indent = False, None, None
    jobs = {}  # job -> [the first line that runs cargo nextest, the installs in it]
    for number, raw in enumerate(path.read_text(encoding="utf-8").split("\n")):
        text = raw.strip()
        if not text or text.startswith("#"):
            continue
        indent = len(raw) - len(raw.lstrip(" "))
        if indent == 0:
            in_jobs, job, job_indent = text.split("#")[0].strip() == "jobs:", None, None
            continue
        key = re.match(r"([A-Za-z0-9_-]+):\s*(?:#.*)?$", text)
        if in_jobs and key and indent == (job_indent or indent):
            job, job_indent = key.group(1), indent
            jobs.setdefault(job, [None, 0])
            continue
        if "cargo install" in raw and "cargo-nextest" in raw:
            installs += 1
            jobs.setdefault(job or "", [None, 0])[1] += 1
            words = raw.split()
            version = re.search(r"--version[ =]+(\S+)", raw)
            if "--locked" not in words or not version or version.group(1).strip("'\"") != floor:
                red(f"{path}:{number + 1}: a cargo-nextest install names `--locked` and "
                    f"`--version {floor}`, the floor of {CONFIG}")
        elif re.search(r"\bcargo\s+nextest\b", raw):
            runs = jobs.setdefault(job or "", [None, 0])
            runs[0] = number if runs[0] is None else runs[0]
    for name, (first, count) in sorted(jobs.items()):
        if first is None:
            continue
        nextest_jobs += 1
        if not count:
            red(f"{path}:{first + 1}: job `{name}` runs cargo nextest and installs no cargo-nextest "
                f"(`cargo install --locked cargo-nextest --version {floor}`)")
if not installs:
    scope_error("no cargo-nextest install in any workflow under .github/workflows")

if reds:
    print("\n".join(reds))
    print(f"{NAME} FAILED: {len(reds)} violation(s); the rules are this gate's header "
          "(ADR-0207 D1-D3; ADR-0200 D4, D7; ADR-0240 D2)")
    sys.exit(1)
alone_names = [f"{b}/{t}" if t else b for b, t in sorted(expected)]
in_process = sum(1 for lock in locks if lock[2] == "in-process")
print(
    f"{NAME} OK: nextest-version {floor}; {len(groups)} groups of one thread "
    f"({', '.join(sorted(groups)) or 'none'}), {len(group_at)} group overrides at priority "
    f"{GROUP_PRIORITY}; {len(expected)} run alone at priority {ALONE_PRIORITY}, last "
    f"({', '.join(alone_names) or 'none'}); {len(expected_long)} long, each at its marker's "
    f"seconds, {LONG_PRIORITY_MAX} at most; {len(locks)} static locks, {len(locks) - in_process} "
    f"grouped and {in_process} in-process; {budget_files} test files name MEM-BUDGET, {stated} "
    f"state TAIL-STALL-TIMEOUT and {defaulted} carry nextest-stall-default; {clock.positions} wait "
    f"positions, {clock.marked.get('wait', 0)} marked and the others hang.rs's, "
    f"{clock.marked.get('const', 0)} marked Duration constants, {clock.marked.get('field', 0)} "
    f"marked time fields, {clock.marked.get('subject', 0)} subject bounds and "
    f"{clock.marked.get('stop', 0)} subject stop values, each alone, {clock.stated['STOP_DEADLINE_MS']} "
    f"stop values at STOP_DEADLINE_MS; stated stall values: {clock.stated['STALL_MS']} STALL_MS, "
    f"{clock.marked.get('stall', 0)} provoked, {defaulted} files at the product's default, none "
    f"other; no free-space read in "
    f"{free_space_files} integration-test files and {len(linked)} library files they link; "
    f"{installs} cargo-nextest installs in CI at "
    f"{floor}, each --locked, one in each of the {nextest_jobs} jobs that run it; {len(scanned)} .rs files of {len(binaries)} test binaries read"
)
PY
