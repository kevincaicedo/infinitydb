# InfinityDB release image (ADR-0254): the native glibc build and the glibc it
# runs on, in `scratch`.
#
# It is the build every gate measures, on the glibc it is measured on. The
# runtime stage holds the two programs, glibc's loader and two shared
# libraries, the files by which a scanner finds those libraries' packages, and
# NOTICE.txt: no shell, no package manager. `scripts/image-gates.sh` judges it:
# its files, its size (< 10 MB), a smoke and a scan.
#
#   docker build -t infinitydb:dev --build-arg INF_RELEASE_VERSION=<tag> .
#   docker run --rm -p 127.0.0.1:6379:6379 \
#     --security-opt seccomp=deploy/seccomp/infinitydb-seccomp.json infinitydb:dev
#
# Docker's default seccomp profile blocks io_uring, and the server exits at
# start without the bundled profile (docs/deployment.md). The loopback bind
# keeps the unauthenticated port off other interfaces. A durable node needs a
# volume at its data directory (`-v infinitydb-data:/data`, `--data-dir /data`):
# a data directory on overlayfs, which a container's own layer can be, is
# refused.
#
# Three pins hold a build still: these two digests, each naming linux/amd64 and
# linux/arm64, and the archive's date below.

FROM rust:1.95-slim-trixie@sha256:e14e87345b4d5964ddcc3491d27ee046a0f23820f340c3c1e24da6880141f7c0 AS toolchain

FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd AS build
# The archive as it stood on one day. This date, not the digest, holds the
# compiler and the glibc that is linked against and shipped: installing a
# compiler moves the base's own glibc to the archive's newest. The base has no
# certificates to read the archive with; the Rust image's serve.
COPY --from=toolchain /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/
RUN printf '%s\n' 'APT::Snapshot "20261227T000000Z";' \
        'Acquire::https::CaInfo "/etc/ssl/certs/ca-certificates.crt";' \
        > /etc/apt/apt.conf.d/99snapshot \
    && apt-get update \
    && apt-get install -y --no-install-recommends gcc libc6-dev libgcc-s1
COPY --from=toolchain /usr/local/rustup /usr/local/rustup
COPY --from=toolchain /usr/local/cargo /usr/local/cargo
# The copied toolchain by name: `rust-toolchain.toml` would fetch the lints too.
# The build stops when that file names another, which is what the gates run on.
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo RUSTUP_TOOLCHAIN=1.95.0 \
    PATH=/usr/local/cargo/bin:/usr/sbin:/usr/bin:/sbin:/bin
WORKDIR /src
COPY . .
# Tag-derived version + SHA provenance for `infinityd --version` (build.rs;
# .git is excluded from the context, so the pipeline forwards both).
ARG INF_RELEASE_VERSION=""
ARG INF_GIT_SHA=""
ENV INF_RELEASE_VERSION=${INF_RELEASE_VERSION} INF_GIT_SHA=${INF_GIT_SHA}
# `--build-arg CARGO_BUILD_JOBS=4` bounds the build on a small machine.
ARG CARGO_BUILD_JOBS
RUN grep -qxF "channel = \"$RUSTUP_TOOLCHAIN\"" rust-toolchain.toml \
    && cargo build --release -p infinityd -p inf --locked \
    && strip -s target/release/infinityd target/release/inf
# The loader goes to the path the programs name, the libraries to where that
# loader looks with no cache and no variable. The scanner's files name the
# distribution for its advisories alone: the image is not an Ubuntu (NOTICE.txt).
RUN set -eu; umask 022; lib=/lib/$(gcc -dumpmachine); \
    loader=$(ldd target/release/infinityd | grep -o '/lib[^ ]*/ld-linux[^ ]*'); \
    mkdir -p "/out$lib" /out/etc /out/licenses /out/var/lib/dpkg/status.d; \
    install -D -m 755 "$loader" "/out$loader"; \
    install -m 644 "$lib/libc.so.6" "$lib/libgcc_s.so.1" "/out$lib/"; \
    install -m 755 target/release/infinityd target/release/inf /out/; \
    install -m 644 NOTICE.txt /out/licenses/NOTICE; \
    for package in libc6 libgcc-s1; do \
        dpkg-query -s "$package" > "/out/var/lib/dpkg/status.d/$package"; \
    done; \
    grep -E '^DISTRIB_(ID|RELEASE)=' /etc/lsb-release > /out/etc/lsb-release; \
    . /etc/os-release; \
    printf 'NAME="InfinityDB"\nPRETTY_NAME="InfinityDB"\nID=%s\nVERSION_ID="%s"\n' \
        "$ID" "$VERSION_ID" > /out/etc/os-release

FROM scratch
COPY --from=build /out/ /
EXPOSE 6379
ENTRYPOINT ["/infinityd"]
