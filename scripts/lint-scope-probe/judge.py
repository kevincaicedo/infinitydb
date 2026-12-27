"""Judge exact lint/code/path witnesses in the compiler probe (ADR-0144).

usage: judge.py <probe lib.rs> <clippy JSON> <clippy.toml> <rustc JSON> <rustc exit>
                <target arch> <foreign entries, space-separated>

Every plant must report its own lint and, for disallowed APIs, its resolved
path. Unrelated errors, unmarked diagnostics and missing config plants fail.
A plant marked `xN` must draw exactly N distinct spans (columns) on its line:
the container census counts spans, so two containers on one line are two.
A config entry that resolves to nothing is red, except one the caller names
as foreign (scripts/probe-target.sh: under another CI leg's `core::arch`
module), which is disclosed (ADR-0106 D18).
"""
import json
from pathlib import Path
import re
import sys
import tomllib

src, diag = Path(sys.argv[1]), Path(sys.argv[2])
config, unstable_diag = Path(sys.argv[3]), Path(sys.argv[4])
unstable_exit = int(sys.argv[5])
# ADR-0106 D18: the probe's target architecture, and the unresolved entries
# probe-target.sh defers to their own leg; the rule has that one owner.
ARCH, FOREIGN = sys.argv[6], set(sys.argv[7].split())
foreign = set()
# This is an exact census, not a fallback for missing Clippy witnesses.
UNSTABLE = {"std::fs::set_times": ("set_times.rs", "fs_set_times")}
plants, controls, errors, spans_wanted = {}, set(), [], {}
probe_root = src.parent.parent
for file in sorted(src.parent.glob("*.rs")):
    relative = file.relative_to(probe_root).as_posix()
    for n, line in enumerate(file.read_text().splitlines(), 1):
        at = (relative, n)
        marker = re.search(r"// PLANT (\S+)(?: (\S+?))?(?: x([2-9]))?\s*$", line)
        if marker:
            plants[at] = marker.groups()[:2]
            if marker.group(3):
                spans_wanted[at] = int(marker.group(3))
        elif re.search(r"// CONTROL\s*$", line):
            controls.add(at)


# ADR-0222 D3: what drops a data directory's lock, makes a hold, or drops or
# frees a ring's entry of it. The seven of third-party crates are planted by
# nothing here, since the probe names no third-party crate: the shape of
# ADR-0209 A1 (a deviation from ADR-0106 D7.5), each in the config and
# resolving through inf-runtime's `uring`, its spelling read by the deny-list
# grep. A seventh `io_uring::` entry has no plant, so it is red as any other.
HOLD_THIRD_PARTY = {"libc::flock", "libc::syscall", "io_uring::Submitter::unregister_files",
                    "io_uring::Submitter::register_files_update", "io_uring::opcode::FilesUpdate",
                    "io_uring::types::Fixed", "io_uring::types::DestinationSlot"}


def hold(path):
    return (path in HOLD_THIRD_PARTY or path == "std::fs::File::unlock"
            or path.startswith(("io_uring::", "inf_runtime::OwnerHold::")))


def filesystem(path):
    return (path.startswith(("std::fs::", "std::path::Path::", "std::os::unix::fs::"))
            and not hold(path))


def container(path):
    return path.startswith("std::collections::")


def slot(path):
    return path.startswith("inf_foundation::bounded::")


# ADR-0221 D5: the two writes of a MANIFEST.
MANIFEST_WRITES = {"inf_log::manifest_envelope", "inf_log::write_unit"}


def manifest(path):
    return path in MANIFEST_WRITES


# ADR-0189 D2: the write of the catalog's `META`, the catalog writer's swap's.
CATALOG_WRITES = {"inf_log::meta::write_meta"}


def catalog(path):
    return path in CATALOG_WRITES


# ADR-0225 D5: the one constructor of an add of a root's `ckpt`.
RECEIPT_ADDS = {"inf_log::root::RootAdd::new"}


def receipt(path):
    return path in RECEIPT_ADDS


# ADR-0261 D1: the number of a directory's descriptor.
DRIVER_READS = {"inf_foundation::DirFd::raw"}


def driver(path):
    return path in DRIVER_READS


# ADR-0243 D2: what takes a name away through the filesystem seam: its unlinks,
# the unlink another turn performs, and its renames.
UNLINKS = {
    "inf_log::fs::SegmentFs::remove_file", "inf_log::fs::SegmentFs::unlink_tier",
    "inf_log::fs::remove_listed", "inf_log::flush::unlink_tier_file",
    "inf_log::blob::unlink_extent_file", "inf_log::blob::unlink_quarantined_file",
    "inf_log::scan::cut_segments", "inf_log::fs::DueUnlink::of",
    "inf_log::fs::SegmentFs::rename", "inf_log::blob::quarantine_extent_file",
    "inf_log::blob::revive_extent_file",
}


