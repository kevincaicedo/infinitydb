#!/usr/bin/env bash
# The gates of a built release image, of the tarball of the same files and of
# their sources (ADR-0254 D3).
#
#   scripts/image-gates.sh <gate> <image> <lines> <out>
#   scripts/image-gates.sh scan <image>          a published image's scan: no line
#   scripts/image-gates.sh lines <subject> <lines>   each gate left its line for it
#
# <out> is what `scripts/release-build.sh --image <image> --sources <out>` left;
# <image> is its image.tar in Docker's store. The gates:
#
#   files    the image holds the files listed here and the licence texts, each
#            as <out>'s MANIFEST has it, and no other, in one layer
#   stamp    that MANIFEST is of this checkout's commit, whole, by its own recipe
#   libc     its libc.so.6 and loader are of the version the scanner is told of
#   size     the bytes of its files, summed, are under m1-gates.toml's
#            `image_size`; `docker image inspect` adds the compressed layers
#            or does not, by the store Docker runs on
#   smoke    it starts as docs/deployment.md says and answers, as another user on
#            a read-only root and in the least memory given there too; a stop is
#            clean, a volume's data is kept
#   tarball  <out>'s tarball holds the programs, the licences and the matrix, each
#            as that MANIFEST has it, no other file, and passes the smoke on a
#            distribution of glibc 2.34, the oldest it is made for
#   sources  sources.tar holds the source packages of the MANIFEST's libraries,
#            whole, its commit and the vendored crates, and nothing else
#   scan     Trivy finds no advisory of high or critical severity, by a database
#            of the last three days. One that Ubuntu has no mend for is accepted
#            by name and until a day, in deploy/trivy-ignore.yaml
#   verdict  each gate above left its line for these three files
#
# A gate judges the image, then copies with one fault planted, and is red when
# a copy passes or is refused for another reason. Then alone it appends its
# subject to the file <lines>: `<gate> <image.tar's digest> <the tarball's
# SHA-256> <sources.tar's digest>`, a digest being the name that a registry will
# give. So a gate that was skipped, that ended early or that read another file
# has no line, and `verdict` is red.
#
# Needs git, docker, jq, redis-cli, GNU tar, and the network for the scanner's
# database.
set -euo pipefail
export LC_ALL=C
root=$(cd "$(dirname "$0")/.." && pwd)

GATES="files stamp libc size smoke tarball sources scan"
# Rocky Linux 9 has glibc 2.34; Debian 11, with 2.31, must refuse the tarball.
OLDEST=rockylinux/rockylinux:9-minimal@sha256:96aef88435673089451d3ca68780d3f68936f19a03b15b685bff54e55b6ef3a5
TOO_OLD=debian:11-slim@sha256:e5b6442dd2e9684cf5e87d8338b5968f3b348636fc0be6d7850a381e3731a2bd
TRIVY=ghcr.io/aquasecurity/trivy:0.69.3@sha256:bcc376de8d77cfe086a917230e818dc9f8528e3c852f7b1aff648949b6258d1c

red() { echo "IMAGE GATE red: $*" >&2; exit 1; }

tmp=$(mktemp -d)
containers=""
planted=""
built=image-gates-planted:$$
cleanup() {
    # shellcheck disable=SC2086
    [ -z "$containers" ] || docker rm -fv $containers >/dev/null || true
    [ -z "$planted" ] || docker rmi -f "$built" >/dev/null 2>&1 || true
    rm -rf "${tmp:?}"
}
trap cleanup EXIT

# unpack <image>: its files as $tmp/image.tar, and where its libraries belong.
unpack() {
    local id
    case $(docker image inspect -f '{{.Architecture}}' "$1") in
        amd64) lib=lib/x86_64-linux-gnu loader=lib64/ld-linux-x86-64.so.2 ;;
        arm64) lib=lib/aarch64-linux-gnu loader=lib/ld-linux-aarch64.so.1 ;;
        *) red "$1 is of an architecture that does not ship" ;;
    esac
    id=$(docker create "$1")
    containers+=" $id"
    docker export -o "$tmp/image.tar" "$id"
}

# listing: `<bytes> <path>` of each file, without the empty ones Docker adds.
listing() {
    tar --numeric-owner -tvf "$tmp/image.tar" | awk '
        /^d/ || ($3 == 0 && $6 ~ /^(\.dockerenv|dev\/console|etc\/(hostname|hosts|mtab|resolv\.conf))$/) { next }
        { print $3, $6 }' | sort -k2
}

