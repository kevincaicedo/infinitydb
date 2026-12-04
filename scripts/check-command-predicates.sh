#!/usr/bin/env bash
# Command-predicate ratchet (ADR-0143 D8, A1.4, A2.3): what a command is lives in
# its row, so code that decides by a command's identity outside the row is a
# list some new command must join. Nine shapes find that code, over both id
# spaces: the legacy registry's `CommandId` and `CommandMeta`, and the command
# table's `TableId`, `SubId`, `Resolved`, `Form`, `Forms`, `SubRow`, `Listed`
# and `CommandRow`.
#   S1  a function with a parameter of one of those types (or `self` in an
#       `impl` of one) whose return type is `bool`;
#   S2  `matches!` naming an id path (`CommandId::…`, `TableId::…`, `SubId::…`,
#       `Forms::…`), wherever it stands;
#   S3  `==` or `!=` beside an id path;
#   S4  a byte-string literal compared (`==`, `!=`, `eq_ignore_ascii_case`, a
#       match arm) in a file of the dispatch layer: the files that call
#       `OriginGuards::check`, `ExecGuards::check` or the table's `resolve`, and
#       the files that hold an S7 site; the set is derived and printed;
#   S5  a literal equal, ASCII case ignored, to a command's name, compared
#       (`==`, `!=`, `eq_ignore_ascii_case`, a match arm), in a list of two or
#       more such names, or as a `name:` field of a static table outside inf-wire;
#   S6  a call of the registry's `lookup`, or the table's `resolve` or
#       `resolve_name` (a turbofish before its `(` or none), outside an entry
#       point, or a path to one taken as a value (a `fn` pointer, a `map`
#       argument), which no entry point admits; `resolve_name` at any root (an
#       alias, a `crate::` re-export);
#   S7  a `match`, `if let`, `while let` or `let … else` whose patterns name an
#       id path: the forests;
#   S8  a function, `From`, `TryFrom`, `Into` or `TryInto` from a table type to
#       a legacy one;
#   S9  an id path (`CommandId::…`, `TableId::…`, `SubId::…`) anywhere else: a
#       list, a tuple, `.eq`, `.contains`, an index; a row where no S1 to S3 or
#       S7 row counts the function's paths. A macro variable after the `::`
#       (`CommandId::$v`) is a path; an `as` cast of a binding typed
#       `CommandId` (a function's or a closure's parameter, a `let`, or `self`
#       in an `impl` of it) counts as one; and a form's slot
#       (`SubId::slot`, private to the table's module) read by any path
#       (`.slot`, `<SubId>::slot`) anywhere but `check_rows`'s `mark` is a
#       table site.
# A `macro_rules!` body is read as code, where it is written.
# Refused in both spaces, with no row: a `use` that renames an id enum or
# imports its variants, or whose path holds a macro variable, or that renames
# `lookup`, `resolve` or `resolve_name`; a `use` or `extern crate` that
# renames `inf_wire`; a `type` alias of an id enum; `Self::` in an `impl` of
# one: each hides a path or a call from every shape.
# The build refuses an `as` cast of a `TableId` or `SubId` (each has an
# uninhabited variant), `RowIndex::find` outside the table's module in a
# shipped build (private, `pub` under `test` or `fuzzing`), and a catch-all
# arm, `_` or a binding, over a visible variant of an id enum (clippy's
# `wildcard_enum_match_arm`, denied outside tests in inf-wire and inf-server).
# A site is counted in the function that holds it (`mod::Type::fn`, or the
# `const`/`static` item, or `<module>`); one outside any function or item (a
# macro's body) counts itself.
#
# The legacy sites are the baseline, docs/command-predicates.tsv, one row a
# `shape<TAB>count<TAB>file<TAB>fn`: for S1 to S3, S7 and S9 the count is the
# `CommandId::` paths the function names and its casts of a binding typed
# `CommandId`, for S4 to S6 its literals, calls and values.
# A count never rises, a site with no row is red, and a row whose count fell
# or whose site is gone is red until it comes down. The table's types have no
# row: a site over one is red from the first commit, except the matches the
# table admits (ADMITTED in command_predicates.py: one `match` on `Forms` in each of `resolve`,
# `rows`, `Forms::check` and `check_rows`, `check_rows`'s private slot of a
# `SubId`, and the lanes' matches on `SubId` as they land), each listed on the
# OK line, and the table's ids as test data (TABLE_DATA: fixture rows and the
# literal models, an exact count per function or item). Such a match names no
# catch-all arm, `_` or a lone binding, an outer attribute before it or none
# (clippy's `wildcard_enum_match_arm` skips the hidden uninhabited variant, so
# a binding that catches only it builds), and admits its arms' patterns alone: a path in an arm's guard or
# body is a site as anywhere else.
#
# The baseline is held against its approved copies (HEAD when the tree has
# edits, the base branch tip, its introducing commit): no row or count may
# exceed a copy's, so a rise cannot arrive with its own row, except where this
# gate reads the site in the copy's own source at no lower count (a shape the
# copy's gate lacked); the row maximum may pass a copy's by those rows alone.
# A renamed file
# keeps its rows (git's rename detection); a function split or renamed is a
# site with no row. COMMAND_PREDICATE_ROWS_MAX is the baseline's row count and
# only falls, held against the gate's own approved copies. The census canary:
# `--census <file>` is red unless the baseline <file> holds a row for each list
# ADR-0143 names in D8 and A1.4, and each one found since (KNOWN in
# command_predicates.py); the self-test runs it on the tree's baseline, and a
# list leaves KNOWN with its row, when it moves into the table.
#
# A per-site `command-predicate-allow: <why>` comment, on the site's line or
# the comment line above it, marks a site and admits none: a legacy site it
# marks is counted as any other, and it may mark only a baselined legacy site
# or an entry point (ENTRY_POINTS in command_predicates.py: the two fork
# sites, the table lane's entry, and the oracles that judge `resolve`, each
# admitting exactly one site, uncounted, listed on the OK line). A marker on
# any other site is red, as is one without a reason; the markers are printed.
#
# Scope: every .rs file under crates/ (fuzz targets included), bins/ and tests/,
# test modules included: no module is exempt. Comments and the text inside
# literals are not code. The gate asserts it read bins/inf-sim/src/harness.rs
# and tests/compat/tests/node_twin.rs, that S4's set holds
# crates/inf-server/src/plane/{dispatch,scatter}.rs (and guards.rs and
# table_lane.rs once they exist), and that the registry's names were read.
# Trading inside one function (an arm out, another in) keeps a count level:
# review holds it, and the OK line prints each function whose named ids moved
# against the base tip. `--inventory` prints every site as a baseline row.
#
# What a text scan cannot see is held by review, L13's last rung; each one
# found is a shape and a plant here, or a refusal by the build, before the
# next merge:
# - code a proc macro, a build script or an `include!` of a file outside the
#   scope writes, and a name a macro pastes together;
# - an id enum handed to a macro (`$e::$v`, with `$e` given `CommandId`);
# - a decision a trait impl or a derive carries over the enums with no path
#   or match written: a set or map keyed by ids filled from values (`Hash`,
#   `Ord`), an id's `Debug` text, `core::mem::discriminant`, a generic bound
#   (`T: PartialEq<SubId>`);
# - a list or a comparison built from id values with no path written
#   (`[a.sub(), b.sub()]`, `a.sub() == b.sub()`), and a cast of a `CommandId`
#   bound with no type written (an untyped `let` or closure argument, a
#   pattern's binding) or of a field;
# - a third fork that calls an entry point's own function from a new site,
#   or one inside the table's module that calls `RowIndex::find`;
# - `lookup` or `resolve` re-exported and called through `crate::` from
#   another file, or through a dependency renamed in a manifest
#   (`package = "inf-wire"`).
#
# INF_CHECK_ROOT=<dir> reads another tree (the self-test's fixtures);
# INF_COMMAND_PREDICATES_BASE_REF=<ref> names the base tip (default origin/main).
set -euo pipefail
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
cd "${INF_CHECK_ROOT:-$SCRIPT_DIR/..}"
COMMAND_PREDICATE_ROWS_MAX=246
MODE=check
CENSUS_FILE=""
case "${1:-}" in
"") ;;
--inventory) MODE=inventory ;;
--census)
    MODE=census
    CENSUS_FILE=${2:?"--census needs a baseline file"}
    ;;
*)
    echo "usage: $0 [--inventory | --census <file>]" >&2
    exit 2
    ;;
esac
INF_SCRIPT_DIR="$SCRIPT_DIR" INF_MODE="$MODE" INF_CENSUS_FILE="$CENSUS_FILE" \
INF_BASE_REF="${INF_COMMAND_PREDICATES_BASE_REF:-origin/main}" \
exec python3 -B "$SCRIPT_DIR/command_predicates.py"