def unlink(path):
    return path in UNLINKS


def listing(path):
    return (path.startswith("inf_log::") and not manifest(path) and not catalog(path)
            and not receipt(path) and not unlink(path))


# ADR-0209 D3, A1.2: every `std::env` entry, and libc's environment spellings
# (`libc::` with `env` in the name; a `libc::` prefix alone would count the
# clock ban's three libc entries too). The family is exactly 12: each of the 8
# `std::env` entries has an exact-path plant, and RESOLVED_ONLY's four, which
# a probe that names no third-party crate cannot plant (A1.1, a deviation from
# ADR-0106 D7.5), are each in the config and resolve, and no plant names one.
# A fifth libc environment entry has no plant, so it is red as any other.
# ADR-0217 D6: the entry meter's `scratch` is crate-private, so no probe names
# it either; its entry must be in the config and resolve. So must each entry
# of inf-doc's raw tier (D8), all crate-private: check-raw-tier.sh holds that
# list, so the census below counts none of it. `libc::fsync`, macOS's barrier
# that ends at the drive's cache, is libc's too and stands the same way.
RESOLVED_ONLY = {"libc::getenv", "libc::setenv", "libc::unsetenv", "libc::putenv", "libc::fsync",
                 "inf_doc::path::EntryMeter::scratch", *HOLD_THIRD_PARTY}


def meter(path):
    return path.startswith("inf_doc::path::EntryMeter::")


def environment(path):
    return path.startswith("std::env::") or re.fullmatch(r"libc::\w*env\w*", path) is not None


def barrier(path):
    return path == "libc::fsync"


# The handle of standard error's one writer, and the exit that leaves a queued
# line behind (`inf_runtime::lines`).
def line(path):
    return path in {"std::io::stderr", "std::process::exit"}


cfg = tomllib.loads(config.read_text())
# Clippy's help for an unresolved entry is `allow-invalid = true`, which
# silences it on every architecture: an inert entry would stay green
# (ADR-0106 D7.5).
for key in ("disallowed-methods", "disallowed-types", "await-holding-invalid-types"):
    for row in cfg.get(key, []):
        if isinstance(row, dict) and "allow-invalid" in row:
            errors.append(f"{key} entry {row.get('path')} carries allow-invalid, "
                          "which hides an entry that resolves to nothing")
# (config key, lint, family, its name, the exact count): every entry needs a
# plant naming its path and every plant an entry (ADR-0144 D5, ADR-0163 D2).
# A slot type is a reservation of `inf_foundation::bounded`, or the answer
# that carries one, held across an `await` by its plant (ADR-0144 A2): the
# lint matches the outermost type of a live local, so each is listed and
# each lands with its own plant (the lint-scopes gate requires the entry for
# every public type of `bounded` with a lifetime parameter). A whole
# directory listing is an `inf_log::` method of its own family (ADR-0202 D7),
# an unlink of the filesystem seam one of its (ADR-0243 D2),
# a write of a MANIFEST one of another (ADR-0221 D5), the write of the
# catalog's `META` one of its own (ADR-0189 D2), an add of a root's `ckpt`
# one of its own (ADR-0225 D5), a read of a directory's number one of its
# (ADR-0261 D1), a start of the entry
# meter an `EntryMeter` method of its (ADR-0217 D6), and what drops or makes a
# data directory's hold a family over three crates (ADR-0222 D3).
CENSUS = (("disallowed-methods", "disallowed_methods", line, "last line", 2),
          ("disallowed-methods", "disallowed_methods", filesystem, "filesystem", 37),
          ("disallowed-methods", "disallowed_methods", listing, "listing", 3),
          ("disallowed-methods", "disallowed_methods", unlink, "unlink", 11),
          ("disallowed-methods", "disallowed_methods", manifest, "manifest", 2),
          ("disallowed-methods", "disallowed_methods", catalog, "catalog write", 1),
          ("disallowed-methods", "disallowed_methods", receipt, "root add", 1),
          ("disallowed-methods", "disallowed_methods", driver, "directory number", 1),
          ("disallowed-methods", "disallowed_methods", environment, "environment", 12),
          ("disallowed-methods", "disallowed_methods", meter, "entry meter", 4),
          ("disallowed-methods", "disallowed_methods", hold, "directory hold", 6),
          ("disallowed-methods", "disallowed_methods", barrier, "weak barrier", 1),
          ("disallowed-types", "disallowed_types", filesystem, "filesystem", 5),
          ("disallowed-types", "disallowed_types", hold, "directory hold", 3),
          ("disallowed-types", "disallowed_types", container, "container", 3),
          ("await-holding-invalid-types", "await_holding_invalid_type", slot, "slot type", 11))
