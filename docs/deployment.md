# Deploying InfinityDB

> [!WARNING]
> InfinityDB is **alpha** software: **single-node, with no authentication or
> TLS**, and its on-disk formats may still change between releases. It
> listens on all interfaces (there is no bind option yet): run it only on
> localhost or on a trusted private network, and do not use it as a source of
> truth.

- [Requirements](#requirements)
- [Running with Docker](#running-with-docker)
- [The io_uring / seccomp requirement](#the-io_uring--seccomp-requirement)
- [Running the tarball](#running-the-tarball)
- [Server options](#server-options)
- [Configuration](#configuration)
- [Connecting](#connecting)
- [Limitations](#limitations)

## Requirements

- **Linux** with `io_uring` support — **kernel 5.15+** (6.15 or newer
  recommended). InfinityDB probes the kernel at boot and uses the best
  available `io_uring` features (multishot receive and provided buffers from
  6.0, multishot accept from 6.15).
- At boot each cell asks the kernel for two blocks of 32 KiB, each in one piece.
  A node that ends with `driver setup (ring create): Cannot allocate memory` was
  refused one: free some memory on the host and start the node again. Kernels
  from 6.14 until 7.3 may charge rings to `RLIMIT_MEMLOCK`; raise it there.
- **Memory before the first key.** A node that holds nothing takes about 57 MiB
  with one cell, 139 MiB with four (the default) and 232 MiB with eight. With
  `--data-dir` it takes about 60, 143 and 242 MiB. This was measured on
  2026-12-25 with build `3ea6d4899` at the default options, a minute after the
  start. `used_memory_rss` in `INFO memory` includes it; no field of `INFO`
  shows it by itself yet. What to give a container is
  [below](#running-with-docker).
- For Docker: a runtime that lets you set a seccomp profile (Docker, Podman,
  containerd) — see [below](#the-io_uring--seccomp-requirement).
- macOS builds for development and correctness testing (via `kqueue`) but is
  not a performance target and is not recommended for deployment.
- A **local filesystem** for the data directory that keeps POSIX `readdir`'s
  rule within one open directory: a name present for the whole of a listing
  is returned exactly once, even while other names are removed from it. Boot
  recovery lists a directory a bounded batch at a time and removes names
  between batches. ext4 and tmpfs are tested; xfs keeps the rule by design.
  NFS and FUSE mounts are outside it: under concurrent change their directory
  cookies may repeat or skip a name. No other process may write the data
  directory.

## Running with Docker

The release image holds the native glibc build and the C library it runs on,
in `scratch`: no shell and no package manager
([what it holds](#what-the-image-holds)). Replace `<version>` with a published
release tag; until the first release is tagged, build the image from this
repository's `Dockerfile` (`docker build -t infinitydb:dev .`) or build the
binary from source.

```bash
docker run --rm -p 127.0.0.1:6379:6379 \
  --security-opt seccomp=deploy/seccomp/infinitydb-seccomp.json \
  ghcr.io/kevincaicedo/infinitydb:<version>
```

`-p 127.0.0.1:6379:6379` publishes the port on the host's loopback
interface only; publish it more widely only on a trusted network.

That node keeps its data in memory. A durable one takes a volume or a host
directory at its data directory:

```bash
docker run --rm -p 127.0.0.1:6379:6379 -v infinitydb-data:/data \
  --security-opt seccomp=deploy/seccomp/infinitydb-seccomp.json \
  ghcr.io/kevincaicedo/infinitydb:<version> --data-dir /data
```

A data directory on overlayfs, which a container's own layer can be, is
refused with an error that says so, exit 1. See
[A start after a crash or a kill](#a-start-after-a-crash-or-a-kill).

The `deploy/seccomp/infinitydb-seccomp.json` profile ships in this repository.
If you are running the image elsewhere, download that file alongside it, or
use one of the alternatives in the next section.

- **Locked down.** The node needs no root user and writes nothing outside its
  data directory: add `--user 65534 --read-only` before the image. A durable
  node then needs a data directory that user can write, and Docker creates a
  new named volume as root's: give it a host directory of that user
  (`-v /srv/infinitydb:/data`).
- **Where the rate matters,** use the host's network: `--network host` in place
  of `-p`. A published port sends each packet through Docker's address
  translation. The node then listens on every interface of the host, with no
  authentication: keep the port behind a firewall.

- **Memory.** Give the container 64 MiB, 32 MiB more for each cell, and what the
  data takes on top: `--memory 192m` for the default four cells before any data,
  `--memory 96m` for one (`--cells 1`). Of a cell's 32 MiB, 16 are its network
  buffers (`--buffers` times `--buf-size`); more of those need more memory. With
  too little, the kernel ends the node as it starts: the container's status is
  137, `docker inspect` says `"OOMKilled": true`, and the node's log says nothing
  of it.

### What the image holds

| Path | What it is |
|---|---|
| `/infinityd`, `/inf` | the server, which is the entry point, and the command-line client |
| `/lib/<triple>/libc.so.6`, `/lib/<triple>/libgcc_s.so.1` and the loader, `/lib64/ld-linux-x86-64.so.2` or `/lib/ld-linux-aarch64.so.1` | the C library the programs run on: Ubuntu 26.04's files, unchanged |
| `/etc/lsb-release`, `/etc/os-release`, `/var/lib/dpkg/status.d/` | what a vulnerability scanner reads to judge that library by its version |
| `/licenses/` | `NOTICE` says whose files these are and under which licences; beside it is each licence's text, and `crates/` holds those of the Rust crates in the programs |

The C library is yours to replace, with a patched build of it say. Its two
files belong together, so mount both over the image's (`<triple>` is
`x86_64-linux-gnu` here):

```bash
docker run ... \
  -v "$PWD/libc.so.6:/lib/x86_64-linux-gnu/libc.so.6:ro" \
  -v "$PWD/ld-linux-x86-64.so.2:/lib64/ld-linux-x86-64.so.2:ro" \
  infinitydb:dev
```

A scanner still reads the version the image was built with.

**The sources** of a released image are the image `<version>-sources` beside it:
Ubuntu's source packages of the C library and of GCC, whose library the image
holds too, this repository at the version's commit, and the Rust crates. That
image has no program. Copy its files out, on any machine:

```bash
id=$(docker create --platform linux/amd64 \
  ghcr.io/kevincaicedo/infinitydb:<version>-sources none)
docker cp "$id:/" infinitydb-sources
docker rm "$id"
```

## The io_uring / seccomp requirement

InfinityDB's networking is built on Linux `io_uring`. **Docker's default
seccomp profile blocks the `io_uring` syscalls** (`io_uring_setup`,
`io_uring_enter`, `io_uring_register`). Under the default profile,
InfinityDB cannot create its reactor and exits immediately with:

```
infinityd: cell <n> failed: driver setup (ring create): Operation not permitted (os error 1) (512 entries: two kernel blocks of 32 KiB)
```

You have three options, from most to least hardened:

**1. The bundled hardened profile (recommended).**
`deploy/seccomp/infinitydb-seccomp.json` allows `io_uring` while still denying
the high-risk container-escape syscalls (`mount`, `pivot_root`, kernel-module
loading, `kexec_load`, `bpf`, `ptrace`, `perf_event_open`, keyring and
clock-setting calls, and more):

```bash
docker run --security-opt seccomp=deploy/seccomp/infinitydb-seccomp.json ...
```

**2. Start from your runtime's full default profile and add io_uring.** For the
strictest allow-list posture, take Docker's upstream `default.json` and append
the three `io_uring` syscalls to an `SCMP_ACT_ALLOW` entry. This keeps the full
default deny-list and only adds what InfinityDB needs.

**3. Unconfined seccomp (development only).** Quick but removes *all* seccomp
filtering — only for local development on a trusted machine:

```bash
docker run --security-opt seccomp=unconfined ...
```

> [!NOTE]
> Running `infinityd` **directly on a host** (not in a container) needs none of
> this — host processes are not subject to Docker's seccomp profile. The
> requirement is specific to containerized runs.

Hosts/orchestrators differ: some Kubernetes and CI environments already permit
`io_uring`, others apply the Docker default. If the container exits with the
error above, seccomp is the cause.

## Running the tarball

The tarball holds the same two programs as the image, their licences, a
`MANIFEST` and the generated `compat-matrix.md`. It holds no library: the
programs run on the host's own C library, whose updates your distribution
ships.

No release has been published yet. Until one is, make the tarball from a
checkout, on a machine with git, Docker and `readelf`; it is of that machine's
architecture, `x86_64` or `aarch64`:

```bash
./scripts/release-build.sh target/release-files
```

Once releases exist, each
[release](https://github.com/kevincaicedo/infinitydb/releases) has a tarball for
each architecture and a `SHA256SUMS`. Check what you downloaded, unpack it, check
the files, and start the node:

```bash
sha256sum --ignore-missing -c SHA256SUMS
tar xzf infinitydb-<version>-linux-x86_64.tar.gz
cd infinitydb-<version>-linux-x86_64
sha256sum -c MANIFEST
./infinityd --version
./infinityd --port 6379
```

The first lines of `MANIFEST` name the commit and what the build was pinned to.
`--version` prints the version, the same commit and the build target.

Both lists show a file that broke on its way. They come from the same place as
the files, so they do not show one that somebody replaced with its list. For
that, build the version again from a checkout of its commit, with the script
above and `--version <version>`, and compare the two `MANIFEST`s: yours has the
lines of the tarball's, and those of the image's other files.

**The host needs glibc 2.34 or newer** and Linux 5.15. Amazon Linux 2023, Rocky
Linux 9, Ubuntu 22.04, Debian 12 and anything later have that glibc. An older
distribution, such as Debian 11 or Ubuntu 20.04, refuses the program:

```
./infinityd: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.34' not found (required by ./infinityd)
```

Alpine has no glibc, and its shell says `./infinityd: not found` of a file that is
there. On both, run the [image](#running-with-docker), which holds the C library
it needs. The host's C library has a part in the node's rate, so a rate read in
the image, on glibc 2.43, need not be the tarball's on another host.

## Server options

```
infinityd [--port 6379] [--cells 4] [--pin-start CORE] [--pin-stride 2]
          [--data-dir PATH] [--device-probe auto|off]
          [--buffers 4096] [--buf-size 4096] [--route-local-only]
          [--version] [--help]
```

The table covers the flags an operator sets. `infinityd --help` lists the
others. `--park-us N` is the longest an idle cell parks before it checks
again, in microseconds (500 with more than one cell, 5000 with one; a timer
due sooner wakes it earlier). It is at most 100000 (100 ms), and a larger
value is refused at startup: a wake that reaches a cell from outside its
thread is delivered when the park ends. The others tune the write path or the idle
loop, or select an experiment arm, and their defaults are the ones to run
with.

| Flag | Meaning |
|---|---|
| `--port` | TCP port to listen on (default 6379). A port another process already listens on is refused at startup (`port N is already owned by another process`, exit 1): the cells share the port through `SO_REUSEPORT`, which would otherwise let a second node silently join the first's listener group and split its clients between two keyspaces. |
| `--cells` | Number of cells, one thread each (default 4). A data directory records the count at its first boot and refuses a boot with another count (`topology.toml`, below). |
| `--pin-start` / `--pin-stride` | Pin each cell's thread to a core: cell *i* pins to `pin-start + i × pin-stride`. The stride defaults to 2 (every other logical core). Without `--pin-start` nothing is pinned. |
| `--data-dir` | The durable root: the namespace catalog, each cell's log and checkpoints, and the files below. Without it the node is memory-only: the numbered databases serve, and namespace DDL (`INF.NS CREATE`, for example) and checkpoints are refused. |
| `--device-probe` | `auto` (the default): the first boot of a data directory measures the device before it accepts connections (one second per measurement row, `--probe-seconds`: eleven or twelve rows after a scratch-file pre-write, about 12 seconds on an NVMe device; fewer rows on a filesystem without direct I/O) and records the result in `io-properties.toml`. The `control: cell N not ready` lines printed meanwhile are the probe at work, not a hang; the node serves once it prints `control: recovery complete`. Every boot of a data directory answers `-LOADING` on every cell until recovery completes; clients retry. `off`: no probe, conservative write settings. |
| `--buffers` / `--buf-size` | `io_uring` provided-buffer pool: buffer count and per-buffer bytes (default 4096 each). |
| `--route-local-only` | Treat every key as local to the accepting cell (benchmark/diagnostic mode). |
| `--version` | Print version + git SHA + target and exit. |

### Data-directory files a first boot writes

With `--data-dir`, the first boot of a directory writes three files before
any cell creates a log, and every later boot reads them:

| File | What it is |
|---|---|
| `topology.toml` | The **cell topology** (ADR-0095): the `--cells` count the directory was written at. The keyspace's slot ranges are partitioned by it, so a boot whose `--cells` disagrees is refused with a typed error naming both counts — reopening at another count would silently lose access to acked durable data. Resizing a node is an explicit re-shard, never a flag edit. A directory written by an older build, before this file existed, gets one at its first boot on a current build: the count is derived from its `shard-*` directories, and a boot whose `--cells` disagrees is refused the same way. |
| `io-properties.toml` | The device model and barrier class the probe measured (ADR-0091); identity-bound to the filesystem + device. |
| `key-hash.toml` | The **key-hash secret** (ADR-0232): the index hashes every key with SipHash-1-3 under a 128-bit secret drawn from the OS at this first boot. Every checkpoint ref and index sidecar under the directory is placed by it — never edit it, never copy it between directories, and back it up with the directory. A directory that holds data without it (one written by an older build, before this file existed) is refused at boot with a typed message: reload from a dump into a new directory. A node without `--data-dir` draws a fresh secret per boot. |

#### If the first boot met a busy drive

The first boot of a data directory measures the drive and keeps the figures
in `io-properties.toml`. Later boots use them as they are, and measure again
only when the directory has moved to another device.

If the drive was busy or slow during that first boot, the write rate it
measured is too low. A node writes a tiered namespace's records out at about
that rate and no faster, so heavy writes to it stay slow. **A plain restart does
not help:** it reads the same file. On our test computer, 10 of 30 first boots
on 2026-12-28 and 29 kept a rate of 31 to 196 MiB/s, some of them beside other
work. The rest read 455 or more.

**To see it,** read `io_budget_write_bytes_per_s` in `INFO persistence`. It is
one cell's share in bytes a second: multiply it by the number of cells. Each
start also prints the whole rate, in the line `device model probed`. Doubt a
rate far under what the drive's maker states for long writes. For an NVMe
drive, doubt anything under 200 MiB/s: with four cells, a share under 52428800.

**The way at once,** for one start only: start the node with
`--device-write-mbps <N>`, the whole drive's write rate in MiB/s. It is used in
place of the kept rate and is not kept itself. A start without it reads the
file again.

**The lasting way:** stop the node, leave the drive idle for a minute, run
`inf probe-device <data-dir>`, and start the node again. This measures the
drive anew and replaces the file. The measurement writes several gigabytes
in about 25 seconds, so leave the drive another minute before a heavy load.

We tried both on 2026-12-29, on a directory whose file said 40 MiB/s. A bulk
load into a tiered namespace ran at 55,000 to 76,000 writes a second, before and
after a plain restart. It ran at 268,000 with the flag, and at 295,000 after
`inf probe-device`.

#### Files of a tiered namespace, and a boot after a crash

A tiered namespace's cold directory (`shard-N/ns-N/cold/`) may also hold
`blob-NNNNNN.iblob.quarantine` files (ADR-0096): a boot that finds a
well-formed blob extent no durable artifact references **quarantines** it
by rename instead of deleting it — the bytes stay recoverable for one
full life, a later boot revives the file if the replayed state references
it after all, and only a second still-unreferenced verdict deletes it.
Leave these files alone; `INFO tiering` discloses them
(`tiering_blob_quarantined` / `tiering_blob_quarantine_revived` — the
revived counter going nonzero means a wrong orphan verdict healed and is
worth reporting).

A boot after a crash replays each tiered namespace's records since its last
checkpoint began. When they re-append more than the namespace's RAM window
(`MEM-BUDGET` + `MAINTAIN-SLICE`) on a cell, the boot demotes the excess to
tier files as the running node would, instead of refusing to start
(ADR-0174). Such a boot needs device space for the bytes it demotes — a full
device refuses the boot with a typed message naming the namespace — and
takes longer by about one sequential write of those bytes; a crash during it
leaves files the next boot removes before it replays again. `INFO
persistence` reports what the last boot did, summed over the cells, in the
`recover_node_tier_` lines: the demote steps, the tier bytes written, the
barriers, the files sealed, the settle reads and the largest step charge
(the largest over the cells). The demote steps, pads, tier bytes, barriers,
files sealed, settle reads, settles, verified deletes and blob releases stay
zero on a boot whose replay fits every window; the largest step charge, the
markers skipped and the dead-life files removed are outside that set and can
move on any boot. So are the boot's step lines: its steps
(`recover_node_steps`), the largest work of one step in budget bytes
(`recover_node_step_work_bytes_max`, the largest over the cells), and the
steps that yielded inside a log frame, a checkpoint section and a demote
step (`recover_node_yields_in_frame`, `recover_node_yields_in_section`,
`recover_node_yields_in_demote_step`).

### Stopping a node

`SIGTERM` or `SIGINT` drains the node, which then exits 0. A cell still
draining past `--shutdown-timeout-ms` (10,000 by default) ends the node with
exit 1. Where no cell can, the main thread ends it 5 s later, exit 1, and waits
at most 1 s for its last line to be written.

- **Standard error.** One thread writes the node's lines, so a log that is
  closed, on a full disk, or a full pipe nobody reads loses lines and stops
  nothing: the node boots, serves, stops with its status and fails with its
  status. `INFO stats` counts the lines not written in
  `stderr_lines_unwritten`, a lost one for good: a number that stays above 0
  is a log that is dead, or was. An exit waits 3 s for a write that does not
  return and up to 10 s for a line that is only late, and a panic as long
  again for its own words first. A `SIGKILL` loses the lines said in the last
  moments. The last words of a stack overflow, a failed allocation or a panic
  within a panic are written by the thread that ends, so a full pipe can hold
  that thread; a stop still ends the node.

- **The manager's margin.** Give the process manager the timeout and 7 s, more
  on a node that holds tens of GiB, whose memory the kernel frees before the
  process is gone. Docker's default, 10 s, already kills at the shipped
  timeout: `docker stop -t 17`, or `stop_grace_period: 17s`.
- **A second one of the same signal** ends the process at once, but not as
  PID 1 of a container, as in the shipped image: the kernel drops it there. A
  start held before it serves, by a slow device probe say, then ends by
  `SIGKILL` alone. `SIGINT` after `SIGTERM` is each one's first.
- **What no exit ends.** A thread the kernel holds in uninterruptible sleep, or
  a disk request the device never answers, keeps the process until the kernel
  returns, after a `SIGKILL` too. Its data directory stays locked until then,
  as an old write may still reach it.

### What a crash or a kill can lose

For a process that ends with no stop: a `SIGKILL`, the kernel's out-of-memory
killer, a fault. What the kernel already has survives it; a power cut is another
matter, for which see `FSYNC` in the
[compatibility matrix](compat-matrix.md).

- **`FSYNC always` loses no answered write.** The answer waits for the disk.
- **`FSYNC everysec` can lose the writes answered last.** They are answered before
  they are written. On a machine that keeps up that is about the last millisecond
  and the log write under way.
- **Behind a slow log write it is more.** What a cell answers meanwhile waits in
  its memory, and nothing limits for how long. The buffers limit how much: 8 MiB a
  cell by default, 16 where the disk is probed as `fua`, which is
  `--log-staging-mib` times one more than the frames in flight that the boot
  prints.
- **What to watch.** `INFO persistence` has no field for those bytes.
  `log_write_stall_p999_us` shows log writes that take long, and
  `everysec_uncovered_age_ms` the age of the oldest write that no flush covers,
  which is what a power cut takes.
- **What comes back** is the log up to its first frame that is not whole, in the
  order the cell made the writes: never a later write without an earlier one of the
  same cell.

### A start after a crash or a kill

A process that is killed frees its locks while writes it gave the kernel may
still be on their way to the disk. So a start owns its data directory only
when it holds two locks (ADR-0222): `LOCK`, which a node holds until its
process has ended and a second start is refused by at once, and a lock on the
directory itself, which the kernel frees when the dead node's last write has
ended. A start waits for the second, then reads the log.

- **The wait.** Nothing after a clean stop, unless a write was still in flight
  at it. After a kill, until the dead node's last writes have landed; one line
  opens the wait and one ends it with its milliseconds. `SIGTERM` or `SIGINT`
  in the wait is served at once, exit 0, with nothing changed.
- **The bound.** After 60 s the start gives up with an error, exit 1, having
  read and changed nothing. Of the starts that end with status 1 this is one
  to retry: start it again, or have the supervisor do it. Another is a start
  that `LOCK` refuses at once after a kill: the killed process has not ended
  yet. A unit with `Restart=no` retries neither, so there the node stays down
  until it is started by hand. No flag moves the 60 s. A disk that drains
  slowly can need a second start.
- **Another program's lock.** A lock on the directory asks for nothing but
  permission to open it, so any account that can read the data directory can
  make each start wait, and refuse it, for as long as it holds one: a script's
  `flock <data-dir>` does. The line that opens the wait and the error at 60 s
  name the holder where the kernel shows one; where it shows none they say
  so. Deleting `LOCK` does not end it. End the
  holder, or `chmod 0700` the directory and end it; a directory the server
  creates gets the usual mode (0755 under umask 022).
- **The directory's path.** A start whose path stops naming the directory it
  locked (renamed, replaced, mounted over, a link moved) is refused before it
  reads the log.

What this rests on, and what is outside it:

- It holds for a **process kill** on a file system whose locks are its files'
  own, for a directory whose last owner was this build. ext4 is tested; tmpfs
  and others are not. A **power cut** is outside it.
- **overlayfs is refused** (above). FUSE, NFS and a type the server does not
  know start with one line, and nothing is claimed there: FUSE's daemon holds
  the writes, and on NFS a free `LOCK` is no proof that they have ended (both
  read in the kernel's source, not run). macOS is not claimed.
- **An older build.** One that does not take the directory's lock, run last or
  between two starts of this one, neither waits nor is waited for: its late
  writes may land over this one's.
- **A directory copied or restored while a dead node's writes are in flight**,
  or **its files moved or hard-linked into another directory**: the start there
  waits for nothing, and late writes reach those same files. Start and stop the
  node at the old path first.
- **The directory moved, replaced or mounted over under a running node**: files
  are opened by path, so what it opens next is elsewhere, under no lock.
- **A virtual machine's host** that still holds the machine's writes when it is
  killed and started again on the same image, and **an owner on another
  machine**.

### Upgrading a node that keeps JSON documents with a TTL

An earlier alpha build could lose an acknowledged patch of a JSON document that
has a deadline: a start after a crash, or after a stop without its checkpoint,
dropped the first patch behind the document's last whole image, and a later one
could make a healthy log refuse to start. This build reads such a log in its
order (ADR-0043 A1). The order of the upgrade matters:

- **Stop the earlier build cleanly first**: `SIGTERM`, exit status 0, with
  `--shutdown-checkpoint` on, its default. Then start this build.
- **After any other stop, start no earlier build on that directory again.** This
  build's first start is the repair; one more start of the earlier build can
  drop a patch for good.

A start that met such a log says so in its `recovered` line and counts it in
`INFO persistence`: `doc_replay_rebased_docs`, `doc_replay_merged_docs` and
`doc_replay_unfit_deltas`. `doc_deltas_dropped` above 0 is an acknowledged patch
that start did not apply. All four are 0 on a log this build wrote.

Since this build, the first patch after every start of a document that has a
deadline writes the whole document to the log, once; the patches behind it write
themselves alone. A node that patches many large ones right after a start writes
their full size.

The `recovered` line names at most four keys a cell for either case, each cut to
its first 64 bytes. **Keys are written to standard error as they are**, bytes
that are no text replaced: treat the node's log as holding client data.

### Upgrading a node that keeps tiered namespaces

A checkpoint of this build seals each tier file it names, and a start opens no
other. A checkpoint of an earlier alpha build could name the file that build was
still writing. A start on such a directory is refused, exit status 1, in a line
that names the file and says `named by the unit and not sealed`. It removes and
changes no file the checkpoint names, and **the earlier build still opens the
directory**. To carry it over:

1. Stop the earlier build cleanly: `SIGTERM`, exit status 0.
2. Start the same earlier build once more, with `--shutdown-checkpoint off`.
   Its start seals every file its last checkpoint names. Send it no command,
   and stop it with `SIGTERM`: without a new checkpoint the files stay sealed.
3. Start this build.

A line that says a file's range `begins below` the end of the file named before
it is an earlier build's directory too, or damage. The three steps do not mend
it: read the data from the earlier build and load it into a new data directory.
A file `named by the unit and not there`, or one of another cell or namespace,
is damage under any build.

## Configuration

Configuration uses the Redis `CONFIG` command surface. The most relevant keys
for the cache core:

```bash
redis-cli config set maxmemory 256mb
redis-cli config set maxmemory-policy allkeys-lfu
redis-cli config set client-output-buffer-limit "pubsub 33554432 8388608 60"
```

`maxmemory` is divided across cells. Supported eviction policies: `noeviction`,
`allkeys-lru`, `volatile-lru`, `allkeys-lfu`, `volatile-lfu`, `allkeys-random`,
`volatile-random`, `volatile-ttl`.

### Per-namespace budgets (named memory namespaces)

Named **memory** namespaces created with `INF.NS` carry their own enforced
pressure config (ADR-0068). Namespace DDL needs a node started with
`--data-dir`. The commands below create a namespace with a 512 MB budget,
raise the budget to 1 GB (hot-reloadable), return the namespace to the node's
eviction policy, and remove the budget:

```bash
redis-cli INF.NS CREATE sessions EVICTION allkeys-lru MAXMEMORY 512mb
redis-cli INF.NS SET sessions MAXMEMORY 1gb
redis-cli INF.NS SET sessions EVICTION inherit
redis-cli INF.NS SET sessions MAXMEMORY 0
```

- **With its own `MAXMEMORY`**, a namespace evicts toward its budget in
  isolation: it never displaces other namespaces' keys, and other
  namespaces never reclaim from it. OOM refusals at its budget are scoped
  to connections using that namespace — the error is the Redis-exact
  `OOM` string, but the scope is the namespace, not the node. Its bytes
  are **outside** the node `maxmemory` comparison (ADR-0068 A1): the
  node budget bounds the *pool* — the numbered databases plus every
  namespace without a budget of its own — so total memory is bounded by
  `maxmemory + Σ per-namespace MAXMEMORY`, and `INFO memory`
  `used_memory` (which counts every namespace) may sit above
  `maxmemory` in steady state. `INFO memory` `used_memory_pool` is the
  figure `maxmemory` compares against (ADR-0068 A2): `maxmemory −
  used_memory_pool` is the headroom before eviction runs.
- **Without one**, the namespace inherits the node `maxmemory`/policy and
  participates in node-wide eviction like the numbered databases.
- `EVICTION` unset (or `inherit`) follows `maxmemory-policy`; an explicit
  per-namespace policy wins over later `CONFIG SET maxmemory-policy`.
- **Durable namespaces never evict** (replayed data must not silently
  disappear); their `EVICTION`/`MAXMEMORY` refuse typed. **Tiered
  namespaces** budget memory with `MEM-BUDGET` (demotion to disk, not key
  death) and refuse these keys too — one budget authority per namespace.
  The budget is each cell's, and a namespace fills it: a cell keeps up to
  `MEM-BUDGET` + `MAINTAIN-SLICE` of its records in memory and lets the
  oldest go past that. That saves reads of the drive; a bulk load pays for
  it with a somewhat slower p99. A disk under pressure ends that: from 7/8 of
  `DISK-BUDGET`, or while a write stands refused for want of disk, a cell
  lets go of what it has flushed, so that compaction can take the files.
  Neither `maxmemory` nor `used_memory` counts these records, so plan
  cells × (`MEM-BUDGET` + `MAINTAIN-SLICE`) for each tiered namespace beside
  `maxmemory`; `INFO tiering` reports `tiering_committed_bytes`, of the cell
  that answers alone.
  A lowered `MEM-BUDGET` is given back one `MAINTAIN-SLICE` a turn of the
  cell's loop. A write that needs room meanwhile waits for it,
  `TAIL-STALL-TIMEOUT` at most, and is then answered `-STALLED`: lower a
  large budget in steps.
  `INFO memory` adds those budgets up (`tiering_budget_bytes`) beside the
  memory this process may take (`tiering_budget_memory_bytes`: the machine's,
  or its cgroup's limit where that is less, cgroup v2 alone, read at boot; 0
  is not known, as on macOS). `tiering_budget_over_memory:1`, and one `WARNING` line in the
  log, say that the first is past the second; nothing is refused. The sum
  holds neither `maxmemory`, nor the tables' indexes, nor the buffers of the
  log and the connections: 0 is no promise that the node fits.
- Like `maxmemory`, a namespace's `MAXMEMORY` divides across cells; a tiered
  namespace's `MEM-BUDGET` does not: each cell has all of it.

### Memory that compaction of a tiered namespace takes

When compaction moves a record of a tiered namespace, the node keeps 127 to 174
bytes of memory for it, whatever the record's size. It does the same for a record
that repeated reads bring back from the disk. A start after a crash can add
entries too. An entry goes when its record is written again or deleted, or when a
checkpoint that began after the move is complete.

- **This memory is outside the namespace's `MEM-BUDGET`, and no field of `INFO`
  shows it yet.** Its only bound is one entry for each record of the namespace.
  On 2026-12-29 a node with four cells took 48 MB for 378,000 moved records, and
  99 MB for 734,000.
- **Leave room for it.** Allow 225 bytes for each record that may move between two
  checkpoints: 225 MB for a million records. An entry takes 174 at most, and some
  221 for the moment in which a cell's table doubles. To estimate how many moved,
  take the growth of `tiering_compaction_bytes` and `tiering_promoted_bytes` in
  `INFO tiering` since the last checkpoint, added together. Both are one cell's:
  multiply by the number of cells, and divide by the size of a record.
- **`INF.CKPT WAIT` clears the entries** of all records moved before it began. In
  the same test it cleared all 378,000, and about as many moves again then took no
  further memory. The node may give none of it back to the system. A part is a
  table that keeps its largest size, for later entries, until a restart.
- **A node that mostly reads begins no checkpoint by itself,** unless a
  `DISK-BUDGET` is nearly full: checkpoints follow the growth of the log. There the
  entries stay until you send `INF.CKPT WAIT`, so send it at regular times.
- **Send it often, and not once late.** Each cell clears its entries in one go and
  serves nobody meanwhile. On 2026-12-29 that took 14 ms for 95,000 entries in one
  cell, and 69 to 91 ms for 350,000 to 430,000. We read it on our development
  machine beside other work, on a node with one cell, so one core at a time. An
  automatic checkpoint does the same at its end.
- On a full device no checkpoint completes, and the command does not return until
  there is room.

### Durable writes that outrun the disk

Every write to a durable namespace, tiered ones among them, goes to its cell's
log through a buffer of 4 MiB (`--log-staging-mib`), which is written out while
the next one fills. When clients write to one cell faster than the disk takes it,
a write that finds no room waits, and its reply with it.

**That wait has no bound: a known fault.** Each time there is room again, new
writes can take it first, small ones above all, and a write that finds none goes
behind the others that wait. So one write can wait for as long as the load lasts.
What waits is late; it is not lost, and an answered write is not touched.

More than that write can wait. What one cell sends another for its durable
namespaces is run in order, so where the write came from a connection on another
cell, all that this other cell sends behind it waits too, reads among it, whichever
connection asked. Memory namespaces go on.

`INFO persistence` shows it, for the cell of the connection that asks:
`log_admission_parked` is how many wait there now, the whole queue of another cell
counted as one, and `log_admission_parked_total` how often one had to wait. What
helps:

- **Slow the load**, or give it fewer connections or shorter pipelines, until the
  disk keeps up.
- **Spread it** over more keys. Each key lies on one cell, and keys that share a
  `{hash tag}` lie on the same one.
- **A second node** with a disk of its own, for the load or for the clients that
  cannot wait.

`FSYNC no` does not help: its writes go through the same buffer.

## Connecting

Any Redis client works. For example, an interactive `redis-cli` session and
the `INFO server` section:

```bash
redis-cli -p 6379
redis-cli -p 6379 INFO server
```

```python
import redis
r = redis.Redis(host="127.0.0.1", port=6379, decode_responses=True)
r.set("k", "v"); print(r.get("k"))
```

See the [compatibility matrix](compat-matrix.md) for exactly which commands are
supported and any documented deviations.

## Limitations

InfinityDB is alpha software. Known limitations:

- **No authentication or TLS.** The server listens on all interfaces: run
  it only on localhost or on a trusted network. `AUTH`/`requirepass` and
  bind-address control come before the first alpha release; TLS and ACLs
  later (see the [roadmap](roadmap.md)).
- **Single node.** No replication or clustering yet.
- **No collection types** (hashes, lists, sets, sorted sets), **no
  transactions or Lua** (`MULTI`/`EXEC`/`WATCH`, `EVAL`), **no streams** and
  **no RDB import/export** yet.
- **On-disk formats are not yet stable.** A data directory written by one
  alpha build is not guaranteed to open under the next.

The [compatibility matrix](compat-matrix.md) lists every absent command
family with the milestone that brings it; the [roadmap](roadmap.md) says what
lands when.

Tiered namespaces (datasets larger than RAM) report their address space,
watermarks and memory budgets in `INFO tiering`, and `INF.NS` configures them
per namespace.
