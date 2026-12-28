#!/usr/bin/env bash
# The last reading of a release's files and their push (ADR-0254 D3).
#
#   scripts/release-publish.sh check <files>               all but the approval
#   scripts/release-publish.sh approved <files>            the approval too
#   scripts/release-publish.sh push <files> <repository>   both again, then the push
#   scripts/release-publish.sh notes <files> <repository>  the release's text
#   scripts/release-publish.sh rehearse <files>   the push, to a registry of its own
#   scripts/release-publish.sh digest <layout> [<image>]
#   scripts/release-publish.sh files <layout> <directory>
#   scripts/release-publish.sh --self-test
#
# <files> holds release-x86_64/ and release-aarch64/, each the tarball, image.tar
# and sources.tar of `release-build.sh`, and gates.txt, `image-gates.sh`'s lines.
# From the environment:
#
#   VERSION, COMMIT  what the release is; the files must be of both, by a clean recipe
#   GATED            what each build judged, in JSON: `{"x86_64": "<image> <tarball>
#                    <sources>", "aarch64": ...}`, as its gates' lines name them. The
#                    pipeline hands it from job to job beside the files, which any job of
#                    the run could replace, their lines with them
#   APPROVALS        GitHub's list of the run's approvals, a JSON file. One of the
#                    environment `release` must hold the line that the speed gate
#                    printed of the x86-64 image, a PASS at m1-gates.toml's bar; a
#                    middle ratio under 0.97 needs a line `why: ...` with it
#   REGISTRY_USER, REGISTRY_TOKEN  the right to push; none for a local registry
#
# Nothing is built here: what is pushed are the bytes that the gates' lines name.
# The images go first, by digest, then the sources, and the version's tag last:
# that tag is the publication. It is created once: a push that finds it ends well
# on the same digest and is refused on another, so a run that was cut short is
# run again. A push to a registry that is not local needs a run of the tag itself, and
# the tag still on its commit.
#
# `digest` prints the name that a registry gives a layout's image, after its bytes
# are held to their names, and is red unless Docker's <image> is that one. Docker's
# own id is that digest in one of its stores and the configuration's in the other.
#
# Needs jq and GNU tar; `push` needs docker too, for the program that pushes.
set -euo pipefail
shopt -s inherit_errexit
export LC_ALL=C
root=$(cd "$(dirname "$0")/.." && pwd)

SKOPEO=quay.io/skopeo/stable:v1.21.0@sha256:a585e4a3b8a045baa87c7f1b2f940d6d299ebede85ab3f2419d52d2264eefc93
REGISTRY=registry:2@sha256:a3d8aaa63ed8681a604f1dea0aa03f100d5895b6a58ace528858a7b332415373
SHAPES=(get-32-1024-4-32 set-32-1024-2-32)

red() { echo "RELEASE PUBLISH red: $*" >&2; exit 1; }

tmp=$(mktemp -d)
containers="" pulled=""
cleanup() {
    # shellcheck disable=SC2086
    [ -z "$containers" ] || docker rm -fv $containers >/dev/null || true
    # shellcheck disable=SC2086
    [ -z "$pulled" ] || docker rmi $pulled >/dev/null || true
    rm -rf "${tmp:?}"
}
trap cleanup EXIT

# unpack <layout>: its bytes, held to their names, as $layout, and its one image's
# manifest as $manifest.
unpack() {
    layout=$(mktemp -d "$tmp/layout.XXXX")
    tar -xf "$1" -C "$layout" --no-same-owner || red "$1 is no archive"
    (cd "$layout/blobs/sha256" && find . -type f -printf '%f  %f\n' | sha256sum --quiet --strict -c -) >&2 ||
        red "$1 holds bytes that are not what they are named"
    manifest=$(jq -er '.manifests | select(length == 1)[0] | select(.mediaType | test("manifest")) | .digest' "$layout/index.json") ||
        red "$1 holds something else than one image"
    [ -f "$layout/blobs/${manifest/://}" ] || red "$1 does not hold its own manifest"
}

