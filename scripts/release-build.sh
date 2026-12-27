#!/usr/bin/env bash
# A release's files for this machine's architecture (ADR-0254 D2): the
# Dockerfile's build, judged, with a MANIFEST, and the tarball of them.
#
#   scripts/release-build.sh [--source <checkout>] [--version <version>]
#                            [--image <name>] [--sources] <out>
#
# <out>, a new or empty directory, gets the image's files at their paths,
# compat-matrix.md, MANIFEST and infinitydb-<version>-linux-<arch>.tar.gz.
#
#   --source   build another checkout, of an older commit say, by this one's
#              Dockerfile
#   --version  what the programs say they are; `git describe` without it
#   --image    keep the image of the same build under this name
#   --sources  <out>/sources too: what LGPL-2.1 and GPL-3 ask beside the image,
#              the two libraries' source packages, our commit and its crates
#
# MANIFEST names the commit, the commit of this script's checkout (the recipe),
# the build's pins and the C library's packages in its `#` lines, then each
# file's SHA-256, so `sha256sum -c MANIFEST` reads it. A commit is built from a
# copy of its own files, so nothing that git leaves out or does not show is in
# it. A checkout with changes is built as it stands, and is `<commit>-dirty` there
# and in the programs.
#
# Each check judges the files, then copies of them with one fault planted, and
# is red when a copy passes or is refused for another reason:
#
#   names     the programs ask for the loader and the libraries listed here, and
#             for no symbol version past glibc 2.34's: by name, since
#             GLIBC_ABI_DT_RELR has no number
#   sums      the three libraries and the distribution's licence texts are the
#             packages' own, byte for byte
#   licences  the texts of our lock's crates and of std's are there, no other is,
#             and no object is linked that is not one of those, ours, Rust's own
#             or a compiler's
#   stamp     the programs name the version and the commit they were built from
#   sources   the source packages are whole, and those of the libraries
#
# Needs git, docker, readelf, and the network for the build.
set -euo pipefail
shopt -s inherit_errexit # a git that fails in `$(...)` is no clean tree
export LC_ALL=C
umask 022
root=$(cd "$(dirname "$0")/.." && pwd)

red() { echo "RELEASE BUILD red: $*" >&2; exit 1; }

# commit_of <checkout>: its commit, and whether it holds anything else.
commit_of() {
    local commit changes
    commit=$(git -C "$1" rev-parse HEAD)
    changes=$(git -C "$1" status --porcelain)
    echo "$commit${changes:+-dirty}"
}

# files_of <checkout> <commit> <name>: the directory that the build reads.
files_of() {
    case $2 in
        *-dirty) echo "$1" ;;
        *)
            mkdir "$tmp/$3"
            git -C "$1" archive "$2" | tar -x -C "$tmp/$3"
            echo "$tmp/$3"
            ;;
    esac
}

# where <tree>: the names that the architecture gives.
where() {
    case $(readelf -h "$1/infinityd" | sed -n 's/ *Machine: *//p') in
        *X86-64) arch=x86_64 loader=lib64/ld-linux-x86-64.so.2 ;;
        AArch64) arch=aarch64 loader=lib/ld-linux-aarch64.so.1 ;;
        *) red "infinityd is of an architecture that does not ship" ;;
    esac
    lib=lib/$arch-linux-gnu
}

check_names() {
    local file interpreter names extra
    for file in infinityd inf; do
        interpreter=$(readelf -lW "$1/$file" | sed -n 's/.*interpreter: \(.*\)\]/\1/p')
        [ "$interpreter" = "/$loader" ] || red "$file asks for the loader \`$interpreter\`, not /$loader"
        names=$({
            readelf -dW "$1/$file" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p'
            readelf -VW "$1/$file" | sed -n 's/.* Name: \([^ ]*\) .*/\1/p'
        } | sort -u)
        extra=$(grep -vxE 'libc\.so\.6|libgcc_s\.so\.1|GLIBC_2\.([0-9]|[12][0-9]|3[0-4])(\.[0-9]+)?|GCC_[34]\.[0-9.]+' <<<"$names") || true
        [ -z "$extra" ] || red "$file asks a host for more than is listed: ${extra//$'\n'/ }"
        case $names in *GLIBC_2.*libc.so.6*) ;; *) red "no names could be read of $file" ;; esac
    done
}