size_limit() (
    cd "$root"
    awk '/^id = "image_size"/ { row = 1 } row && /^threshold/ { print $3 * 1048576; exit }' docs/milestones/m1-gates.toml
)

check_files() {
    # The export shows the last state alone: what a layer hid would ship unseen.
    [ "$(docker image inspect -f '{{len .RootFS.Layers}}' "$1")" = 1 ] || red "the image has more than one layer"
    unpack "$1"
    listing | cut -d' ' -f2- >"$tmp/held"
    diff <({
        printf '%s\n' infinityd inf "$loader" "$lib/libc.so.6" "$lib/libgcc_s.so.1" \
            etc/lsb-release etc/os-release var/lib/dpkg/status.d/libc6 var/lib/dpkg/status.d/libgcc-s1
        printf '%s\n' LICENSE NOTICE LGPL-2.1 GPL-3 libc6.copyright gcc-16-base.copyright rust-std.html.gz | sed 's|^|licenses/|'
        sed -n 's|^[0-9a-f]*  \(licenses/crates/\)|\1|p' "$out/MANIFEST"
    } | sort) "$tmp/held" || red "the image's files (>) are not the listed ones (<)"
    mkdir "$tmp/held.d"
    tar -xf "$tmp/image.tar" -C "$tmp/held.d"
    (cd "$tmp/held.d" && xargs -d '\n' sha256sum <"$tmp/held") | sort >"$tmp/sums"
    comm -23 "$tmp/sums" <(sort "$out/MANIFEST") >"$tmp/other"
    [ ! -s "$tmp/other" ] || red "not as the MANIFEST has it: $(cut -d' ' -f3- "$tmp/other" | paste -sd' ' -)"
}

check_stamp() {
    local commit name
    commit=$(git -C "$root" rev-parse HEAD)
    for name in commit recipe; do
        grep -qxF "# $name $commit" "$out/MANIFEST" || red "the MANIFEST's $name is not $commit: $(grep "^# $name" "$out/MANIFEST")"
    done
}

check_libc() {
    local version
    unpack "$1"
    version=$(tar -xOf "$tmp/image.tar" var/lib/dpkg/status.d/libc6 | sed -n 's/^Version: //p')
    # Each of the two holds its version once.
    [ "$(tar -xOf "$tmp/image.tar" "$lib/libc.so.6" "$loader" | grep -aoF "GLIBC $version)" | wc -l)" = 2 ] ||
        red "libc.so.6 and its loader are not both of version $version, which the scanner is told"
}

check_size() {
    local bytes limit
    limit=$(size_limit)
    unpack "$1"
    bytes=$(listing | awk '{ sum += $1 } END { print sum + 0 }')
    echo "$bytes bytes of files; the gate is under ${limit:-no limit read}"
    [ "$bytes" -gt 0 ] && [ "$bytes" -lt "${limit:-0}" ] || red "$bytes bytes of files is no size under the gate"
}

# up <docker run's arguments>: a node under the documented profile, serving.
up() {
    node=$(docker run -d -p 127.0.0.1::6379 \
        --security-opt "seccomp=$root/deploy/seccomp/infinitydb-seccomp.json" "$@")
    containers+=" $node"
    serving
}
serving() {
    for _ in $(seq 100); do
        port=$(docker port "$node" 6379/tcp 2>/dev/null | sed 's/.*://') || true
        [ "$(redis-cli -p "${port:-1}" PING 2>&1)" != PONG ] || return 0
        [ "$(docker inspect -f '{{.State.Running}}' "$node")" = true ] || break
        sleep 0.2
    done
    docker logs "$node" >&2
    red "the image does not serve"
}
# ask <reply> <command>...: the commands on one connection, one a line.
ask() {
    local want=$1 got
    shift
    got=$(printf '%s\n' "$@" | redis-cli -p "$port" 2>&1 | paste -sd' ' -)
    [ "$got" = "$want" ] || red "\`$*\` answers \`$got\`, not \`$want\`"
}
# down: SIGTERM, with the grace time docs/deployment.md gives.
down() {
    local status
    docker stop -t 17 "$node" >/dev/null
    status=$(docker inspect -f '{{.State.ExitCode}}' "$node")
    [ "$status" = 0 ] || { docker logs "$node" >&2; red "a stop ends with status $status, not 0"; }
}

