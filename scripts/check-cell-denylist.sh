#!/usr/bin/env bash
# Cell-code deny list (M0-S06): no async runtimes, no std sync primitives,
# no thread spawn/park/sleep, no std channels inside cell-resident crates.
# Backstops clippy.toml (type-resolved for Mutex/RwLock/Condvar/sleep;
# this grep is the only enforcement for the rest).
# M4.5-S36 (ADR-0088): no ambient clocks or randomness either — L7's
# injected-time rule was enforced by convention until the device budget
# became the first clock consumer added since it was written. libc's three
# clocks are read here by text too: clippy.toml's entries for them resolve but
# have no plant (ADR-0106 D7). `time` is a common word, so it is read as libc's
# in its path, in a one-line import group, and as a bare call in a file that
# names libc, which is how a glob, a renamed crate, a group over lines or a
# path over lines calls it.
# ADR-0209 D4: no process environment either. A read takes std's
# process-wide lock and scans the whole block, and its value is ambient
# input. ENV_PATTERN is the second reader of clippy.toml's std::env entries,
# by text, and the proven reader of libc's getenv, setenv, unsetenv and
# putenv, whose clippy entries resolve but have no plant (ADR-0209 A1); it
# carries glibc's secure_getenv and clearenv, which no portable entry names.
# No denylist-allow marker admits one of its hits.
# ADR-0222 D3: nor does cell code drop a data directory's lock, or drop or
# free the entry of a ring's file table that holds it. HOLD_PATTERN is the
# proven reader of clippy.toml's seven third-party entries, which resolve but
# have no plant: `flock` (libc's call and its fcntl struct), libc's `syscall`
# (with `SYS_io_uring_register`, a constant clippy cannot name), io_uring's
# `unregister_files`, `register_files_update`, `FilesUpdate`,
# `DestinationSlot` and `types::Fixed`, the last as a bare word too in a file
# that names io_uring. A foreign function's `link_name` and inline assembly are
# the call under no name either gate reads: `asm`, `global_asm` and `naked_asm`
# are read as words, since an import that renames one spells it, on whatever
# line. Clippy's `disallowed-macros` resolves their paths and draws nothing at a
# use of a built-in macro. One site is admitted: the release at a clean stop
# (D4), the one line HOLD_RELEASE_LINE of HOLD_RELEASE, character for character.
# Nor does the server name inf-store's `TieredLookup`: its cold answer is the
# first slot of a key's fingerprint, whosever record, which a command that
# slept must not compare with the record it chose. It searches with
# `KeySearch` and asks again with `still_at`. No marker admits one.
# ADR-0250 (class answer 4): nor does a second place of cell code apply a
# boot's deadline or commit its indexes. `replay_expire_at` kills a document
# and `commit_ready` makes a loaded tree serve, and between them stands the
# reconciliation: each is called on the one line of BOOT_CALLS, character for
# character, in the file named beside it. No marker admits another, and a call
# that left its line fails the gate: a renamed one would be guarded by nothing.
# The simulator is no cell code, and two words of it are read here all the
# same: its sources and its test roots never name the engine's `RecoveredUnit`,
# nor `open_cell_log`, which answers with the one it read. Its oracles judge
# the unit an engine wrote, so they read it by the harness's own decoder,
# `unit::read_unit`; a unit read by the engine would be the engine's own word.
# No marker admits either, a comment that names it included.
#
# Review 2026-08-30, P1 (F-L00-01, F-L17-03, F-L18-05, F-L19-16,
# F-L20-01) — ADR-0106: the list named `crates/inf-server/src/cell`, a
# directory that did not exist, and `[ -d ] || continue` skipped it
# silently, so the command plane was never scanned and the script said
# OK for the whole life of the crate; inf-log and inf-query were never
# listed; the header promised "no thread spawn" with no spawn pattern.
# Now:
#   - the scanned set is scripts/cell-crates.sh (default-in, exclusions
#     with reasons); a missing directory or an empty set is a FAILURE;
#   - test-only modules are stripped by scripts/strip-test-modules.awk
#     (wall clocks for scratch-dir names live there legitimately);
#   - a sanctioned site carries `denylist-allow: <reason>` on its own
#     line or the line above (the control thread, the boot prefetch
#     thread, the injected clock's origin); a bare marker fails;
#   - the scope line discloses crates/files/lines scanned, lines
#     stripped and every allowed site.
set -euo pipefail
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
cd "${INF_CHECK_ROOT:-$SCRIPT_DIR/..}"
# shellcheck source=cell-crates.sh
. "$SCRIPT_DIR/cell-crates.sh"
STRIP="$SCRIPT_DIR/strip-test-modules.awk"

