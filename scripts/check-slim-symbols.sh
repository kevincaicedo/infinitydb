#!/usr/bin/env bash
# The libraries built without an engine hold none of its code (L11). Two builds, each alone,
# since the workspace's one turns every feature on:
#
#   core       inf-server and inf-store with no default feature: no document and no query engine
#   documents  inf-server with `doc`: no query engine, and nothing of the server that serves INF.QL.
#              It must show the document engine's symbols: `--features inf-server/doc` over two
#              packages turned nothing on, and read the core a second time as this build.
#
# `nm` names every symbol a library defines, and `cargo tree` every crate it links. Each library must
# show symbols of its own crate, as many as its floor, and each build those it is built to hold, or
# the reading is of nothing. What is forbidden must exist under its name in this tree: an engine
# renamed would be forbidden by a name that nothing has.
#
#   check-slim-symbols.sh              the planted libraries, then both builds; exit 1 on a symbol
#   check-slim-symbols.sh --self-test  the planted libraries alone: seconds, no build of the tree
set -euo pipefail
cd "$(dirname "$0")/.."
target=$(./scripts/target-root.sh --print)

red() { echo "check-slim-symbols: $*" >&2; exit 1; }

# judge <build> <its own symbols, in words> <forbidden symbols> <forbidden crates> <tree> <library...>
judge() {
    local build=$1 held=$2 symbols=$3 crates=$4 tree=$5 names="" found library own count
    shift 5
    for library in "$@"; do
        own=$(basename "$library" .rlib) own=${own#lib}
        [ -f "$library" ] || red "$build: there is no $library"
        # A library's metadata member is no object: nm says so on stderr and reads the rest.
        found=$(nm -C --defined-only "$library" 2>/dev/null) || [ -n "$found" ] || red "$build: nm read nothing of $library"
        count=$(grep -c "$own::" <<<"$found") || true
        [ "$count" -ge "$FLOOR" ] || red "$build: $count symbols of $own in $library, under $FLOOR, so this reading judges nothing"
        names+=$found$'\n'
    done
    [ -n "$tree" ] || red "$build: cargo named no crate that it links"
    for own in $held; do
        grep -Eq "$own" <<<"$names" || red "$build: no symbol of $own, so this reading judges nothing"
    done
    found=$(grep -E "$symbols" <<<"$names" | head -3) || true
    [ -z "$found" ] || red "$build: symbols of an engine it is built without:"$'\n'"$found"
    found=$(grep -E "$crates" <<<"$tree" | head -3) || true
    [ -z "$found" ] || red "$build: it links an engine it is built without:"$'\n'"$found"
    echo "check-slim-symbols: $build: $(grep -c . <<<"$names") symbols, 0 of $symbols"
}

# Under half of the smallest library's own symbols, 1,329 on 2026-12-28: one that is stripped, emptied
# or another's is far below it.
FLOOR=600

CORE_HELD='inf_server:: inf_store::' DOCUMENT_HELD='inf_server:: inf_doc::'
CORE_SYMBOLS='inf_(doc|query)::' CORE_CRATES='inf-(doc|query) v'
DOCUMENT_SYMBOLS='inf_query::|inf_server::plane::query::' DOCUMENT_CRATES='inf-query v'

self_test() {
    FLOOR=1 # a planted library holds one symbol
    dir=$(mktemp -d) # not local: the trap runs past this function
    trap 'rm -rf "${dir:?}"' EXIT
    # library <crate> <path of a function in it>: a real library with that one symbol.
    library() {
        local body="#[inline(never)] pub fn ${2##*::}() {}" part
        for part in $(tac -s ' ' <<<"$(sed 's/::[^:]*$//; s/::/ /g' <<<"$2") "); do
            [ "$part" = "$1" ] || body="pub mod $part { $body }"
        done
        echo "$body" | rustc --crate-type rlib --crate-name "$1" --out-dir "$dir" -
    }
    local wrong=0
    # expect <what> <exit> <words> <judge's arguments...>
    expect() {
        local what=$1 code=$2 words=$3 said got=0
        shift 3
        said=$(judge "$@" 2>&1) || got=$?
        if [ "$got" = "$code" ] && [[ $said == *"$words"* ]]; then return; fi
        echo "SELF-TEST red: $what: exit $got, said: $said" >&2
        wrong=1
    }
    library inf_store inf_store::kept
    library inf_server inf_server::plane::kept
    library inf_query inf_query::planted
    library inf_doc inf_doc::planted
    local own=("$dir/libinf_server.rlib" "$dir/libinf_store.rlib")
    local core=(core "$CORE_HELD" "$CORE_SYMBOLS" "$CORE_CRATES")
    local documents=(documents "$DOCUMENT_HELD" "$DOCUMENT_SYMBOLS" "$DOCUMENT_CRATES")
    expect "the core alone" 0 "0 of" "${core[@]}" "inf-store v0" "${own[@]}"
    expect "the documents alone" 0 "0 of" "${documents[@]}" "inf-doc v0" "${own[@]}" "$dir/libinf_doc.rlib"
    expect "a query symbol in the core" 1 "inf_query::planted" "${core[@]}" "inf-store v0" "${own[@]}" "$dir/libinf_query.rlib"
    expect "a query symbol in the documents" 1 "inf_query::planted" "${documents[@]}" "inf-doc v0" "${own[@]}" "$dir/libinf_doc.rlib" "$dir/libinf_query.rlib"
    expect "a document symbol in the core" 1 "inf_doc::planted" "${core[@]}" "inf-store v0" "${own[@]}" "$dir/libinf_doc.rlib"
    expect "a query crate linked, no symbol left" 1 "links an engine" "${documents[@]}" "inf-query v0.0.0" "${own[@]}" "$dir/libinf_doc.rlib"
    expect "a build without a library it holds" 1 "no symbol of inf_server::" "${core[@]}" "inf-store v0" "$dir/libinf_store.rlib"
    expect "a library that is not there" 1 "there is no" "${core[@]}" "inf-store v0" "${own[@]}" "$dir/libinf_none.rlib"
    expect "a tree that cargo did not give" 1 "named no crate" "${core[@]}" "" "${own[@]}"
    cp "$dir/libinf_store.rlib" "$dir/libinf_other.rlib"
    expect "another crate's library under this name" 1 "0 symbols of inf_other" "${core[@]}" "inf-store v0" "${own[@]}" "$dir/libinf_other.rlib"
    strip --strip-all -o "$dir/libinf_bare.rlib" "$dir/libinf_server.rlib" 2>/dev/null || : >"$dir/libinf_bare.rlib"
    expect "a library with its names stripped" 1 "libinf_bare.rlib" "${core[@]}" "inf-store v0" "${own[@]}" "$dir/libinf_bare.rlib"
    FLOOR=2
    expect "fewer symbols than the floor" 1 "under 2" "${core[@]}" "inf-store v0" "${own[@]}"
    FLOOR=1
    expect "the core read as the documents build" 1 "no symbol of inf_doc::" "${documents[@]}" "inf-doc v0" "${own[@]}"
    library inf_server inf_server::plane::query::planted
    expect "the server's own statement code" 1 "plane::query::planted" "${documents[@]}" "inf-doc v0" "${own[@]}" "$dir/libinf_doc.rlib"
    [ $wrong = 0 ] && echo "check-slim-symbols: self-test ok, 14 cases"
    return $wrong
}

(self_test)
[ "${1:-}" != --self-test ] || exit 0

for named in crates/inf-doc/Cargo.toml crates/inf-query/Cargo.toml crates/inf-server/src/plane/query.rs; do
    [ -f "$named" ] || red "$named is not there: what this script forbids has another name now"
done

# built <build> <its own> <forbidden symbols> <forbidden crates> <libraries, in words> <cargo's arguments...>: one build
# and its reading, before the next takes the libraries' names.
built() {
    local build=$1 held=$2 symbols=$3 crates=$4 libraries=() library tree
    for library in $5; do libraries+=("$target/debug/lib$library.rlib"); done
    shift 5
    cargo build --quiet "$@"
    tree=$(cargo tree "$@" -e normal,build)
    judge "$build" "$held" "$symbols" "$crates" "$tree" "${libraries[@]}"
}
built core "$CORE_HELD" "$CORE_SYMBOLS" "$CORE_CRATES" "inf_server inf_store" \
    -p inf-server -p inf-store --no-default-features
built documents "$DOCUMENT_HELD" "$DOCUMENT_SYMBOLS" "$DOCUMENT_CRATES" "inf_server" \
    -p inf-server --no-default-features --features doc
