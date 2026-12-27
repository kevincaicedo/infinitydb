#!/usr/bin/env bash
# The gates of a built release image (ADR-0254 D3).
#
#   scripts/image-gates.sh files|libc|size|smoke|scan <image> <lines>
#   scripts/image-gates.sh verdict <image> <lines>
#
#   files    the image holds the files listed here and no other, in one layer
#   libc     its libc.so.6 and loader are of the version the scanner is told of
#   size     the bytes of its files, summed, are under m1-gates.toml's
#            `image_size`; `docker image inspect` adds the compressed layers
#            or does not, by the store Docker runs on
#   smoke    it starts as docs/deployment.md says and answers, as another user on
#            a read-only root too; a stop is clean, a volume's data is kept
#   scan     Trivy finds no advisory of high or critical severity
#   verdict  each gate above left its line for this image
#
# A gate judges the image, then a copy with one fault planted, and is red when
# the copy passes or is refused for another reason. Then alone it appends
# `<gate> <image id>` to the file <lines>. So a gate that was skipped, that
# ended early or that read another image has no line, and `verdict` is red.
#
# Needs docker, redis-cli, GNU tar, and the network for the scanner's database.
set -euo pipefail
export LC_ALL=C
root=$(cd "$(dirname "$0")/.." && pwd)

GATES="files libc size smoke scan"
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
    diff <(printf '%s\n' infinityd inf "$loader" "$lib/libc.so.6" "$lib/libgcc_s.so.1" licenses/NOTICE \
        etc/lsb-release etc/os-release var/lib/dpkg/status.d/libc6 var/lib/dpkg/status.d/libgcc-s1 | sort) \
        <(listing | cut -d' ' -f2-) || red "the image's files (>) are not the listed ones (<)"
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
    up --user 65534 --read-only "$1"
    ask 'OK v OK {"a":1}' "${kv[@]}"
    [ "$(docker exec "$node" /inf -h localhost PING)" = PONG ] || red "\`inf -h localhost\` gets no PONG in the image"
    down
    up -v /data "$1" --data-dir /data --device-probe off
    ask 'OK OK OK' 'INF.NS CREATE smoke MODE durable FSYNC everysec' 'INF.NS USE smoke' 'SET k v'
    down
    docker start "$node" >/dev/null
    serving
    ask 'OK v' 'INF.NS USE smoke' 'GET k'
    down
}

check_scan() {
    local cache=${TRIVY_CACHE_DIR:-$HOME/.cache/trivy}
    mkdir -p "$cache"
    docker save -o "$tmp/scan.tar" "$1"
    docker run --rm -v "$tmp/scan.tar:/scan.tar:ro" -v "$cache:/root/.cache/trivy" "$TRIVY" \
        image --input /scan.tar --severity HIGH,CRITICAL --exit-code 1 --no-progress ||
        red "the scan ends with status $?"
}

# plant <gate> <image>: the copy with that gate's fault, and what its red says.
plant() {
    local tree=$tmp/tree
    unpack "$2"
    mkdir "$tree"
    tar -xpf "$tmp/image.tar" -C "$tree"
    case $1 in
        files) mv "$tree/$lib/libc.so.6" "$tree/lib/"; says='> lib/libc.so.6' ;;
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

# lines_whole <image id> <lines>: every gate's line for that image is there.
lines_whole() {
    local gate missing=""
    for gate in $GATES; do
        grep -qxF "$gate $1" "$2" || missing+=" $gate"
    done
    [ -z "$missing" ] || red "no line of$missing for $1"
}

[ $# -eq 3 ] || red "usage: image-gates.sh files|libc|size|smoke|scan|verdict <image> <lines>"
if [ "$1" = --check ]; then # one check in a shell of its own, where `set -e` holds
    "check_$2" "$3"
    exit
fi
gate=$1 lines=$3
image=$(docker image inspect -f '{{.Id}}' "$2")
case " $GATES verdict " in *" $gate "*) ;; *) red "no gate \`$gate\`" ;; esac
if [ "$gate" = verdict ]; then
    lines_whole "$image" "$lines"
    for gate in $GATES; do
        grep -vxF "$gate $image" "$lines" >"$tmp/less" || true
        ! (lines_whole "$image" "$tmp/less") 2>/dev/null || red "a missing line of $gate passes"
    done
    echo "IMAGE GATES OK: $GATES, of $image"
    exit
fi
"$BASH" "$0" --check "$gate" "$image"
plant "$gate" "$image"
if out=$("$BASH" "$0" --check "$gate" "$planted" 2>&1); then
    red "$gate passes on its planted fault"
fi
case $out in
    *"$says"*) ;;
    *) printf '%s\n' "$out" >&2; red "$gate refuses its planted fault without \`$says\`" ;;
esac
echo "$gate $image" | tee -a "$lines"