for key, lint, family, label, count in CENSUS:
    paths = [row["path"] for row in cfg.get(key, []) if family(row["path"])]
    if len(paths) != count or len(set(paths)) != len(paths):
        errors.append(f"config needs {count} distinct {label} {key}, found {len(paths)}")
    witnesses = {path for code, path in plants.values()
                 if code == f"clippy::{lint}" and path and family(path)}
    unstable = {p for p in UNSTABLE if family(p)} if lint == "disallowed_methods" else set()
    for path in sorted(unstable - set(paths)):
        errors.append(f"unstable path {path} has no config entry")
    wanted = {p for p in RESOLVED_ONLY if family(p)}
    # `hold` is of methods and of types: each census row owns its own kind,
    # a type by its upper-case name.
    if family is hold:
        wanted = {p for p in wanted if p.rsplit("::", 1)[1][0].isupper() == (key == "disallowed-types")}
    resolved_only = wanted
    for path in sorted(resolved_only - set(paths)):
        errors.append(f"resolved-only path {path} has no config entry")
    for path in sorted(witnesses & resolved_only):
        errors.append(f"plant path {path} names a resolved-only entry: libc's five and the hold's seven "
                      "third-party entries take no plant in a probe that names no third-party crate "
                      "(ADR-0209 A1), nor does a crate-private method")
    for path in sorted(set(paths) - witnesses - unstable - resolved_only):
        errors.append(f"config path {path} has no exact-path plant")
    for path in sorted(witnesses - set(paths)):
        errors.append(f"plant path {path} has no config entry")
    if witnesses & unstable:
        errors.append("an unstable call must not be counted as a Clippy plant")

seen, columns, messages = {}, {}, 0
for raw in diag.read_text().splitlines():
    try:
        msg = json.loads(raw)
    except ValueError:
        continue
    if msg.get("reason") != "compiler-message":
        continue
    messages += 1
    d = msg["message"]
    code = (d.get("code") or {}).get("code")
    text = d["message"]
    if "does not refer to a reachable" in text:
        entry = re.match(r"`([^`]+)`", text)
        if entry and entry.group(1) in FOREIGN:
            foreign.add(entry.group(1))
        else:
            errors.append(f"unresolved config entry: {text}")
    if code is None:
        if d["level"] == "error" and not text.startswith(("aborting due to", "could not compile")):
            errors.append(f"unrelated compiler error: {text}")
        continue
    path = (re.search(r"use of a disallowed (?:method|type) `([^`]+)`", text)
            or re.search(r"holding a disallowed type across an await point `([^`]+)`", text))
    for sp in d["spans"]:
        if not sp.get("is_primary"):
            continue
        file = Path(sp["file_name"])
        if file.is_absolute() and file.is_relative_to(probe_root):
            file = file.relative_to(probe_root)
        at = (file.as_posix(), sp["line_start"])
        seen.setdefault(at, set()).add((code, path.group(1) if path else None))
        columns.setdefault((at, code, path.group(1) if path else None), set()).add(sp["column_start"])

for at, (lint_spec, path) in sorted(plants.items()):
    lints = set(lint_spec.split(","))
    drew = seen.get(at, set())
    for lint in sorted(lints):
        if not any(code == lint and (path is None or actual == path) for code, actual in drew):
            errors.append(f"{at}: did NOT draw {lint} {path or ''}; drew {sorted(drew)}")
        elif at in spans_wanted and len(columns.get((at, lint, path), ())) != spans_wanted[at]:
            got = sorted(columns.get((at, lint, path), ()))
            errors.append(f"{at}: wants {spans_wanted[at]} distinct spans of {lint}, drew columns {got}")
    if any(code not in lints or (path is not None and actual != path) for code, actual in drew):
        errors.append(f"{at}: plant drew an unrelated diagnostic: {sorted(drew)}")
for at in sorted(controls):
    if seen.get(at):
        errors.append(f"{at}: control drew {sorted(seen[at])}")
