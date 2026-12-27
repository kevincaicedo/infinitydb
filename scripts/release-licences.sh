#!/usr/bin/env bash
# The licence texts of a release (ADR-0254 D6), and the evidence that
# scripts/release-build.sh judges its files by. The Dockerfile's build stage
# runs this in /src, before the programs are stripped.
#
#   release-licences.sh <licenses> <evidence>
#
# No text is written here: each is a copy out of what is linked. The crates are
# those of Cargo.lock for this target, and those the programs' line tables
# name: std's own are in no lock of ours, and the toolchain's text for std
# leaves some of them out.
set -euo pipefail
export LC_ALL=C
umask 022
licenses=$1 evidence=$2
mkdir -p "$licenses/crates" "$evidence" /tmp/std

cargo tree --locked -p infinityd -p inf -e normal,no-proc-macro --prefix none --no-dedupe >"$evidence/tree"
grep -aohE '(/rust/deps|registry/src/[^/]+)/[A-Za-z0-9_.+-]+' target/release/infinityd target/release/inf |
    sort -u >"$evidence/linked"
cat /var/lib/dpkg/info/{libc6,libgcc-s1,gcc-16-base}:*.md5sums /var/lib/dpkg/info/base-files.md5sums >"$evidence/md5sums"
cp -L /usr/bin/as "$evidence/as"

# std's crates come from the registry, as ours do, each at the version it names.
std=$(sed -n 's|^/rust/deps/||p' "$evidence/linked")
{
    printf '[package]\nname = "std-crates"\n[lib]\npath = "lib.rs"\n[dependencies]\n'
    sed 's/-\([0-9]\)/ = "=\1/; s/$/"/' <<<"$std"
} >/tmp/std/Cargo.toml
touch /tmp/std/lib.rs
cargo fetch --manifest-path /tmp/std/Cargo.toml

ours=$(awk 'NF && !/\(\// { sub(/^v/, "", $2); print $1 "-" $2 }' "$evidence/tree")
for crate in $(printf '%s\n' "$std" "$ours" | sort -u); do
    mkdir "$licenses/crates/$crate"
    find "$CARGO_HOME"/registry/src/*/"$crate" -maxdepth 1 -type f \
        \( -iname 'licen[cs]e*' -o -iname 'copying*' -o -iname 'copyright*' -o -iname 'notice*' -o -iname 'unlicense*' \) \
        -exec install -m 644 -t "$licenses/crates/$crate" {} +
done
gzip -9n <"$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" >"$licenses/rust-std.html.gz"
install -m 644 LICENSE "$licenses/LICENSE"
install -m 644 /release/NOTICE.txt "$licenses/NOTICE"
install -m 644 /usr/share/common-licenses/{LGPL-2.1,GPL-3} "$licenses/"
install -m 644 /usr/share/doc/libc6/copyright "$licenses/libc6.copyright"
install -m 644 /usr/share/doc/gcc-16-base/copyright "$licenses/gcc-16-base.copyright"