digest() {
    local id
    unpack "$1"
    if [ $# -eq 2 ]; then
        id=$(docker image inspect -f '{{.Id}}' "$2")
        [ "$id" = "$manifest" ] || [ "$id" = "$(jq -r .config.digest "$layout/blobs/${manifest/://}")" ] ||
            red "Docker's $2 is not the image of $1"
    fi
    echo "$manifest"
}

files() {
    unpack "$1"
    jq -r '.layers[].digest' "$layout/blobs/${manifest/://}" >"$tmp/layers"
    while read -r layer; do
        tar -xf "$layout/blobs/${layer/://}" -C "$2" --no-same-owner
    done <"$tmp/layers"
}

# check: each architecture's files are of this release, and every gate read them.
check() {
    local arch dir sum sources platform read=""
    [[ ${VERSION:-} =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-(alpha|beta|rc|rehearsal)\.[0-9]+)?$ ]] || red "\`${VERSION:-}\` names no version"
    for arch in x86_64 aarch64; do
        dir=$files/release-$arch
        tarball=$dir/infinitydb-$VERSION-linux-$arch.tar.gz
        [ "$(find "$dir" -name '*.tar.gz')" = "$tarball" ] || red "$dir does not hold the one tarball of $VERSION for $arch"
        sum=$(sha256sum "$tarball")
        sources=$(digest "$dir/sources.tar")
        unpack "$dir/image.tar"
        platform=$(jq -r '"\(.os)/\(.architecture)"' "$layout/blobs/$(jq -r '.config.digest | sub(":"; "/")' "$layout/blobs/${manifest/://}")")
        case $arch:$platform in
            x86_64:linux/amd64) image=$manifest images=("$layout") digests=("$manifest") sources_digest=$sources ;;
            aarch64:linux/arm64) images+=("$layout") digests+=("$manifest") ;;
            *) red "the image of $dir is for $platform" ;;
        esac
        "$BASH" "$root/scripts/image-gates.sh" lines "$manifest ${sum%% *} $sources" "$dir/gates.txt" ||
            red "not every gate read the files of $dir"
        tar -xzOf "$tarball" "infinitydb-$VERSION-linux-$arch/MANIFEST" | grep '^#' >"$tmp/head.$arch"
        for line in "# commit $COMMIT" "# recipe $COMMIT"; do
            grep -qxF "$line" "$tmp/head.$arch" || red "the files of $dir are not of \`$line\`: $(grep "^${line% *} " "$tmp/head.$arch")"
        done
        echo "$arch: image $manifest, tarball ${sum%% *}, sources $sources"
        read+="$arch $manifest ${sum%% *} $sources"$'\n'
    done
    # One tag of sources serves both images, so both hold the same packages.
    diff <(grep -E '^# (package|pin) ' "$tmp/head.x86_64") <(grep -E '^# (package|pin) ' "$tmp/head.aarch64") ||
        red "the two architectures are not of the same packages and pins"
    diff <(jq -r '"x86_64 \(.x86_64)", "aarch64 \(.aarch64)"' <<<"${GATED:-}") <(printf %s "$read") ||
        red "these files (>) are not the ones that the builds judged (<)"
}

# approved: a person approved this image, on the speed gate's own words.
approved() {
    local comments verdict bar number='([0-9]\.[0-9]{3})'
    comments=$(jq -r '.[] | select(.state == "approved" and any(.environments[]; .name == "release")) | .comment' "$APPROVALS" | tr -d '\r')
    [ -n "$comments" ] || red "no approval of the environment \`release\` holds a comment"
    verdict=$(grep -E "^shipped_speed .*$image" <<<"$comments") || red "no approval holds a line of shipped_speed for $image"
    [[ $verdict =~ ^shipped_speed\ PASS\ $image\ ${SHAPES[0]}\ $number\ \(middle\ $number\)\ ${SHAPES[1]}\ $number\ \(middle\ $number\)$ ]] ||
        red "that line is no PASS: $verdict"
    bar=$(cd "$root" && awk '/^id = "shipped_speed"/ { row = 1 } row && /^threshold/ { print $3; exit }' docs/milestones/m1-gates.toml)
    awk -v bar="${bar:-9}" "BEGIN { exit !(${BASH_REMATCH[1]} >= bar && ${BASH_REMATCH[3]} >= bar) }" ||
        red "that line is under the bar of $bar: $verdict"
    awk "BEGIN { exit !(${BASH_REMATCH[2]} >= 0.97 && ${BASH_REMATCH[4]} >= 0.97) }" || grep -qE '^why: .' <<<"$comments" ||
        red "a middle ratio is under 0.97, and no line \`why: ...\` says why it ships"
    echo "approved: $verdict"
}

skopeo() {
    docker run --rm --network host -v "$tmp:$tmp:ro" -v "$files:$files:ro" "$SKOPEO" "$@"
}

# tag_digest <tag>: what it names in the registry, or nothing when it is absent;
# any other answer is a red, since a tag that cannot be read may be there.
tag_digest() {
    local status=0
    skopeo inspect --raw "${access[@]}" "docker://$repository:$1" >"$tmp/tag" 2>"$tmp/tag.said" || status=$?
    case $status:$(<"$tmp/tag.said") in
        0:*) echo "sha256:$(sha256sum <"$tmp/tag" | cut -d' ' -f1)" ;;
        *": manifest unknown"* | *": name unknown"*) ;;
        *) cat "$tmp/tag.said" >&2; red "the tag $1 of $repository cannot be read" ;;
    esac
}