check_sums() {
    local file path sum
    while read -r file path; do
        sum=$(md5sum <"$1/$file")
        grep -qxF "${sum%% *}  $path" "$2/md5sums" || red "$file is not its package's $path"
    done <<END
$lib/libc.so.6 usr/$lib/libc.so.6
$lib/libgcc_s.so.1 usr/$lib/libgcc_s.so.1
$loader usr/$lib/${loader##*/}
licenses/LGPL-2.1 usr/share/common-licenses/LGPL-2.1
licenses/GPL-3 usr/share/common-licenses/GPL-3
licenses/libc6.copyright usr/share/doc/libc6/copyright
licenses/gcc-16-base.copyright usr/share/doc/gcc-16-base/copyright
END
}

check_licences() {
    local wanted object own
    # Ours; the parts of std that rust-std.html.gz covers and rustc's own objects;
    # the start-up code of glibc and GCC and, on arm64, LLVM's atomics (NOTICE.txt).
    own='inf(inityd|_[a-z]+)?|core|alloc|std|std_detect|unwind|panic_unwind|compiler_builtins|rustc_std_workspace_(core|alloc)|[0-9a-z]{25}'
    own+='|Scrt1\.o|crt[in]\.o|crtstuff\.c|aarch64\.c|[0-9a-f]{16}-lse_[a-z0-9_]+\.o'
    grep -qx infinityd "$2/linked" || red "the programs' symbols name no object"
    while read -r object; do
        compgen -G "$1/licenses/crates/${object//_/[-_]}-[0-9]*" >/dev/null || red "$object is linked and has no text"
    done < <(grep -vxE "$own" "$2/linked")
    wanted=$({
        printf '%s\n' LICENSE NOTICE LGPL-2.1 GPL-3 libc6.copyright gcc-16-base.copyright rust-std.html.gz
        sed 's|^|crates/|' "$2/std"
        # `<name> v<version>`, and a path behind it when the crate is ours.
        sed -n 's|^\([^ ]*\) v\([^ ]*\)$|crates/\1-\2|p' "$2/tree"
    } | sort -u)
    diff <(echo "$wanted") <(cd "$1" && find licenses -type f -size +0 |
        sed 's|^licenses/||; s|^\(crates/[^/]*\)/.*|\1|' | sort -u) ||
        red "the licence texts (>) are not those of what is linked (<)"
}

check_stamp() {
    local got
    # By their own loader and libraries: the host's may be older.
    got=$("$1/$loader" --library-path "$1/$lib" "$1/infinityd" --version)
    [ "$got" = "infinityd $version (git $commit, $arch-unknown-linux-gnu)" ] ||
        red "the programs say \`$got\`; the build was of $version, commit $commit"
}

check_sources() {
    local name version package files sum bytes file
    [ "$(grep -c '^# package ' "$1/MANIFEST")" = 2 ] || red "the MANIFEST does not name the two packages"
    while read -r _ _ package _ _ _ name version; do
        # A version's file name leaves out the epoch, which neither package has.
        package="$1/sources/${name}_$version.dsc"
        [ -f "$package" ] || red "no source package of $name $version"
        files=$(sed -n '/^Checksums-Sha256:/,/^[^ ]/s/^ //p' "$package")
        [ -n "$files" ] || red "$package names no file"
        while read -r sum bytes file; do
            [ "$(sha256sum <"$1/sources/$file")" = "$sum  -" ] || red "$file is not the $bytes bytes that $package names"
        done <<<"$files"
    done < <(grep '^# package ' "$1/MANIFEST")
    tar -tzf "$1/sources/crates-vendor.tar.gz" >"$2/vendored"
    grep -q '^vendor/io-uring/' "$2/vendored" || red "the vendored crates are not there"
}

# plant <fault> <tree>: the fault in that copy, and what its red says.
plant() {
    case $1 in
        # The build image's assembler asks for glibc 2.38.
        names) cp "$evidence/as" "$2/inf"; says=GLIBC_2.38 ;;
        sums) printf x >>"$2/$lib/libgcc_s.so.1"; says="$lib/libgcc_s.so.1 is not its package's" ;;
        licences) rm "$2/licenses/GPL-3"; says='< GPL-3' ;;
        # A crate of std that Rust's own text leaves out.
        licences-crate) rm -r "${2:?}"/licenses/crates/adler2-*; says='adler2 is linked and has no text' ;;
        licences-extra) cp -R "$2"/licenses/crates/zmij-* "$2/licenses/crates/other-1.0.0"; says='> crates/other-1.0.0' ;;
        stamp) sed -i "s/${commit:0:40}/${commit:0:34}-dirty/" "$2/infinityd"; says="(git ${commit:0:34}-dirty, " ;;
        sources) sed -i 's/^\(# package libc6 .*\)$/\1.1/' "$2/MANIFEST"; says='no source package of glibc' ;;
        sources-file) printf x >>"$(echo "$2"/sources/glibc_*.debian.tar.xz)"; says='.debian.tar.xz is not the' ;;
    esac
}

