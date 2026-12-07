# inf-bench

The InfinityDB benchmark and exit-gate harness.

`inf-bench` spawns the system under test (`infinityd`) and, where relevant,
real `redis-server` as a comparator, drives load with its own RESP client, and
produces per-gate PASS/FAIL reports against the machine-readable gate files
`docs/milestones/*-gates.toml`. It has no external dependencies; internal
dependencies are allowed. It shares `inf-foundation` RNG, checksum and histogram
primitives with the system under test. The client-side RESP in `src/resp.rs`
is independent of the server parser; shared primitives are not an independent
correctness oracle. `inf-compare` supplies the separate external generators.

Latency reports disclose their instrument: native load/cache/document rows
use FineHistogram (256 sub-buckets per octave, about 0.391% bucket width);
YCSB rows and mixed-audit's document legs use LogHistogram (32, about
3.125%); mixed-audit's cache and tiered legs run through the native load
generator and use FineHistogram.
YCSB's memory-hit sidecar carries the same disclosure. Old unlabelled reports
retain their original resolution; this repair does not remeasure them.

## Subcommands

```
inf-bench env-check [--allow-dirty]
inf-bench load --host H --port P [--conns N] [--pipeline P] [--duration S] ...
inf-bench gate-run m0|m1|m2|m4 [flags]
inf-bench zipfian [flags]
inf-bench mixed-audit [flags]          # mixed-node coexistence audit
inf-bench ycsb [flags]                 # YCSB rows, split latency reporting
inf-bench idle-resident [flags]        # idle resident memory, one build against another
inf-bench fork-cost [flags]            # the table fork's cost to registry hits, one build against another
```

### `ycsb`

YCSB-style workloads A–F (E adapted to cursor-scan slices — documented in
every report preamble) at dataset = N× a namespace memory budget, scrambled
zipfian θ=0.99 or uniform, with memory-hit and cold-read percentiles
reported **separately** (the combined number is context, never the
headline). Deterministic from `--seed` (op-stream checksums +
`--verify-seed` assert + a DBSIZE-integrity loader). Tiered rows need the
tiered command wiring; a build without it drops to harness-validation mode
with the tiered split named-absent. `--attach-port`/`--ns`/`--skip-fill`
drive an already-running node (long-running soak legs).

### `env-check`