for at, codes in sorted(seen.items()):
    if at not in plants and at not in controls:
        errors.append(f"{at}: unmarked diagnostic {sorted(codes)}")
# nine decoder/enum, 41 stable APIs, two alias/UFCS bypasses, 11 containers,
# 11 slot types across an await, three discarded publishes, three whole
# listings, eleven unlinks and renames, two writes of a MANIFEST, eight std::env functions and two of their
# bypasses, three entry meter starts, two of the data directory's hold
if len(plants) < 108:
    errors.append(f"{len(plants)} plants; expected at least 108")
if messages == 0:
    errors.append("clippy produced no diagnostics; the probe did not run")

# The separate rustc call must reject exactly the configured API at its call
# span for its own unstable feature. Other compiler failures are not evidence.
unstable_root = probe_root / "unstable"
expected_files = {name for name, _ in UNSTABLE.values()}
if {p.name for p in unstable_root.glob("*.rs")} != expected_files:
    errors.append("unstable source census must contain only set_times.rs")
unstable_plants, unstable_seen = {}, set()
for path, (name, feature) in UNSTABLE.items():
    file = unstable_root / name
    if not file.is_file():
        errors.append(f"missing unstable probe: {name}")
        continue
    lines = file.read_text().splitlines()
    markers = [(n, line) for n, line in enumerate(lines, 1) if "// UNSTABLE" in line]
    if len(markers) != 1:
        errors.append(f"{name}: expected exactly one unstable-call marker")
        continue
    n, line = markers[0]
    if not line.endswith(f"// UNSTABLE E0658 {feature} {path}") or not re.search(
        rf"\b{re.escape(path)}\s*\(", line.split("//", 1)[0]
    ):
        errors.append(f"{name}:{n}: marker and source must name the configured unstable call")
        continue
    unstable_plants[(file.resolve(), n)] = (path, feature, line)

for raw in unstable_diag.read_text().splitlines():
    try:
        d = json.loads(raw)
    except ValueError:
        errors.append(f"non-JSON unstable compiler output: {raw}")
        continue
    code = (d.get("code") or {}).get("code")
    message, level = d.get("message", ""), d.get("level")
    # rustc's two terminal summaries contain no source diagnostic.
    if code is None and not d.get("spans") and (
        (level == "error" and message == "aborting due to 1 previous error")
        or (level == "failure-note" and message ==
            "For more information about this error, try `rustc --explain E0658`.")
    ):
        continue
    spans = [sp for sp in d.get("spans", []) if sp.get("is_primary")]
    if code != "E0658" or level != "error" or len(spans) != 1:
        errors.append(f"unrelated unstable-probe diagnostic: {code} {message}")
        continue
    sp = spans[0]
    at = (Path(sp["file_name"]).resolve(), sp["line_start"])
    expected = unstable_plants.get(at)
    if expected is None or at in unstable_seen:
        errors.append("unstable diagnostic is outside its call or was reported twice")
        continue
    path, feature, line = expected
    spelled = line[sp["column_start"] - 1:sp["column_end"] - 1]
    if (sp["line_end"] != at[1] or spelled != path
            or message != f"use of unstable library feature `{feature}`"):
        errors.append(f"unstable diagnostic does not identify {path} and {feature}")
        continue
    unstable_seen.add(at)
if unstable_exit != 1 or len(unstable_seen) != len(UNSTABLE):
    errors.append(f"unstable probe: exit {unstable_exit}, {len(unstable_seen)}/1 exact refusals")
disclosed = (f"; {len(foreign)} config entries not resolvable on {ARCH}, enforced on their own "
             f"architecture's leg: {', '.join(sorted(foreign))}" if foreign else "")
if errors:
    for error in errors:
        print(f"LINT-SCOPES violation: {error}")
    if disclosed:
        print(f"lint-scopes probe: {disclosed[2:]}")
    sys.exit(1)
print(f"lint-scopes probe OK: {len(plants)} exact lint/path plants, "
      f"{len(controls)} clean controls; 36 stable filesystem methods, three whole listings, eleven "
      "unlinks and renames, two MANIFEST writes, one catalog META write, one root add, three entry "
      "meter starts (scratch resolved-only), "
      "eight "
      f"std::env functions (four libc environment entries resolved-only), libc's fsync (resolved-only), two of a directory hold's "
      f"(its seven third-party entries resolved-only), five filesystem types, "
      f"three containers and 11 slot types across an await covered{disclosed}")
print("lint-scopes unstable probe OK: 1/1 pinned-stable refusal (E0658 fs_set_times); "
      "all 37 filesystem method bans retained")