# judge <check> <fault>...: the check on the files, then on a copy for each fault.
judge() {
    local check=$1 fault out_of
    shift
    "$BASH" "$0" --check "$check" "$out" "$evidence"
    for fault in "$@"; do
        cp -R "$out" "$tmp/$fault"
        plant "$fault" "$tmp/$fault"
        if out_of=$("$BASH" "$0" --check "$check" "$tmp/$fault" "$evidence" 2>&1); then
            red "$check passes on its planted fault, $fault"
        fi
        case $out_of in
            *"$says"*) rm -rf "${tmp:?}/$fault" ;;
            *) printf '%s\n' "$out_of" >&2; red "$check refuses the fault $fault without \`$says\`" ;;
        esac
    done
    echo "$check: ok, and red on: $*"
}

# build <docker build's arguments>: the Dockerfile over the source.
build() {
    docker build --build-context release="$recipe_files" -f "$recipe_files/Dockerfile" \
        --build-arg INF_RELEASE_VERSION="$version" --build-arg INF_GIT_SHA="$commit" \
        ${CARGO_BUILD_JOBS:+--build-arg CARGO_BUILD_JOBS="$CARGO_BUILD_JOBS"} "$@" "$files"
}

manifest() {
    echo "# InfinityDB $version for $arch Linux. Check the files: sha256sum -c MANIFEST"
    echo "# commit $commit"
    echo "# recipe $recipe"
    sed -n 's/^FROM \([^ ]*@sha256:[0-9a-f]*\) AS .*/# pin \1/p; s/.*APT::Snapshot "\([^"]*\)".*/# pin snapshot.ubuntu.com \1/p' "$recipe_files/Dockerfile"
    for package in libc6 libgcc-s1; do
        awk '
            /^Package: / { package = $2 }
            /^Source: / { source = $2; of = $3 }
            /^Version: / { version = $2 }
            END { gsub(/[()]/, "", of); print "# package", package, version, "of source", source, of ? of : version }
        ' "$out/var/lib/dpkg/status.d/$package"
    done
    (cd "$out" && find . -type f -printf '%P\0' | sort -z | xargs -0 sha256sum)
}

if [ "${1:-}" = --check ]; then # one check in a shell of its own, where `set -e` holds
    where "$3"
    "check_$2" "$3" "$4"
    exit
fi

source=$root version="" image="" sources=""
while [ $# -gt 1 ]; do
    case $1 in
        --source) source=$(cd "$2" && pwd); shift 2 ;;
        --version) version=$2; shift 2 ;;
        --image) image=$2; shift 2 ;;
        --sources) sources=yes; shift ;;
        *) red "unknown argument $1" ;;
    esac
done
[ $# -eq 1 ] && [ "${1#-}" = "$1" ] || red "usage: release-build.sh [--source <checkout>] [--version <version>] [--image <name>] [--sources] <out>"
mkdir -p "$1"
out=$(cd "$1" && pwd)
[ -z "$(ls -A "$out")" ] || red "$out is not empty"
commit=$(commit_of "$source")
recipe=$(commit_of "$root")
version=${version:-$(git -C "$source" describe --tags --always --match 'v*')}
export commit version

tmp=$(mktemp -d)
trap 'rm -rf "${tmp:?}"' EXIT
evidence=$tmp/evidence
files=$(files_of "$source" "$commit" files)
recipe_files=$(files_of "$root" "$recipe" recipe)

build -o "type=local,dest=$out"
build --target evidence -o "type=local,dest=$evidence"
where "$out"
judge names names
judge sums sums
judge licences licences licences-crate licences-extra
judge stamp stamp
cp "$files/docs/compat-matrix.md" "$out/"
manifest >"$tmp/MANIFEST"
mv "$tmp/MANIFEST" "$out/MANIFEST"

name=infinitydb-$version-linux-$arch
mkdir "$tmp/$name"
cp -R "$out"/{infinityd,inf,licenses,compat-matrix.md} "$tmp/$name/"
grep -vE '^[0-9a-f]{64}  (lib|lib64|etc|var)/' "$out/MANIFEST" >"$tmp/$name/MANIFEST"
(cd "$tmp/$name" && sha256sum --quiet -c MANIFEST)
tar -C "$tmp" --sort=name --owner=0 --group=0 --numeric-owner \
    --mtime="@$(git -C "$source" log -1 --format=%ct "${commit%-dirty}")" -cf - "$name" | gzip -9n >"$tmp/tarball"

if [ -n "$sources" ]; then
    [ "$commit" = "${commit%-dirty}" ] || red "a tree with changes has no sources to give"
    build --target sources -o "type=local,dest=$out/sources"
    judge sources sources sources-file
    git -C "$source" archive --prefix="infinitydb-$version/" "$commit" | gzip -9n >"$out/sources/infinitydb-$version.tar.gz"
fi
[ -z "$image" ] || build -t "$image"
mv "$tmp/tarball" "$out/$name.tar.gz"
echo "RELEASE BUILD OK: $out/$name.tar.gz, of $commit"