Validates that the box is fit to produce citation-grade numbers:
refuses a dirty git tree, a non-`performance` CPU governor or EPP, and any
thermal throttling. Every other subcommand starts here — see
[Reference-box requirements](#reference-box-requirements).

### `load`

A native pipelined RESP load generator: N blocking connections at a fixed
pipeline depth, a seeded SET/GET mix, merged latency histograms, and a
deterministic `--fill N` mode (partitioned key ranges, each key written exactly
once) used by the RSS gate.

Every shared load report, including gate-run raw sections, prints
`mode = closed-loop` or `mode = open-loop`. Open-loop reports also print
`target_ops_per_sec` and offered/sent/skipped counts, even with no samples.
The label follows the effective scheduler: fill mode and zero/absent targets
are closed-loop. The `load` CLI uses closed-loop; offered-rate campaign legs
select open-loop. Closed-loop percentiles can hide coordinated omission;
open-loop latencies start at the intended send slot, and skipped slots remain
visible in the counters rather than appearing as completed requests.

### `gate-run m0` / `gate-run m1`

Runs the milestone's whole exit-gate matrix in one command and writes a report
to ignored local output at `.artifacts/<milestone>/<stamp>-gate-run/report.md`.
Commit harnesses and reproduction instructions, not generated reports. See
[validation and reference hardware](../../docs/validation.md).

- **`gate-run m0`** — pipelined replicates with windowed tripwire scrapes
  (raw `io_uring` counter deltas via `INFO` across all cells), cross-cell A/B
  via `--route-local-only`, an unpipelined 512-connection A/B vs Redis, and the
  fill + RSS + attribution-divergence legs, against `docs/milestones/m0-gates.toml`.
- **`gate-run m1`** — the feature-pressure matrix the M1 exit gates name:
  baseline, TTL-heavy mix, the same-instant **expiry storm** (+ drain time),
  **eviction pressure** against `maxmemory`, **FLUSHALL under load**, pub/sub
  **fan-out** and background rows, the **slow-subscriber kill**, the hardened
  ≤ 1.0× **RSS** leg, and (with `--with-zipfian`) the LFU **hit-rate parity**
  row — against `docs/milestones/m1-gates.toml`.

The four **empty-node** rows run first in `gate-run m1`, before any fill
(`--only-empty-node` runs them alone). They measure the idle node at the
default topology: **idle RSS** and **idle CPU** on a 4-cell memory node,
the **data directory's allocated bytes** after a warm boot, and **warm boot**
from spawn to the first `+PONG`. The listener accepts before the cells serve,
so an accepted connection is never the boot instant, and `DBSIZE` must then
answer `:0`. Each threshold is the design's own bill, stated beside its row
in the gates file. The rows are informational: a measured baseline, never a
published target.

Every value comes from a read the harness parses itself: `/proc/<pid>`,
`lstat` block counts (each inode once, no symlink followed) and the wire.
A failed, partial or exited-process `/proc` read is an error that fails the
leg. It is never a zero that passes a `<=` row. Each row runs a
same-binary control set A′, interleaved with A, and publishes median(A) only
when |median(A) − median(A′)| stays within its spread budget. It also runs a
planted red in every run: `--buffers 8192`, a filler written at depth 3 of
the stopped directory plus a sparse 1 GiB file, the probing first boot, and
`--park-us 20`. A plant that reads green or never engages keeps its row
unset and fails the run. The rows are withheld with a note on another cell
count, off Linux, when fixed-buffer registration is unproven (VmPin), on a
memory-filesystem data root (`--data-root`, default
`.artifacts/m1/empty-node-data`), or on filesystem blocks over 4 KiB.
A binding run fails instead of withholding when a precondition is unproven.

M0/M1/M2 reports require a generator-saturation disposition.
Steady native load rows run once more with 50% more connections, rounded
up and capped at 1024. Workload, pipeline, duration, warmup, seed and
namespace stay fixed. The report retains both samples and the connection
counts; probe samples are excluded from gate values and server-counter
windows. Positive throughput change of at least 5% is `GENERATOR-LIMITED`;
negative change of at least 5% is `INCONCLUSIVE`; smaller changes are
`PLATEAU`. A plateau does not establish CPU headroom or server capacity.
Errors, missing samples and failed probes are `UNMEASURED`. Every result
except a plateau makes the diagnostic report non-citable and the exit
nonzero, even with `--unsafe-env` or a reduced gate file. Zero-duration
smoke runs therefore cannot return a valid-run status.

Coverage includes M0 routing/comparator arms, M1 baseline/TTL/eviction/KV
under pub/sub, and M2 memory A/B, everysec arms, always writes and checkpoint
pressure arms, including `--only-always`/`--only-everysec`. Reports explicitly
exclude transient expiry/FLUSHALL, manually paced pub/sub/control checks,
and fill/hit-rate rows from capacity inference. The grouping canary remains
a correctness witness. Reference campaigns still owe every other
run-validity check: replicates, a clean tree, governor/EPP and thermals,
same-run tripwires and competitors on the same box.

The M1 eviction note sums cell-owned logical domains and reads the maximum
observed node-fold `used_memory` once. Each scrape must declare
`memory_scope:node`; asynchronous scrapes can differ. This is accounted
resident memory, not process RSS. INFO uses distinct node and cell names,
independent of section selection/order.

Common flags:

```
--replicates N      --duration S        --cells N
--reference-box     --unsafe-env        --allow-dirty   --skip-fill
--infinityd-bin P   --redis-bin P       --artifacts-root DIR
# m1 sizing:
--storm-keys N      --flushall-keys N   --fill-keys N
--maxmemory-mb N    --subs N            --sub-channels N
--with-zipfian      --zipfian-keyspace N  --zipfian-ops N  --zipfian-maxmemory-mb N
--only-empty-node   --data-root DIR
```

Example (full reference-box M1 campaign):

```bash
inf-bench gate-run m1 --reference-box --with-zipfian \
  --storm-keys 1000000 --flushall-keys 50000000 --fill-keys 10000000 \
  --maxmemory-mb 4096 --subs 100000 --sub-channels 50
```

### `zipfian`

The standalone **LFU hit-rate parity** campaign tool. It replays an *identical*
zipfian (θ≈0.99) cache-aside trace against InfinityDB and Redis 8, both under
`allkeys-lfu` at the same `maxmemory`, and reports each engine's hit rate and
the gap (`pp below Redis`, gate threshold 2.0). Unlike latency/throughput rows,
hit rate is an algorithm property — it does not depend on CPU governor or
thermal state — so a clean run reproduces anywhere, though the binding
milestone verdict still wants `--reference-box`.

```bash
inf-bench zipfian --keyspace 1000000 --ops 5000000 --maxmemory-mb 512 --theta 0.99
```

It writes a `.artifacts/m1/<stamp>-zipfian/report.md` artifact and exits
non-zero if InfinityDB trails Redis by more than the threshold.

### `idle-resident`

The idle node's resident memory, one build of `infinityd` (the candidate)
against another (the base), in bytes a cell. Each boot is the empty-node
rows' memory leg: four cells at the shipped defaults, the first `+PONG`, a
5 s settle and a 10 s window, then `VmRSS` divided by the cells. Six boots
run one node at a time in the order base, candidate, candidate, base, base,
candidate; the reading is the candidate's median less the base's.

```bash
inf-bench idle-resident --preflight
inf-bench idle-resident --base OLD --candidate NEW --control-bytes-cell 262144 \
  --budget-bytes-cell 3145728 [--caps-row ROW[,ROW]]
inf-bench idle-resident --base PLAIN --candidate PLANTED --control-bytes-cell 262144 \
  --plant-bytes-cell 3145728 --plant-row ROW[,ROW] [--pinned-bytes-cell BYTES]
```

A budget is over when the reading passes it; a plant is caught when the
reading rises over nine tenths of its bytes. A plant at or under ten times
the control is refused before any boot: with each arm's boots within the
control, the reading is off by at most the control, so only above ten
controls does a fully resident plant read over nine tenths while a plant four
fifths resident, or the same build against itself, reads under it.

Before any verdict the run checks, in order: the host (Linux, a readable
`/proc`, transparent huge pages not `always`); the arguments; every boot
serving with its capacity census `serving` on every cell; every boot's
receive pools registered (`VmPin` over the floor); every `--caps-row` and
`--plant-row` present on every cell of every candidate boot; `VmPin` within
a page inside an arm and, across the arms, within the control of the
declared `--pinned-bytes-cell` (0 unless declared); every `--plant-row`'s
cap changed on every cell; and each arm's spread within the control. The
first that fails decides, and the run prints its line.

It prints the host, one line a boot, the control's spreads and one verdict
line: `IDLE-RESIDENT-OVER:` and exit 1, `IDLE-RESIDENT-WITHIN:` and exit 0, or
exit 2 with `WITHHELD:` (the host or a boot outside the instrument's scope)
or `NO VERDICT:`. Those three codes are its only ones. The planted-bug
canaries run it on a planted node against the plain one; it reads `/proc`,
so off Linux it withholds.

### `fork-cost`

What the command table's fork costs a command the registry holds: the
throughput of the M0 `GET`/`SET` point rows (`pipelined`, 64 connections at
depth 16 for 10 s; `unpipelined`, 512 at depth 1 for 5 s; the mix, keys and
values `gate-run m0`'s), one build of `infinityd` (the candidate) against
another (the base), interleaved in one session. Each replicate runs every
row in four legs, base, candidate, candidate, base, then candidate first on
the next; every leg boots a fresh node and ends it, so one node runs at a
time. A row's reading is its candidate median over its base median, signed.

```bash
cargo build --release -p infinityd --features bench-fixture   # the candidate
inf-bench fork-cost --preflight
taskset -c 12,14,16-23 inf-bench fork-cost --base OLD --candidate NEW \
  --cells 4 --pin-start 4 [--replicates 5] [--duration-s S] [--warmup-s 1]
```

Before any load leg a control leg boots the candidate, sends one table
command (`--control-command`, by default `BENCH_FIXTURE`, the row the
`bench-fixture` build's table holds and no shipped build does) and reads
every cell's `table_commands_resolved_cell`; unless the sum rose, the run is
`VACUOUS` and no load leg runs. Then, in order: every leg without an error
reply; the generator under half of its CPUs on every leg; at least 200
replies a leg (one in 200 is the 0.5 % resolution); each arm's A/A spread on
each row (largest less smallest over the median) within 2 %, else `VOID`;
and the readings, where a regression counts only outside both arms' spreads
and the resolution.

It prints the session, the liveness line, one line a leg, one line a row and
one verdict line: `FORK-COST-PASS:` and exit 0, `FORK-COST-REJECT:` or
`FORK-COST-VACUOUS:` and exit 1, or exit 2 with `FORK-COST-VOID:`,
`NO VERDICT:` or `WITHHELD:` (off Linux, where the generator's CPU cannot be
read). The planted-bug canaries build the candidate with its fixture dropped
and must read `FORK-COST-VACUOUS:`.

## Tier honesty (L10)

`gate-run` exits nonzero when any selected STOP gate has no finite
measurement or any attempted competitor startup fails. This applies in
both tiers, including `--unsafe-env`. Diagnostic reports list the missing
gate IDs/sources and startup errors under **INCOMPLETE / FAILED — NOT
citation-grade**. Missing informational rows remain non-fatal. A skipped
workload (`--skip-fill`, `--skip-comparator`, or `--only-*`) does not waive
the gates in the selected file; `--gates` can select an explicit smaller
scope, whose result proves only that scope.

Gates marked `tier = "linux-reference-box"` report measured values everywhere
but **bind** the milestone verdict only with `--reference-box`. Any run that
fails `env-check` (which includes every dev laptop) is labeled
`DEV-TIER`/non-binding in the report; `--unsafe-env` lets such a run proceed
but stamps it non-citation-grade. macOS runs validate plumbing only.

## Reference-box requirements

`env-check` (and therefore `gate-run` without `--unsafe-env`) requires:

| Probe | Requirement | How to satisfy |
|---|---|---|
| `git-dirty-tree` | clean working tree | commit/stash; benchmark the committed binary |
| `cpufreq-governor` | every CPU `performance` | `cpupower frequency-set -g performance` |
| `cpufreq-epp` | every CPU `energy_performance_preference=performance` | write `performance` to each `…/cpufreq/energy_performance_preference` |
| `thermal-throttle` | zero `core/package_throttle_count` events during the run | adequate cooling; disable turbo for stability |

A run that passes all four is "reference-box tier" and may bind a milestone
verdict; any other run is `DEV-TIER`/non-binding.

## What this tool deliberately is not

It is not memtier. The reference-box campaign runs memtier / redis-benchmark
*alongside* this loadgen and records both, so the in-house numbers are always
cross-checked against an independent, widely-used generator.
