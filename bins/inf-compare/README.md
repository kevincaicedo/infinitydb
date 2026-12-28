# inf-compare

The InfinityDB **competitive** benchmark harness: it drives the industry-standard
load generators (`memtier_benchmark` + `redis-benchmark`) against **redis**,
**dragonfly**, and **infinitydb** on one box — host processes, docker
containers, or already-running servers — and renders a single markdown report
with throughput, latency (p50/p99/p99.9), RSS, and bytes/key.

It is the competitor-anchored complement to [`inf-bench`](../inf-bench/README.md).
`inf-bench` is the *in-house* loadgen + exit-gate harness; `inf-compare` is the
*independent generator* cross-check every published comparison requires:
same box, same workload files, configs published — no comparison ships from
a run the competitor was not in.

Zero dependencies: it only orchestrates external binaries
and parses their output with a hand-rolled JSON reader (`src/json.rs`), so it
shares neither code nor a dependency surface with the system under test.

## Quick start

`just benchmark` alone runs all present engines, all workloads and both
generators:

```bash
just benchmark
just benchmark --workload mixed --duration 10 --pipeline 1
cargo run --release -p inf-compare -- run [options]
cargo run --release -p inf-compare -- list-workloads
cargo run --release -p inf-compare -- help
```

Reports land in ignored `.artifacts/compare/<unix-nanos>-compare/` (or `--out DIR`).
Keep them local; commit commands, configurations and result summaries, not
generated output. See [validation and reference hardware](../../docs/validation.md).

Local output:

```
report.md            # tier, per-leg configs, replicate summaries and individual samples
placement.txt        # server/generator logical CPU ranges, or unverified isolation
schedule.tsv         # actual leg order, replicate, scenario, artifact and status
raw/<leg>/*.memtier.json   # original generator JSON, one file per measured leg
raw/<leg>/*.redisbench.csv # original redis-benchmark CSV
raw/<leg>/*.info.*.txt     # INFO before/after; memory legs carry memory.tsv
logs/<leg>/config.txt     # exact command, version, mode and durability
logs/<leg>/<engine>.log   # stdout+stderr (host) / .container id (docker)
```

## Options (`inf-compare run`)

| Flag | Default | Meaning |
|---|---|---|
| `--engines` | all present | Comma list of `redis,dragonfly,infinitydb`. Default = those available on host (or with a local image under `--docker`). |
| `--generator` | `both` | `both` \| `memtier` \| `redis-benchmark`. |
| `--workload` | `all` | Single name, `all`, `json`, `ql`, or a comma list (e.g. `set,get,memory`). See **Workloads**. |
| `--duration` | `30` | memtier `--test-time` seconds per row. |
| `--replicates` | `3` | Independent measurements per engine/workload/pipeline; 1–5 for development, 3–5 with `--reference-box`. |
| `--threads` | `4` | → infinityd `--cells`, dragonfly `--proactor_threads`, memtier `-t`. redis stays single-threaded. |
| `--clients` | `50` | Connections per generator thread. |
| `--pipeline` | `1,16` | Comma list → one row each. |
| `--data-size` | `64` | Value size in bytes. |
| `--keyspace` | `1000000` | Key space (memtier `--key-maximum`, redis-benchmark `-r`). |
| `--maxmemory-mb` | unset | Cap every engine (`allkeys-lru`); enables the `eviction` workload. |
| `--rb-requests` | `1000000` | redis-benchmark request count (`-n`). |
| `--crosscheck-threshold` | `25` | Flag a row when memtier and redis-benchmark throughput disagree by more than this %. |
| `--durability` | `none` | `none` or `everysec`. Everysec supports host-launched Redis and InfinityDB; Dragonfly is refused because no equivalent durable launch mode is verified. |
| `--data-root` | `.artifacts/compare-data` | Per-engine durable directories, wiped before each leg after launch configuration validation. |

For an every-second durable comparison, select the supported engines:

```bash
just benchmark --engines redis,infinitydb --durability everysec --workload set --pipeline 1
```