check_smoke() {
    local kv=('SET k v' 'GET k' "JSON.SET d \$ '{\"a\":1}'" 'JSON.GET d')
    up "$1"
    ask 'OK v OK {"a":1}' "${kv[@]}"
    down
    # The least memory that docs/deployment.md gives a node of four cells.
    up --user 65534 --read-only --memory 192m --memory-swap 192m "$1"
    ask 'OK v OK {"a":1}' "${kv[@]}"
    [ "$(docker exec "$node" /inf -h localhost PING)" = PONG ] || red "\`inf -h localhost\` gets no PONG in the image"
    down
    # And a node of one.
    up --memory 96m --memory-swap 96m "$1" --cells 1
    ask 'OK v OK {"a":1}' "${kv[@]}"
    down
    up -v /data "$1" --data-dir /data --device-probe off
    ask 'OK OK OK' 'INF.NS CREATE smoke MODE durable FSYNC everysec' 'INF.NS USE smoke' 'SET k v'
    down
    docker start "$node" >/dev/null
    serving
    ask 'OK v' 'INF.NS USE smoke' 'GET k'
    down
}

# on <base>: an image of the tarball unpacked over that distribution.
on() {
    local context=$tmp/context
    mkdir -p "$context"
    tar -xzf "$out"/infinitydb-*.tar.gz -C "$context" --strip-components=1
    diff "$context/MANIFEST" <(grep -E '^#|  (infinityd|inf|compat-matrix\.md|licenses/.*)$' "$out/MANIFEST") ||
        red "the tarball's MANIFEST (<) is not that of $out (>)"
    diff <(cd "$context" && find . ! -type d ! -path ./MANIFEST -printf '%P\n' | sort) \
        <(sed -n 's/^[0-9a-f]\{64\}  //p' "$context/MANIFEST" | sort) || red "the tarball's files (<) are not its MANIFEST's (>)"
    (cd "$context" && sha256sum --quiet -c MANIFEST) || red "the tarball's files are not as its MANIFEST has them"
    planted=$built
    printf 'FROM %s\nCOPY . /\nENTRYPOINT ["/infinityd"]\n' "$1" | docker build -q -t "$planted" -f - "$context" >/dev/null
}

check_tarball() {
    on "$OLDEST"
    check_smoke "$planted"
}

check_sources() {
    local held=$tmp/held.sources name version package sum bytes file
    mkdir "$held"
    "$root/scripts/release-publish.sh" files "$out/sources.tar" "$held"
    [ "$(grep -c '^# package ' "$out/MANIFEST")" = 2 ] || red "the MANIFEST does not name the two packages"
    while read -r _ _ package _ _ _ name version; do
        # A version's file name leaves out the epoch, which neither package has.
        package=${name}_$version.dsc
        [ -f "$held/$package" ] || red "no source package of $name $version"
        sed -n '/^Checksums-Sha256:/,/^[^ ]/s/^ //p' "$held/$package" >"$tmp/named"
        [ -s "$tmp/named" ] || red "$package names no file"
        echo "$package" >>"$tmp/listed"
        while read -r sum bytes file; do
            [ "$(sha256sum <"$held/$file")" = "$sum  -" ] || red "$file is not the $bytes bytes that $package names"
            echo "$file" >>"$tmp/listed"
        done <"$tmp/named"
    done < <(grep '^# package ' "$out/MANIFEST")
    file=$(cd "$held" && echo infinitydb-*.tar.gz)
    [ "# commit $(gunzip -c "$held/$file" | git get-tar-commit-id)" = "$(grep '^# commit ' "$out/MANIFEST")" ] ||
        red "$file is not of the MANIFEST's commit"
    tar -tzf "$held/crates-vendor.tar.gz" >"$tmp/vendored"
    grep -q '^vendor/io-uring/' "$tmp/vendored" || red "the vendored crates are not there"
    diff <(sort "$tmp/listed" - <<<"$file"$'\n'crates-vendor.tar.gz) <(cd "$held" && find . -type f -printf '%P\n' | sort) ||
        red "the sources (>) are not the ones asked for (<)"
}