# version_layout: a layout of the version's index, over both images' bytes.
version_layout() {
    local dir=$tmp/version index
    mkdir -p "$dir/blobs/sha256"
    # A layout's bytes are read-only, and two images may share some.
    cp -Rf -t "$dir/blobs/sha256" "${images[@]/%//blobs/sha256/.}"
    echo '{"imageLayoutVersion":"1.0.0"}' >"$dir/oci-layout"
    jq -cjs '{schemaVersion: 2, mediaType: "application/vnd.oci.image.index.v1+json",
        manifests: [.[].manifests[0] | {mediaType, digest, size}]}
        | .manifests[0].platform = {architecture: "amd64", os: "linux"}
        | .manifests[1].platform = {architecture: "arm64", os: "linux"}' "${images[@]/%//index.json}" >"$tmp/index"
    index=$(sha256sum <"$tmp/index" | cut -d' ' -f1)
    cp "$tmp/index" "$dir/blobs/sha256/$index"
    jq -cn --arg d "sha256:$index" --argjson s "$(stat -c %s "$tmp/index")" \
        '{schemaVersion: 2, manifests: [{mediaType: "application/vnd.oci.image.index.v1+json", digest: $d, size: $s}]}' >"$dir/index.json"
    echo "sha256:$index"
}

push() {
    local version have tag
    check
    approved
    case $repository in
        localhost:* | 127.0.0.1:*) access=(--tls-verify=false) copy=(--dest-tls-verify=false) ;;
        *)
            [ "${GITHUB_REF:-}" = "refs/tags/$VERSION" ] || red "only a run of the tag $VERSION pushes to $repository"
            # An annotated tag's commit is its second line.
            [ "$(git -C "$root" ls-remote origin "refs/tags/$VERSION" "refs/tags/$VERSION^{}" | tail -1 | cut -f1)" = "$COMMIT" ] ||
                red "the tag $VERSION is no longer on $COMMIT"
            (umask 077 && jq -n --arg host "${repository%%/*}" \
                '{auths: {($host): {auth: "\(env.REGISTRY_USER):\(env.REGISTRY_TOKEN)" | @base64}}}' >"$tmp/auth.json")
            access=(--authfile "$tmp/auth.json") copy=(--dest-authfile "$tmp/auth.json")
            ;;
    esac
    version=$(version_layout)
    for tag in "$VERSION $version" "$VERSION-sources $sources_digest"; do
        have=$(tag_digest "${tag% *}")
        [ -z "$have" ] || [ "$have" = "${tag#* }" ] || red "${tag% *} is published as $have; a version is never moved, to ${tag#* } either"
    done
    copy+=(--all --preserve-digests)
    [ "$(tag_digest "$VERSION")" != "$version" ] || { echo "PUBLISHED before: $repository:$VERSION is $version"; return; }
    skopeo copy "${copy[@]}" "oci-archive:$files/release-x86_64/image.tar" "docker://$repository@${digests[0]}"
    skopeo copy "${copy[@]}" "oci-archive:$files/release-aarch64/image.tar" "docker://$repository@${digests[1]}"
    skopeo copy "${copy[@]}" "oci-archive:$files/release-x86_64/sources.tar" "docker://$repository:$VERSION-sources"
    skopeo copy "${copy[@]}" "oci:$tmp/version" "docker://$repository:$VERSION"
    [ "$(tag_digest "$VERSION")" = "$version" ] || red "$repository:$VERSION does not name $version after the push"
    echo "PUBLISHED: $repository:$VERSION is $version"
}