# One ERE; awk dynamic-regex safe (no backslash escapes).
PATTERN='tokio::|async_std::|std::sync::Mutex|std::sync::RwLock|std::sync::Condvar|std::sync::mpsc|thread::sleep|thread::spawn|thread::Builder|thread::park|Instant::now|SystemTime::now|clock_gettime|gettimeofday|libc::([{]([^}]*[^A-Za-z0-9_])?)?time([^A-Za-z0-9_]|$)|rand::'
# `env::var` covers var_os, vars and vars_os; `getenv` covers secure_getenv;
# `setenv` covers unsetenv. A hit is red with or without a marker.
ENV_PATTERN='env::var|env::set_var|env::remove_var|env::temp_dir|env::home_dir|getenv|setenv|putenv|clearenv'
HOLD_PATTERN='flock|unregister_files|register_files_update|FilesUpdate|DestinationSlot|types::Fixed|libc::syscall|(^|[^A-Za-z0-9_])syscall[[:space:]]*[(]|SYS_io_uring_register|link_name|(^|[^A-Za-z0-9_])(global_|naked_)?asm([^A-Za-z0-9_]|$)'
HOLD_RELEASE='crates/inf-runtime/src/uring.rs'
HOLD_RELEASE_LINE='let given_back = self.ring.submitter().unregister_files(); // denylist-allow: clean stop'
SEARCH_SCOPE='crates/inf-server/src/'
SEARCH_PATTERN='(^|[^A-Za-z0-9_])TieredLookup([^A-Za-z0-9_]|$)'
BOOT_PATTERN='[.:](replay_expire_at|commit_ready)([^A-Za-z0-9_]|$)'
BOOT_CALLS='crates/inf-store/src/keyspace.rs|store.replay_expire_at(key, at, now).map_err(ReplayError::Store)?;
crates/inf-server/src/recover.rs|for row in sidecar.commit_ready(ks, reconciled) {'
HARNESS='bins/inf-sim'
HARNESS_PATTERN='(^|[^A-Za-z0-9_])(RecoveredUnit|open_cell_log)([^A-Za-z0-9_]|$)'
MARKER='denylist-allow'

# Each listing is read whole before its loop, so a walk that fails fails the gate.
crate_set=$(cell_crate_dirs) || {
    echo "DENY-LIST SCOPE ERROR: the cell crate set is unknown (scripts/cell-crates.sh, above)"
    exit 2
}
DIRS=()
while IFS= read -r dir; do DIRS+=("$dir"); done <<<"$crate_set"

fail=0
files=0
lines=0
stripped=0
allowed=0
releases=0
boot_calls=0
boot_files=""
for dir in "${DIRS[@]}"; do
    listing=$(find "$dir" -name '*.rs' | sort) || {
        echo "DENY-LIST SCOPE ERROR: the walk of $dir failed, so its files are unread"
        exit 2
    }
    # Files declared `mod name;` under a test-only attribute are test-only
    # in their entirety (report mode names them); everything else is scanned.
    testfiles=""
    while IFS= read -r f; do
        [ -n "$f" ] || continue
        # A file the gate cannot read fails it here, before any read whose status is lost.
        [ -f "$f" ] && [ -r "$f" ] || {
            echo "DENY-LIST SCOPE ERROR: $f cannot be read, so it is unscanned"
            exit 2
        }
        while read -r key value; do
            [ "$key" = "modfile" ] || continue
            testfiles="$testfiles
$(dirname "$f")/$value.rs
$(dirname "$f")/$value/mod.rs"
        done < <(awk -v mode=report -f "$STRIP" "$f")
    done <<<"$listing"
    while IFS= read -r f; do
        [ -n "$f" ] || continue
        case "$testfiles" in *"
$f"*) continue ;; esac
        report=$(awk -v mode=report -f "$STRIP" "$f")
        if printf '%s\n' "$report" | grep '^unterminated' >/dev/null; then
            echo "DENY-LIST SCOPE ERROR: $f — a test-only module never closed at its own indent"
            echo "  (the stripper would have blanked the rest of the file; run cargo fmt or fix the module)"
            fail=1
            continue
        fi
        n=$(wc -l < "$f")
        s=$(printf '%s\n' "$report" | awk '$1 == "stripped" { print $2 }')
        files=$((files + 1))
        lines=$((lines + n))
        stripped=$((stripped + s))
        # A hit is allowed when its line or the line above carries the
        # marker WITH a reason; full-line comments never execute. An
        # environment hit is never allowed, nor the server's use of the
        # store's lookup. A hold hit is never allowed but for the release's,
        # its whole line.
        out=$(awk -f "$STRIP" "$f" | awk -v pat="$PATTERN" -v envpat="$ENV_PATTERN" -v marker="$MARKER" \
            -v holdpat="$HOLD_PATTERN" -v releaseline="$HOLD_RELEASE_LINE" \
            -v release="$([ "$f" = "$HOLD_RELEASE" ] && echo 1 || echo 0)" \
            -v bootpat="$BOOT_PATTERN" -v bootline="$(printf '%s\n' "$BOOT_CALLS" | sed -n "s#^$f|##p")" \
            -v searchpat="$SEARCH_PATTERN" -v search="$(case "$f" in "$SEARCH_SCOPE"*) echo 1 ;; *) echo 0 ;; esac)" '
            function reason(s) { sub("^.*" marker ":[[:space:]]*", "", s); return s }
            function trimmed(s) { gsub(/^[[:space:]]+|[[:space:]]+$/, "", s); return s }
            function calls_time(s) {
                gsub(/(^|[^A-Za-z0-9_])fn[[:space:]]+time[[:space:]]*[(]/, "", s)
                return s ~ /(^|[^A-Za-z0-9_.])time[[:space:]]*[(]/
            }
            function judge(n, s,    code, withreason) {
                code = (s !~ /^[[:space:]]*\/\//)
                withreason = marker ":[[:space:]]*[^[:space:]]"
                if (code && s ~ envpat) {
                    print "V " n ": " s "   <-- the process environment: no " marker " marker admits it"
                } else if (code && (s ~ holdpat || (uring && s ~ /(^|[^A-Za-z0-9_])Fixed([^A-Za-z0-9_]|$)/))) {
                    if (release == 1 && trimmed(s) == releaseline) { print "H " n ": " reason(s) }
                    else { print "V " n ": " s "   <-- the data directory hold: no " marker " marker admits it but one release" }
                } else if (code && s ~ bootpat) {
                    if (trimmed(s) == bootline && ++boots == 1) { print "B " n }
                    else print "V " n ": " s "   <-- a boot applies a deadline and commits its indexes in one place each: no " marker " marker admits another"
                } else if (code && search == 1 && s ~ searchpat) {
                    print "V " n ": " s "   <-- the server searches with KeySearch and still_at: no " marker " marker admits it"
                } else if (code && (s ~ pat || (libc && calls_time(s)))) {
                    if (s ~ withreason) { print "A " n ": " reason(s) }
                    else if (prev ~ withreason) { print "A " n ": " reason(prev) }
                    else if (s ~ marker || prev ~ marker) { print "V " n ": " s "   <-- " marker " marker without a reason" }
                    else { print "V " n ": " s }
                }
                prev = s
            }
            { text[NR] = $0 }
            $0 !~ /^[[:space:]]*\/\// && /io_uring/ { uring = 1 }
            $0 !~ /^[[:space:]]*\/\// && /(^|[^A-Za-z0-9_])libc([^A-Za-z0-9_]|$)/ { libc = 1 }
            END { for (n = 1; n <= NR; n++) judge(n, text[n]) }')
        [ -n "$out" ] || continue
        while IFS= read -r row; do
            case "$row" in
                A\ *) allowed=$((allowed + 1)); echo "  allowed $f:${row#A }" ;;
                H\ *)
                    releases=$((releases + 1))
                    echo "  allowed $f:${row#H }"
                    [ "$releases" -le 1 ] || {
                        echo "DENY-LISTED in cell code: $f:${row#H }   <-- a second release of the data directory hold"
                        fail=1
                    }
                    ;;
                B\ *)
                    boot_calls=$((boot_calls + 1))
                    boot_files="$boot_files $f "
                    ;;
                V\ *) echo "DENY-LISTED in cell code: $f:${row#V }"; fail=1 ;;
            esac
        done <<< "$out"
    done <<<"$listing"
done

# A fixture holds the files its case names; this tree holds both.
while IFS='|' read -r f line; do
    [ -f "$f" ] || [ -z "${INF_CHECK_ROOT:-}" ] || continue
    case "$boot_files" in *" $f "*) ;; *)
        echo "DENY-LIST SCOPE ERROR: $f does not hold its boot call, so the rule guards nothing there: $line"
        fail=1
        ;;
    esac
