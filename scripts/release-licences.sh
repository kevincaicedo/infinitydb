#!/usr/bin/env bash
# The licence texts of a release (ADR-0254 D6), and the evidence that
# scripts/release-build.sh judges its files by. The Dockerfile's build stage
# runs this in /src, before the programs are stripped.
#
#   release-licences.sh <licenses> <evidence>
#
# No text is written here: each is a copy out of what is linked. The crates are
# those of Cargo.lock for this target, and std's own, which are in no lock of
# ours: each that the toolchain holds built for this target, at the version and
# sum of Rust's lock. The toolchain's own text for std leaves five of them out.
set -euo pipefail
export LC_ALL=C
umask 022
licenses=$1 evidence=$2
mkdir -p "$licenses/crates" "$evidence"

cargo tree --locked -p infinityd -p inf -e normal,no-proc-macro --prefix none --no-dedupe >"$evidence/tree"
# The names of the objects that are linked, a crate's as `<crate>.<hash>-cgu.<n>`.
# GNU's linker leaves out an object with no local symbol, so no list is made of it.
readelf -sW target/release/infinityd target/release/inf |
    awk '$4 == "FILE" && $8 != "" { sub(/\.[0-9a-f]+-cgu\.[0-9]+$/, "", $8); print $8 }' | sort -u >"$evidence/linked"
cat /var/lib/dpkg/info/{libc6,libgcc-s1,gcc-16-base}:*.md5sums /var/lib/dpkg/info/base-files.md5sums >"$evidence/md5sums"
cp -L /usr/bin/as "$evidence/as"

# The component is of the toolchain's own release, by the sum its manifest has.
# It comes after the build: where it is, rustc writes other paths into a program.
rustup component add rust-src
library=$(rustc --print sysroot)/lib/rustlib/src/rust/library
# Its manifest asks for a nightly cargo, for a flag that no download reads.
RUSTC_BOOTSTRAP=1 cargo fetch --locked --manifest-path "$library/Cargo.toml" \
    --target "$(rustc -vV | sed -n 's/^host: //p')"
for built in "$(rustc --print target-libdir)"/lib*.rlib; do
    basename "${built%-*}" | cut -c4-
done | awk -F'"' '
    NR == FNR { built[$0]; next }
    /^name = / { name = object = $2; gsub(/-/, "_", object) }
    /^version = / { version = $2 }
    /^source = / && object in built { print name "-" version }
' - "$library/Cargo.lock" >"$evidence/std"

ours=$(awk 'NF && !/\(\// { sub(/^v/, "", $2); print $1 "-" $2 }' "$evidence/tree")
sort -u "$evidence/std" - <<<"$ours" | while read -r crate; do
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