check_scan() {
    local cache=${TRIVY_CACHE_DIR:-$HOME/.cache/trivy} accepted=$root/deploy/trivy-ignore.yaml made
    mkdir -p "$cache"
    [ "$(grep -c '^ *- id:' "$accepted")" = "$(grep -c '^ *expired_at: 20' "$accepted")" ] ||
        red "an advisory is accepted with no day in $accepted"
    docker save -o "$tmp/scan.tar" "$1"
    docker run --rm -v "$tmp/scan.tar:/scan.tar:ro" -v "$accepted:/accepted.yaml:ro" \
        -v "$cache:/root/.cache/trivy" "$TRIVY" image --input /scan.tar --severity HIGH,CRITICAL \
        --ignorefile /accepted.yaml --exit-code 1 --no-progress || red "the scan ends with status $?"
    # The database is made anew four times a day; an old one is green on what it
    # has not heard of.
    made=$(jq -er .UpdatedAt "$cache/db/metadata.json") || red "the scanner's database has no date"
    echo "the scanner's database is of $made"
    [ $(($(date -d "${TODAY:-now}" +%s) - $(date -d "$made" +%s))) -le $((3 * 86400)) ] ||
        red "the scanner's database is of $made, over three days old"
}

# faults <gate>: the faults that gate is shown.
faults() {
    case $1 in
        files) echo files-place files-byte files-licences ;;
        stamp) echo stamp-commit stamp-recipe ;;
        tarball) echo tarball-host tarball-byte tarball-link tarball-licences ;;
        sources) echo sources-package sources-commit sources-byte sources-extra ;;
        scan) echo date scan ;;
        *) echo "$1" ;;
    esac
}

# plant <fault> <image>: a copy with that fault, by $planted or $planted_out;
# the check that judges it, by $check, on which day, by $today; and what its red
# says, by $says.
plant() {
    local tree=$tmp/$1
    unpack "$2"
    mkdir "$tree"
    planted_out=$out check=${1%%-*} today=now
    case $1 in
        # The tarball's copies are no copies of the image.
        tarball-host) on "$TOO_OLD"; check=smoke says="version \`GLIBC_2.32' not found"; return ;;
        tarball-*)
            tar -xzf "$out"/infinitydb-*.tar.gz -C "$tree" --strip-components=1
            case $1 in
                tarball-byte) printf x >>"$tree/inf"; says='inf: FAILED' ;;
                tarball-link) ln -s /etc/passwd "$tree/libc.so.6"; says='< libc.so.6' ;;
                tarball-licences)
                    rm -r "$tree/licenses"
                    sed -i '/  licenses\//d' "$tree/MANIFEST"
                    says='  licenses/GPL-3'
                    ;;
            esac
            mkdir "$tree.out"
            tar -czf "$tree.out/infinitydb-planted.tar.gz" -C "$tmp" "$1"
            cp "$out/MANIFEST" "$tree.out/"
            planted_out=$tree.out
            return
            ;;
        stamp-*)
            planted_out=$tree says="the MANIFEST's ${1#stamp-} is not"
            sed "s/^# ${1#stamp-} .*/&-dirty/" "$out/MANIFEST" >"$tree/MANIFEST"
            return
            ;;
        sources-*)
            planted_out=$tree
            ln "$out/sources.tar" "$tree/" 2>/dev/null || cp "$out/sources.tar" "$tree/"
            cp "$out/MANIFEST" "$tree/"
            case $1 in
                sources-package) sed -i 's/^\(# package libc6 .*\)$/\1.1/' "$tree/MANIFEST"; says='no source package of glibc' ;;
                sources-commit) sed -i 's/^\(# commit \).*/\1of another/' "$tree/MANIFEST"; says="is not of the MANIFEST's commit" ;;
                sources-byte | sources-extra)
                    # One byte more in a package's file, or a file that nobody asked for.
                    printf 'FROM scratch\nCOPY %s /\n' '*' >"$tree.dockerfile"
                    mkdir "$tree.held"
                    "$root/scripts/release-publish.sh" files "$out/sources.tar" "$tree.held"
                    case $1 in
                        *-byte) printf x >>"$(echo "$tree.held"/glibc_*.debian.tar.xz)"; says='.debian.tar.xz is not the' ;;
                        *) echo x >"$tree.held/other"; says='> other' ;;
                    esac
                    planted=$built
                    docker build -q --provenance=false -t "$planted" -f "$tree.dockerfile" "$tree.held" >/dev/null
                    rm "$tree/sources.tar"
                    docker save -o "$tree/sources.tar" "$planted"
                    ;;
            esac
            return
            ;;
        date) planted=$2 check=scan today='4 days' says='over three days old'; return ;;
    esac
    tar -xpf "$tmp/image.tar" -C "$tree"
    case $1 in
        files-place) mv "$tree/$lib/libc.so.6" "$tree/lib/"; says='> lib/libc.so.6' ;;
        # No version is in arm64's file, so its bytes are what is held.
        files-byte) printf x >>"$tree/$lib/libgcc_s.so.1"; says="not as the MANIFEST has it: $lib/libgcc_s.so.1" ;;
        files-licences) rm -r "${tree:?}/licenses"; says='< licenses/GPL-3' ;;
        libc) sed -i 's/GLIBC 2/GLIBC 1/' "$tree/$loader"; says='are not both of version 2.' ;;
        size) truncate -s "$(size_limit)" "$tree/pad"; says='no size under the gate' ;;
        smoke) mv "$tree/$lib/libgcc_s.so.1" "$tree/"; says='libgcc_s.so.1: cannot open shared object file' ;;
        # Ubuntu 26.04's first libc6, whose high advisory a later one mends.
        scan)
            sed -i 's/^Version: .*/Version: 2.43-2ubuntu2/' "$tree/var/lib/dpkg/status.d/libc6"
            says=CVE-2026-136270
            ;;
    esac
    planted=$built
    tar -C "$tree" --owner=0 --group=0 --numeric-owner -cf - . |
        docker import -c 'ENTRYPOINT ["/infinityd"]' - "$planted" >/dev/null
}