# notes: what the draft release says, on standard output.
notes() {
    check >&2
    cat <<END
InfinityDB $VERSION

- Docker: \`docker run --rm -p 127.0.0.1:6379:6379 --security-opt seccomp=deploy/seccomp/infinitydb-seccomp.json $repository:$VERSION\`
  — Docker's default seccomp profile blocks io_uring and the server exits at start.
  The profile ships in the repository at this tag, not in the tarballs: run from
  a checkout or download that file; \`docs/deployment.md\` explains it and the
  alternatives. The loopback bind keeps the unauthenticated port off other interfaces.
  The node keeps its data in memory; a durable one adds \`-v infinitydb-data:/data\` before
  the image and \`--data-dir /data\` after it, as a data directory on overlayfs, which a
  container's own layer can be, is refused.
- The images by digest: linux/amd64 \`$repository@${digests[0]}\`,
  linux/arm64 \`$repository@${digests[1]}\`. No speed was read on arm64: there is
  no machine for it.
- Tarballs, for a host of glibc 2.34 or newer and Linux 5.15; \`docs/deployment.md\` says
  which those are. Checksums: \`SHA256SUMS\`; SBOM: \`infinitydb-$VERSION.spdx.json\`.
- Sources, of the C library and of GCC's that the image holds, and of InfinityDB with
  its crates: the image \`$repository:$VERSION-sources\`; \`docs/deployment.md\` unpacks it.
- Compat matrix: \`docs/compat-matrix.md\` (generated, and in the tarballs)

This is a draft. Release notes are written by the maintainer, and a
performance or comparative number is published only once its claim is
Allowed and this release re-validated it: the draft flag is that gate.
END
}

# approve <image> [<verdict>]: an approval as GitHub lists it, for a rehearsal.
approve() {
    jq -n --arg comment "${2-shipped_speed PASS $1 ${SHAPES[0]} 0.982 (middle 0.986) ${SHAPES[1]} 0.975 (middle 0.986)}" \
        '[{state: "approved", environments: [{name: "release"}], comment: $comment}]' >"$tmp/approvals.json"
    APPROVALS=$tmp/approvals.json
}

# rehearse: the push to a registry on this host, by an approval that nobody gave,
# then what a user does: a pull by digest and by version, and a start.
rehearse() {
    local id registry address name said
    check
    approve "$image"
    registry=$(docker run -d -p 127.0.0.1::5000 "$REGISTRY")
    containers+=" $registry"
    address=$(docker port "$registry" 5000/tcp)
    access=(--tls-verify=false)
    repository=$address/none
    for _ in $(seq 50); do ! (tag_digest none) >/dev/null 2>&1 || break; sleep 0.2; done
    for name in "$VERSION" "$VERSION-sources"; do
        repository=$address/moved-$name
        skopeo copy --dest-tls-verify=false "oci-archive:$files/release-aarch64/image.tar" "docker://$repository:$name"
        ! said=$(push 2>&1) || red "$name moved to another digest"
        [[ $said == *"red: $name is published as"* ]] || red "a moved $name is refused for another reason: $said"
    done
    repository=$address/infinitydb
    said=$(push)
    [[ $said == *"PUBLISHED: "* ]] || red "the push ends without its line: $said"
    echo "$said"
    [[ $(docker logs "$registry" 2>&1 | grep -oE '"PUT /v2/infinitydb/manifests/[^ ]+' | tail -1) == */"$VERSION" ]] ||
        red "the version's tag is not the last thing that a push makes"
    said=$(skopeo inspect --raw "${access[@]}" "docker://$repository:$VERSION" | jq -r '.manifests[] | "\(.platform.architecture) \(.digest)"')
    [ "$said" = "amd64 ${digests[0]}"$'\n'"arm64 ${digests[1]}" ] || red "the version does not give each architecture its image: $said"
    said=$(push)
    [[ $said == *"PUBLISHED before: "* ]] || red "a second push is not the first one's: $said"
    for name in "$repository@${digests[0]}" "$repository:$VERSION"; do
        docker pull -q --platform linux/amd64 "$name"
        pulled+=" $name"
        id=$(docker run -d --security-opt "seccomp=$root/deploy/seccomp/infinitydb-seccomp.json" "$name")
        containers+=" $id"
        for _ in $(seq 50); do ! docker exec "$id" /inf PING >/dev/null 2>&1 || break; sleep 0.2; done
        [ "$(docker exec "$id" /inf PING)" = PONG ] || red "$name does not serve"
        docker exec "$id" /infinityd --version | grep -F "infinityd $VERSION (git $COMMIT, "
    done
    echo "REHEARSED: a push of $VERSION to a registry of this host. Nothing is published, and the approval was planted"
}

# fake_layout <archive> <architecture> <text>: a layout with no layer.
fake_layout() {
    local dir=$tmp/fake
    rm -rf "${dir:?}"
    mkdir -p "$dir/blobs/sha256"
    blob() { local sum; sum=$(sha256sum <<<"$1"); echo "$1" >"$dir/blobs/sha256/${sum%% *}"; echo "sha256:${sum%% *}"; }
    config=$(blob "{\"architecture\":\"$2\",\"os\":\"linux\",\"author\":\"$3\"}")
    digest=$(blob "{\"schemaVersion\":2,\"config\":{\"digest\":\"$config\"},\"layers\":[]}")
    echo "{\"manifests\":[{\"mediaType\":\"application/vnd.oci.image.manifest.v1+json\",\"digest\":\"$digest\",\"size\":1}]}" >"$dir/index.json"
    tar -C "$dir" -cf "$1" .
}

# fake <architecture> <Docker's name of it> [<commit line's end> [<a package's
# version> [<recipe line's end>]]]: its directory, with a line of every gate.
fake() {
    local dir=$files/release-$1 name=infinitydb-$VERSION-linux-$1 gate gates sum subject
    mkdir -p "$dir" "$tmp/$name"
    printf '# %s\n' "InfinityDB $VERSION for $1 Linux" "commit $COMMIT${3:-}" "recipe $COMMIT${5:-}" "pin a@1" "package libc6 ${4:-1} of source glibc 1" >"$tmp/$name/MANIFEST"
    tar -C "$tmp" -czf "$dir/$name.tar.gz" "$name"
    fake_layout "$dir/image.tar" "$2" image
    fake_layout "$dir/sources.tar" amd64 sources
    sum=$(sha256sum "$dir/$name.tar.gz")
    gates=$(sed -n 's/^GATES="\(.*\)"$/\1/p' "$root/scripts/image-gates.sh")
    subject="$(digest "$dir/image.tar") ${sum%% *} $(digest "$dir/sources.tar")"
    for gate in $gates; do echo "$gate $subject"; done >"$dir/gates.txt"
}

self_test() {
    local count=0 x86 image
    files=$tmp/files x86=$tmp/files/release-x86_64
    # A git and a docker that answer as a fault below says.
    mkdir "$tmp/bin"
    # shellcheck disable=SC2016 # the two read them when they run
    {
        printf '#!/bin/sh\nprintf "%%s\\trefs/tags/x\\n" "$TAG_ON"\n' >"$tmp/bin/git"
        printf '#!/bin/sh\necho "$SAID" >&2\nexit 2\n' >"$tmp/bin/docker"
    }
    chmod +x "$tmp/bin/git" "$tmp/bin/docker"
    sound() {
        rm -rf "${files:?}"
        export VERSION=v0.0.0-rehearsal.1 COMMIT=0123456789012345678901234567890123456789 APPROVALS GATED
        export GITHUB_REF=refs/tags/$VERSION TAG_ON=$COMMIT SAID='reading it: manifest unknown'
        fake x86_64 amd64
        fake aarch64 arm64
        GATED=$(jq -n --arg x "$(sed -n 's/^scan //p' "$x86/gates.txt")" --arg a "$(sed -n 's/^scan //p' "$files/release-aarch64/gates.txt")" \
            '{aarch64: $a, x86_64: $x}')
        image=$(digest "$x86/image.tar")
        approve "$image"
    }
    # shellcheck disable=SC2329 # called by the faults below
    edit_index() { # <jq filter>, over the x86-64 image's index
        mkdir -p "$tmp/index.d"
        tar -xOf "$x86/image.tar" ./index.json | jq -c "$1" >"$tmp/index.d/index.json"
        tar -C "$tmp/index.d" -rf "$x86/image.tar" ./index.json
    }
    refused() { # <mode> [<repository>]: each line's fault is refused by the words before it
        local fault says seen
        while IFS='|' read -r says fault; do
            sound
            eval "$fault"
            ! seen=$(PATH=$tmp/bin:$PATH "$BASH" "$0" "$1" "$files" "${@:2}" 2>&1) || red "self-test: green on: $fault"
            [[ $seen == *"$says"* ]] || red "self-test: \`$fault\` is refused without \`$says\`: $seen"
            count=$((count + 1))
        done
    }
    sound
    "$BASH" "$0" approved "$files" >/dev/null
    refused approved <<'END'
no line of files stamp|printf x >>"$x86/infinitydb-$VERSION-linux-x86_64.tar.gz"
no line of files stamp|fake_layout "$x86/image.tar" amd64 another
no line of files stamp|fake_layout "$x86/sources.tar" amd64 another
no line of scan for|sed -i /^scan/d "$x86/gates.txt"
no line of smoke for|sed -i /^smoke/d "$files/release-aarch64/gates.txt"
No such file|rm "$x86/gates.txt"
are not of `# commit|fake x86_64 amd64 ' -dirty'
are not of `# commit|fake x86_64 amd64 -dirty
are not of `# recipe|fake x86_64 amd64 '' 1 -dirty
are not of `# commit|export COMMIT=9${COMMIT#0}; approve "$image"; COMMIT=0${COMMIT#9} fake aarch64 arm64; COMMIT=0${COMMIT#9} fake x86_64 amd64
does not hold the one tarball|export VERSION=v0.0.0-rehearsal.2
does not hold the one tarball|cp "$x86"/*.tar.gz "$x86/other.tar.gz"
names no version|export VERSION=v1.0.0-sources
is for linux/arm64|fake x86_64 arm64
not of the same packages|fake aarch64 arm64 '' 2
not the ones that the builds judged|fake x86_64 amd64 '' 2; fake aarch64 arm64 '' 2
not the ones that the builds judged|unset GATED
not what they are named|mkdir -p "$tmp/x/blobs/sha256"; echo >"$tmp/x/blobs/sha256/00"; tar -C "$tmp/x" -rf "$x86/image.tar" ./blobs/sha256/00
something else than one image|mkdir -p "$tmp/y"; echo '{"manifests":[]}' >"$tmp/y/index.json"; tar -C "$tmp/y" -rf "$x86/image.tar" ./index.json
something else than one image|edit_index '.manifests += .manifests'
does not hold its own manifest|edit_index '.manifests[0].digest = "sha256:00"'
no approval of the environment|echo '[]' >"$APPROVALS"
no approval of the environment|sed -i 's/"approved"/"rejected"/' "$APPROVALS"
no approval of the environment|sed -i 's/"release"/"github-pages"/' "$APPROVALS"
no approval of the environment|approve "$image" ''
no approval holds a line|approve "$image" 'ship it'
no approval holds a line|approve sha256:00
is no PASS|approve "$image" "shipped_speed UNDECIDED $image"
is no PASS|approve "$image" "shipped_speed PASS $image ${SHAPES[0]} 0.982 (middle 0.986)"
is no PASS|approve "$image"; sed -i "s/shipped_speed.*)/&\\\\n&/" "$APPROVALS"
under the bar|sed -i 's/ 0.982 / 0.882 /' "$APPROVALS"
under the bar|sed -i 's/ 0.975 / 0.875 /' "$APPROVALS"
no line `why|sed -i 's/middle 0.986) set/middle 0.960) set/' "$APPROVALS"
no line `why|sed -i 's/middle 0.986)"/middle 0.960)"/' "$APPROVALS"
END
    refused push registry.invalid/x <<'END'
no approval of the environment|echo '[]' >"$APPROVALS"
only a run of the tag|unset GITHUB_REF
is no longer on|TAG_ON=9${COMMIT#0}
cannot be read|SAID='panic: a crash'
END
    [ "$count" -eq 38 ] || red "self-test: $count faults read"
    sound
    approve "$image" "$(jq -r '.[0].comment' "$APPROVALS" | sed 's/(middle 0.986)$/(middle 0.960)/')"$'\r\n'"why: a reason"
    "$BASH" "$0" approved "$files" >/dev/null
    echo "RELEASE PUBLISH self-test OK: $count faults, each refused by its own words"
}

mode=${1:-} files=${2:-}
case $mode:$# in
    digest:2 | digest:3 | files:3) "$@"; exit ;;
    --self-test:1) self_test; exit ;;
    check:2 | approved:2 | rehearse:2 | push:3 | notes:3) ;;
    *) red "usage: release-publish.sh check|approved|rehearse <files>, push|notes <files> <repository>, digest <layout> [<image>], files <layout> <directory>, or --self-test" ;;
esac
files=$(cd "$files" && pwd) repository=${3:-}
[ "$mode" != approved ] || check
"$mode"
