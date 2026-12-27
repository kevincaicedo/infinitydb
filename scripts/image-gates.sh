#!/usr/bin/env bash
# The gates of a built release image and of the tarball of the same files
# (ADR-0254 D3).
#
#   scripts/image-gates.sh <gate> <image> <lines> <out>
#
# <out> is what `scripts/release-build.sh --image <image> <out>` left. The gates:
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
#   scan     Trivy finds no advisory of high or critical severity
#   verdict  each gate above left its line for this image and this tarball
#
# A gate judges the image, then copies with one fault planted, and is red when
# a copy passes or is refused for another reason. Then alone it appends
# `<gate> <image id> <the tarball's SHA-256>` to the file <lines>. So a gate that
# was skipped, that ended early or that read another file has no line, and
# `verdict` is red.
#
# Needs git, docker, redis-cli, GNU tar, and the network for the scanner's
# database.
set -euo pipefail
export LC_ALL=C
root=$(cd "$(dirname "$0")/.." && pwd)

GATES="files stamp libc size smoke tarball scan"
# Rocky Linux 9 has glibc 2.34; Debian 11, with 2.31, must refuse the tarball.
OLDEST=rockylinux/rockylinux:9-minimal@sha256:96aef88435673089451d3ca68780d3f68936f19a03b15b685bff54e55b6ef3a5
TOO_OLD=debian:11-slim@sha256:e5b6442dd2e9684cf5e87d8338b5968f3b348636fc0be6d7850a381e3731a2bd
TRIVY=ghcr.io/aquasecurity/trivy:0.69.3@sha256:bcc376de8d77cfe086a917230e818dc9f8528e3c852f7b1aff648949b6258d1c

red() { echo "IMAGE GATE red: $*" >&2; exit 1; }

tmp=$(mktemp -d)
containers=""
planted=""
cleanup() {
    # shellcheck disable=SC2086
    [ -z "$containers" ] || docker rm -fv $containers >/dev/null || true
    [ -z "$planted" ] || docker rmi -f "$planted" >/dev/null || true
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
    planted=image-gates-planted:$$
    printf 'FROM %s\nCOPY . /\nENTRYPOINT ["/infinityd"]\n' "$1" | docker build -q -t "$planted" -f - "$context" >/dev/null
}

check_tarball() {
    on "$OLDEST"
    check_smoke "$planted"
}

check_scan() {
    local cache=${TRIVY_CACHE_DIR:-$HOME/.cache/trivy}
    mkdir -p "$cache"
    docker save -o "$tmp/scan.tar" "$1"
    docker run --rm -v "$tmp/scan.tar:/scan.tar:ro" -v "$cache:/root/.cache/trivy" "$TRIVY" \
        image --input /scan.tar --severity HIGH,CRITICAL --exit-code 1 --no-progress ||
        red "the scan ends with status $?"
}

# faults <gate>: the faults that gate is shown.
faults() {
    case $1 in
        files) echo files-place files-byte files-licences ;;
        stamp) echo stamp-commit stamp-recipe ;;
        tarball) echo tarball-host tarball-byte tarball-link tarball-licences ;;
        *) echo "$1" ;;
    esac
}

# plant <fault> <image>: a copy with that fault, by $planted or $planted_out;
# the check that judges it, by $check; and what its red says, by $says.
plant() {
    local tree=$tmp/$1
    unpack "$2"
    mkdir "$tree"
    planted_out=$out check=${1%%-*}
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
    planted=image-gates-planted:$$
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

[ $# -eq 4 ] || red "usage: image-gates.sh files|stamp|libc|size|smoke|tarball|scan|verdict <image> <lines> <out>"
if [ "$1" = --check ]; then # one check in a shell of its own, where `set -e` holds
    out=$4
    "check_$2" "$3"
    exit
fi
gate=$1 lines=$3 out=$(cd "$4" && pwd)
image=$(docker image inspect -f '{{.Id}}' "$2")
sum=$(sha256sum "$out"/infinitydb-*.tar.gz)
subject="$image ${sum%% *}"
case " $GATES verdict " in *" $gate "*) ;; *) red "no gate \`$gate\`" ;; esac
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
    if seen=$("$BASH" "$0" --check "$check" "$planted" "$planted_out" 2>&1); then
        red "$gate passes on its planted fault, $fault"
    fi
    case $seen in
        *"$says"*) ;;
        *) printf '%s\n' "$seen" >&2; red "$gate refuses the fault $fault without \`$says\`" ;;
    esac
done
echo "$gate $subject" | tee -a "$lines"