# lines_whole <subject> <lines>: every gate's line for that subject is there.
lines_whole() {
    local gate missing=""
    for gate in $GATES; do
        grep -qxF "$gate $1" "$2" || missing+=" $gate"
    done
    [ -z "$missing" ] || red "no line of$missing for $1"
}

usage="usage: image-gates.sh ${GATES// /|}|verdict <image> <lines> <out>, or scan <image>, or lines <subject> <lines>"
if [ "${1:-}" = --check ] && [ $# -eq 4 ]; then # one check in a shell of its own, where `set -e` holds
    out=$4
    "check_$2" "$3"
    exit
fi
if [ "${1:-}" = lines ] && [ $# -eq 3 ]; then
    lines_whole "$2" "$3"
    exit
fi
case $#:${1:-} in
    2:scan) gate=scan lines="" out="" subject="" ;;
    4:*)
        gate=$1 lines=$3 out=$(cd "$4" && pwd)
        subject=$("$root/scripts/release-publish.sh" digest "$out/image.tar" "$2")
        sum=$(sha256sum "$out"/infinitydb-*.tar.gz)
        sources=$("$root/scripts/release-publish.sh" digest "$out/sources.tar")
        subject+=" ${sum%% *} $sources"
        ;;
    *) red "$usage" ;;
esac
image=$(docker image inspect -f '{{.Id}}' "$2")
case " $GATES verdict " in *" $gate "*) ;; *) red "$usage" ;; esac
if [ "$gate" = verdict ]; then
    lines_whole "$subject" "$lines"
    for gate in $GATES; do
        grep -vxF "$gate $subject" "$lines" >"$tmp/less" || true
        ! (lines_whole "$subject" "$tmp/less") 2>/dev/null || red "a missing line of $gate passes"
    done
    echo "IMAGE GATES OK: $GATES, of $subject"
    exit
fi
"$BASH" "$0" --check "$gate" "$image" "$out"
for fault in $(faults "$gate"); do
    plant "$fault" "$image"
    if seen=$(TODAY=$today "$BASH" "$0" --check "$check" "$planted" "$planted_out" 2>&1); then
        red "$gate passes on its planted fault, $fault"
    fi
    case $seen in
        *"$says"*) ;;
        *) printf '%s\n' "$seen" >&2; red "$gate refuses the fault $fault without \`$says\`" ;;
    esac
done
if [ -n "$lines" ]; then echo "$gate $subject" | tee -a "$lines"; fi