Dragonfly's [official AOF documentation](https://www.dragonflydb.io/docs/managing-dragonfly/aof)
states AOF is unsupported (checked 2026-09-16); the installed 1.39.0 binary
and source at 1.39.0/1.40.2 provide no matching every-second fsync mode.
Scheduling snapshots does not establish equivalent
durability. An explicit or automatically selected Dragonfly causes an
`everysec` run to fail before any engine launches or data directory is
prepared; it is never silently omitted. Dragonfly remains available under
`--durability none`. Docker and attached servers are refused for `everysec`.
The report lists durability per engine; attached servers are marked
`unverified (attached)` because the harness does not configure them.

## Replicates and order

For each workload/pipeline, the harness runs every eligible engine in each
replicate before moving to the next replicate. It rotates the requested order
one position per round: two engines produce `AB / BA / AB`, three produce
`ABC / BCA / CAB`. Unsupported engine/workload/generator combinations are
recorded as skipped and do not change the eligible engines' rotation. Memory
rows run once per engine/replicate; pipeline is not applicable.

Each leg has a fresh launched process and, for durable runs, a fresh data
directory. Attached servers receive FLUSHALL and the workload's preload but
retain process/cache state. Every raw file and log lives under a distinct leg
directory. A failed leg stops the run with a nonzero exit, preserves earlier
artifacts and the failed schedule entry, and produces no success report.
Owned servers are stopped and reaped on setup and measurement errors too.
Launched legs use distinct ports (`port-base + ordinal - 1`) to avoid
immediate address reuse during kernel socket cleanup; the full port span is
validated before launch. Attached endpoints stay unchanged.

Summaries report n, median, minimum, maximum and relative spread
`(max-min)/median*100` for each metric; zero medians or unrepresentable
percentages show `n/a`. Latencies are medians of per-run quantiles, never
pooled request percentiles. Optional observations disclose their own n.
Individual samples retain their replicate and execution ordinal. Replication
alone does not establish reference validity or authorize a public claim.
`--unsafe-env` cannot bypass the 3–5 reference replicate requirement.

For a short development smoke, use `--replicates 1`. Empty selections,
duplicate workloads/pipelines, zero pipelines and overflowing port ranges
refuse before artifacts or launches; at most 16 pipeline depths are accepted.

**Placement**

| Flag | Default | Meaning |
|---|---|---|
| `--docker` | off | Run servers in containers; the generator stays on the host. |
| `--attach` | — | `redis=host:port,dragonfly=host:port,…` — use running servers, skip launch/teardown. |
| `--port-base` | `7000` | Launched legs get `N + ordinal - 1`; the entire span must fit in a port. |
| `--pin-start` | — | First logical CPU of the process-wide server mask, width `--threads`; applies to every host engine. |
| `--load-pin-start` | — | First logical CPU of a disjoint generator mask; required together with `--pin-start`. |
| `--load-cpus` | `--threads` | Generator mask width, including memtier preload/memory fills and redis-benchmark. |

CPU pinning requires Linux host launches. Every engine is wrapped in `taskset`;
InfinityDB also pins its cells within that mask using `--pin-stride 1`; its
standalone default remains stride two. The harness checks the effective
mask before creating artifacts or launching servers, rejects overlap, unavailable
CPUs and trimmed masks (admitted CPU IDs: 0–65535), and fails if `taskset`
cannot run. Docker and attached
servers cannot request controlled placement. Unpinned development runs explicitly
report **CPU isolation unverified**. Logical CPU ranges do not prove physical-core
or SMT isolation; the reference environment must document those separately.

**Docker images** (with `--docker`)

| Flag | Default |
|---|---|
| `--redis-image` | `redis:8.0.5` |
| `--dragonfly-image` | `docker.dragonflydb.io/dragonflydb/dragonfly` |
| `--infinitydb-image` | `infinitydb:dev` (build with `just docker-build`) |
| `--seccomp` | `deploy/seccomp/infinitydb-seccomp.json` |

**Evidence**