done <<<"$BOOT_CALLS"

# A fixture root may hold no simulator; this tree does.
if [ -d "$HARNESS" ] || [ -z "${INF_CHECK_ROOT:-}" ]; then
    named=0
    hits=$(grep -rnE --include='*.rs' "$HARNESS_PATTERN" "$HARNESS") || named=$?
    [ "$named" -le 1 ] || {
        echo "DENY-LIST SCOPE ERROR: the walk of $HARNESS failed, so its files are unread"
        exit 2
    }
    while IFS= read -r hit; do
        [ -n "$hit" ] || continue
        echo "DENY-LISTED in the simulator: $hit   <-- an oracle reads the unit by unit::read_unit: no $MARKER marker admits the engine's"
        fail=1
    done <<<"$hits"
fi

if [ "$files" -eq 0 ]; then
    echo "DENY-LIST SCOPE ERROR: no .rs files found under: ${DIRS[*]}"
    exit 1
fi
# The scope line is printed on both verdicts: what was scanned is part of
# the evidence either way.
scope="${#DIRS[@]} crates, $files files, $lines lines scanned, $stripped test-only lines stripped, $allowed allowed sites, $releases release of a directory hold, $boot_calls of 2 boot calls"
if [ "$fail" -ne 0 ]; then
    echo "cell deny-list FAILED ($scope)"
    echo "Cell code must not block, lock, spawn, or read ambient time/randomness (L1/L6/L7)."
    echo "Sanctioned control-plane sites carry '$MARKER: <reason>' on the line or the one above;"
    echo "the process environment has no sanctioned site (ADR-0209 D4), and the data directory's hold"
    echo "one, the release at a clean stop (ADR-0222 D3, D4)."
    exit 1
fi
echo "cell deny-list OK ($scope)"
cell_crate_exclusions