| Flag | Meaning |
|---|---|
| `--out DIR` | Artifacts root (default `.artifacts/compare`). |
| `--reference-box` | Requires both CPU ranges on Linux host launches and a clean box (`inf-bench env-check` must pass). |
| `--infinityd-bin FILE` | The InfinityDB node to start; default: the build beside this program. `--reference-box` takes the `infinityd` of a `scripts/release-build.sh` directory alone, and no InfinityDB of `--docker` or `--attach`. |
| `--unsafe-env` | Proceed on a non-clean box; stamps the run non-citable. |

## Workloads

`redis-benchmark`'s default `-t` set fires `lpush/sadd/hset/zadd/lrange`, none of
which InfinityDB implements yet (collection types are on the roadmap) — so
`all` names string-family commands only. The `json` and `ql` groups are opt-in,
and a lane is skipped, with a line in `schedule.tsv` and on stderr, by an engine
without its commands.

| Workload | Driver | redis-benchmark cross-check | In `all` |
|---|---|---|---|
| `set` | memtier ratio 1:0 | `-t set` | yes |
| `mixed` | memtier ratio 1:10 | — (no ratio mode) | yes |
| `get` | memtier ratio 0:1 (populated first) | `-t get` | yes |
| `incr` | memtier `--command "INCR …"` | `-t incr` | yes |
| `mset` | memtier `--command "MSET …"` | — (rb MSET writes 10 keys/op) | yes |
| `ttl` | memtier ratio 1:10 + `--expiry-range 1-5` | — (rb can't attach a TTL) | yes |
| `memory` | fill + `DBSIZE` + RSS delta → **bytes/key** | — | yes |
| `eviction` | memtier ratio 1:0 vs `--maxmemory-mb` | `-t set` | **opt-in** |
| `json-set`, `json-get` | memtier `--command "JSON.SET …"`, `"JSON.GET …"` over preloaded documents | — | **opt-in**, both by `json` |
| `ql-point`, `ql-range` | memtier `--command "INF.QL …"` over preloaded documents | — | **opt-in**, both by `ql` |

memtier writes the key it draws over the first `__key__` of an argument, before a
closing quote as well as after a prefix, and leaves a second one as it stands. A
command lane passes `--key-prefix ""`, so the lane's text is the whole key.

**The `ql` lanes are absolute context.** No other engine serves `INF.QL`, so they
run on InfinityDB alone, under a heading of their own in the report, in no
comparison table and no ratio:

- `ql-point` sends `SELECT * FROM docs WHERE $key = 'd:<key>'`, a uniform key and
  so a text a statement: nearly every one is compiled.
- `ql-range` sends `SELECT * FROM docs WHERE n >= <key>`: one page of 100 items
  in index order from a uniform start. One argument takes one key, so the range
  has no upper bound and the page's own length ends it.

The preload creates the memory namespace `docs` and an index on `$.n`, then stores
a 1,024-byte document for each key memtier can draw and a page past the last. A
namespace needs a data directory, so the launched node has one under `--data-root`
and an attached one must; the documents themselves stay in memory, and
`--durability everysec` is refused. An attached server keeps the namespace and the
index, and the next lane stores the same documents over its own.

memtier counts any reply as an operation. A run that read one error reply fails,
and so does a `json-get` or `ql` run whose mean reply is shorter than what its lane
returns. That mean is of the command's own section of memtier's file: its totals
count the bytes sent among those received.

## Modes & metrics

- **host** — spawn the binary as a child; RSS from `/proc/<pid>/status` (peak `VmHWM` + current `VmRSS`).
- **docker** — `docker run -d` a container; RSS from `docker stats` (no separate peak). infinitydb runs with the io_uring **seccomp profile** because its only Linux backend is io_uring and Docker's default seccomp denies it.
- **attach** — talk to an already-running server; RSS is `n/a` (no owned PID/container).

Throughput + p50/p99/**p99.9** come from memtier (`ALL STATS / Totals`, never a
per-second bucket). redis-benchmark is request-count based and reports only
p50/p95/p99, so it feeds the **cross-check** (throughput agreement), not a
co-equal latency table. Each engine's exact launch command is published in the
report (the "configs published" requirement).

## Examples

```bash
# Full host sweep: all three engines, both generators, every workload.
cargo run --release -p inf-compare -- run \
  --engines redis,dragonfly,infinitydb --generator both --workload all \
  --duration 30 --threads 4 --clients 50 --pipeline 1,16

# Memory-only comparison (bytes/key) at two value sizes.
cargo run --release -p inf-compare -- run --workload memory --data-size 64 --keyspace 1000000

# Eviction pressure under a 512 MB cap.
cargo run --release -p inf-compare -- run --workload eviction --maxmemory-mb 512 --keyspace 50000000

# Servers in containers; generator on the host.
cargo run --release -p inf-compare -- run --docker --engines redis,infinitydb

# Benchmark a server you started yourself, plus a launched infinitydb.
cargo run --release -p inf-compare -- run \
  --engines redis,infinitydb --attach redis=127.0.0.1:6379

# Reference-box, citation-grade (refuses unless the box is clean and the node is
# the release's; not by `cargo run`, which sets LD_LIBRARY_PATH).
./scripts/release-build.sh target/release-files/compare
./target/release/inf-compare run --reference-box --duration 60 --pipeline 1,16 \
  --infinityd-bin target/release-files/compare/infinityd \
  --threads 4 --pin-start 0 --load-pin-start 4 --load-cpus 4
```

## Tier honesty (L10)

The report leads with a tier banner so a number can never be quoted without its
context. A run is **DEV-TIER (non-citable)** unless `--reference-box` is given on
a clean box. `inf-compare` records governor and EPP for every Linux sysfs
`cpuN`, including sparse CPU IDs. Each reading must exist and equal
`performance`; missing/empty/unreadable policy files, including on offline
CPUs, refuse reference admission. CPU enumeration must also succeed and
find at least one CPU. The report names each CPU and its reading.

The `inf-bench` in the target root that built the running `inf-compare` (its
release build when there is one, else its debug build) must also execute
`env-check` successfully, whatever the working directory. An absent,
unexecutable or failing checker refuses reference admission. So build
`inf-bench` in the same root, for example `cargo build --release -p inf-bench`
beside `cargo run --release -p inf-compare`. This authoritative check also
covers thermal state and the git tree: run from the workspace root, whose
tree both checks read.
The same `inf-bench` judges the InfinityDB node, by `env-check --node`; the report's
`InfinityDB node` line says what it is, and `--unsafe-env` does not excuse it.
The release's file is read again before each launch, and a launch wants a free port:
a server that an earlier run left there would answer in the new one's place.
A `--reference-box` run on
a non-clean box is **refused** unless `--unsafe-env` is passed, which stamps the
result non-citable. macOS is dev-tier only and cannot run dragonfly (Linux-only).

## What this tool deliberately is not

It does not measure pub/sub fan-out latency: memtier/redis-benchmark do not set
up subscribers, so that row stays with `inf-bench gate-run m1` (delivery-acked).
It is not a replacement for `inf-bench` — it is the external cross-check that
sits beside it.

## Decoder bounds and verification

The independent JSON reader and RESP framer are iterative, with at most 32
open containers including empty ones. JSON accepts at most 16 MiB and 256 Ki
value/key nodes. RESP accepts at most 1 MiB per reply, 64 Ki nodes and 4 KiB
header lines. Explicit errors distinguish malformed input and resource
limits from incomplete replies. Socket/file reads enforce byte budgets before
buffering; fragmented RESP is decoded incrementally. Bounds describe this
instrument's inputs, not InfinityDB's protocol limits.

Regression checks include exact limits, empty-container off-by-one cases,
malformed inputs, fragmented and pipelined replies, bounded file reads,
binary schedule/statistics checks, and fresh-process/error cleanup fixtures:

```bash
cargo test -p inf-compare
cd bins/inf-compare
cargo +nightly fuzz run compare_resp_frame -- -max_total_time=300
cargo +nightly fuzz run memtier_json_parse -- -max_total_time=300
```

Both fuzz targets are wired into `infinity-fuzz-nightly.yml` with authored
boundary seeds under `fuzz/seeds/`. The fuzz package alone depends on
libFuzzer; the shipped instrument remains dependency-free.
