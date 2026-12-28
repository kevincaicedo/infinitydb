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
inf-bench env-check [--allow-dirty] [--cells N] [--pin-start N] [--pin-stride N]
inf-bench load --host H --port P [--conns N] [--pipeline P] [--duration S] ...
inf-bench gate-run m0|m1|m2|m4 [flags]
inf-bench zipfian [flags]
inf-bench mixed-audit [flags]          # mixed-node coexistence audit
inf-bench ycsb [flags]                 # YCSB rows, split latency reporting
inf-bench idle-resident [flags]        # idle resident memory, one build against another
inf-bench fork-cost [flags]            # the table fork's cost to registry hits, two builds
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
drive an already-running node (long-running soak legs), whose file the report
calls `not judged`, since this run did not start it.

### `env-check`

Validates that the box is fit to produce citation-grade numbers:
refuses a dirty git tree, a non-`performance` CPU governor or EPP, any
thermal throttling, and a box that others use. Every other subcommand starts
here — see [Reference-box requirements](#reference-box-requirements).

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
in the gates file. The idle RSS row binds: a node that holds nothing takes no
more memory than its bill names. The other three are informational: a measured
baseline, never a published target.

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
count, off Linux, when fixed-buffer registration is unproven (VmPin) or the
host's transparent huge pages are `[always]` (idle RSS), on a
memory-filesystem data root (`--data-root`, default
`.artifacts/m1/empty-node-data`), or on filesystem blocks over 4 KiB.

`gate-run m4 --baseline-bin <infinityd>` reads what a node that never tiers pays
in memory beside that baseline, one node at a time on 4 cells: what 1,000,000
`SET`s add, the same with an expiry on every key, the same at milestone 0's
10,000,000 keys, and at rest the bytes that no decision names. Each row has a
same-binary control and a planted red in every run, and is withheld on another
cell count or under huge pages `[always]`.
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
--baseline-bin P    # m1, m2, m4: the build beside it
# m1 sizing:
--storm-keys N      --flushall-keys N   --fill-keys N
--maxmemory-mb N    --subs N            --sub-channels N
--with-zipfian      --zipfian-keyspace N  --zipfian-ops N  --zipfian-maxmemory-mb N
--only-empty-node   --data-root DIR
```

Example (full reference-box M1 campaign):

```bash
./scripts/release-build.sh target/release-files/m1
./target/release/inf-bench gate-run m1 --reference-box --with-zipfian \
  --infinityd-bin target/release-files/m1/infinityd \
  --storm-keys 1000000 --flushall-keys 50000000 --fill-keys 10000000 \
  --maxmemory-mb 4096 --subs 100000 --sub-channels 50
```

### `gate-run m4.5 --only-s17`

What the document indexes cost and serve over the wire, on one seeded corpus of
1 KiB documents. The rows run in five parts, each on a node of its own;
`--parts` names the ones to run, and without it all but the last do.

| Part | Node | Rows |
|---|---|---|
| `writes` | 4 cells | the write rate under 1 and 4 indexes over the unindexed one |
| `backfill` | 4 cells | an index build's rate over 8 × 10⁶ documents, and the foreground's p99.9 beside it |
| `queries` | 8 cells | an equality's p50 over `JSON.GET`'s and its p99; the rates of `$key` points and of equalities; 100-item pages under writes, by rate and p99; a mix of statements, printed |
| `one-cell` | 1 cell | a 100-item page's p99 under writes |
| `boot` | 4 cells, durable | the cold boot of 10⁷ documents under 4 indexes; about 25 GB on the data root's device |

The write rows are closed loops. Every other row offers a schedule: a latency
counts from the slot a request was due at, a slot its connection had no room
for counts as the wait until it had, and a rate is what completed of what was
offered. The generator compares every answer with the corpus: a point is the
document asked for and none its condition refuses, and a page holds each
document between its ends once, those a write has named aside. A leg's line
prints how late its requests left, the generator's own share; the `$key` rate's
leg, whose latency no row reads, holds its slots up to a millisecond to send
them together.

Each row ends in one verdict: `INVALID` (an error or a wrong answer, a red
tripwire, an uneven split), `VACUOUS` (the counters say the path under test did
not run: an index that did not move, a cell that ran no leg of one statement
in ten, a build that did not cover its documents, a boot from the page cache),
`VOID` (the generator was the limit, the writes beside a page row fell short of
their rate, or the row's control, one binary read twice, moved by more than its
budget), `RED`, which a cause that can only have flattered the row leaves red,
`UNRESOLVED` (within the budget of the bar: the replicates run once more, and a
row still there does not pass) or `PASS`. Every part also reads planted reds;
beside one that reads otherwise a `PASS` becomes `INVALID`.

```bash
inf-bench gate-run m4.5 --only-s17 --reference-box
inf-bench gate-run m4.5 --only-s17 --parts queries,one-cell --reference-box
inf-bench gate-run m4.5 --only-s17 --parts boot --reference-box   # needs `inf` beside infinityd
inf-bench gate-run m4.5 --only-s17 --smoke    # every leg, small, no verdict; the boot by --parts too
```

A cell takes every second CPU from 0, so its sibling idles, and each part binds
the generator to the CPUs past its node: from CPU 8 beside four cells or one,
from CPU 16 beside eight. A box with none left refuses the part. A run
owes the rows of the parts it ran, and no others (below): each has an
`index-rows-verdict:` line, and a session's own faults are lines of the same
name.

### Whose row is it

Each row of `docs/milestones/*-gates.toml` names its one `reader`: the command
that sets it (`gate-run m2 --only-everysec`), or the tool where no verb here
does. A run declares the commands it covers and ends 1 for a row of theirs that
it did not measure. Another command's row is printed `not this verb's (...)` and
moves no exit, unless a carrier flag gave the run its value. So exit 0 is this
run's and never the milestone's. A row with no reader, or an unknown one, stops
the file's parse (ADR-0132 A1).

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
values `gate-run m0`'s) over two builds of `infinityd`, interleaved in one
session, each built as it ships: the base (`--base`, printed `BASE`) and the
candidate (`--candidate`), whose command table holds rows (`INF.QL`), so its
lookup on the miss arm is a real one. Every leg boots a fresh node, fills the
10⁶ keys before its warm-up (untimed, so a `GET` hits whatever the arm's
speed) and ends it, so one node runs at a time. Each replicate runs every row
in four legs, the two arms in an order the replicate rotates and then
mirrored (`BASE candidate candidate BASE`, then `candidate BASE BASE
candidate`, …), so a linear drift falls on both arms' medians alike at an odd
count of replicates; an even `--replicates` moves the medians apart and is
refused (`NO VERDICT:`). One verdict line, `fork`, reads the candidate over
the base; its `REJECT` is a finding.

A verdict needs `--pin-start`, and no cell CPU (`pin-start + i ×
pin-stride`, stride 2 by default) may fall inside the generator's affinity
mask: unpinned, the node inherits the generator's mask and shares its CPUs.
Nor may a cell CPU share a physical core with the generator: its hyperthread
siblings (`topology/thread_siblings_list` in sysfs) lie outside the mask too.
Run the binary under `taskset -c <loadgen cpus>`; otherwise `NO VERDICT:`.

Every leg balances its connections over the cells. The cells share the port
through a `SO_REUSEPORT` group, and the kernel hands each new connection to a
cell by a hash of its addresses and ports, drawn anew at every boot. On the
pipelined row, whose commands cross cells, the cell holding more connections
caps the node (on the dev box a leg split 24 and 40 read 9.7 % under one split
31 and 33), so an unbalanced leg reads the draw, not the build. So before its
warm-up, untimed, a leg connects one connection at a time and asks each
`INFO server` for its `cell:`; a connection whose cell already holds its share
(the row's connections over the cells, the remainder one a cell from cell 0)
is closed and made again, up to 64 connects a connection per cell of the node,
and a leg that cannot balance fails (`NO VERDICT:`). Each leg line prints its
split (`split 32/32 even`), and a leg whose cells hold other than its row's
connections, or on which any cell holds other than its share, is `VOID`.
`--no-balance` keeps each connection where the kernel puts it: the
placement's planted red, under which a skewed leg reads `VOID` (`split 24/40
VOID: cell 0 holds 24 connections, its share is 32`). `inf-bench load
--cells N` balances the same way, `--no-balance` with it observes, and
either prints the `split =` line.

Before any load leg a control leg boots the candidate, sends one
table command (`--control-command`, by default `INF.QL x`, a statement the
compiler refuses, so it changes nothing) and reads
every cell's `table_commands_resolved_cell`; unless the sum rose, the run is
`VACUOUS` and no load leg runs, else the liveness line reads `LIVE`. Then, in
order: every leg without an error reply; every leg's split on its shares; the
generator under half of its CPUs on every leg (its CPU over the warm-up and
the window, the fill and the placement not); every leg over the count floor
of 200 replies (one reply in 200 is the 0.5 % resolution); each arm's A/A
spread on each row (largest less smallest over the median) within 2 %, else
`VOID`; and the readings. A row's threshold is the larger of 0.5 % and the
two compared arms' spreads: a `PASS` reads "no regression beyond" it, and a
regression counts only beyond it.

It prints the session (each build's path and sha256, the placement, the
shapes), the liveness line, one line a leg, one line a row and one verdict
line, `FORK-COST-PASS:` or `FORK-COST-REJECT:`: exit 1 when it rejects,
else 0. Otherwise one line:
`FORK-COST-VACUOUS:` and exit 1, or exit 2 with `FORK-COST-VOID:`,
`NO VERDICT:` or `WITHHELD:` (off Linux, where the generator's CPU and mask
cannot be read). Under `--unsafe-env` every verdict line says "not citable".
`--liveness-only --candidate PATH` runs the control leg alone and ends
`FORK-COST-LIVE:` (exit 0) or `FORK-COST-VACUOUS:`; the planted-bug canaries
run it on a candidate whose table is built without `INF.QL`, which must read
`VACUOUS`, and on the plain node, which must read `LIVE`. The unit tests:
`cargo test -p inf-bench forkcost`.

The claim run, the rule that a registry hit pays at most one branch for the
table: the base `44903b28` and the candidate `003f2ba9` with the fixture row
`824b6745` cherry-picked, built with that tree's `bench-fixture` feature,
under which its table holds the fixture row. The cherry-pick's SHA is not
stable, so the ticket records its tree hash.

```bash
FC=$HOME/fork-cost; mkdir -p "$FC"      # from the instrument's checkout
cargo build --release -p inf-bench --target-dir "$FC/target-bench" \
  && cp "$FC/target-bench/release/inf-bench" "$FC/inf-bench"
git worktree add --detach "$FC/base-tree" 44903b28
(cd "$FC/base-tree" && cargo build --release -p infinityd --target-dir "$FC/target-base") \
  && cp "$FC/target-base/release/infinityd" "$FC/base"
git worktree add --detach "$FC/candidate-tree" 003f2ba9
git -C "$FC/candidate-tree" cherry-pick 824b6745
git -C "$FC/candidate-tree" rev-parse 'HEAD^{tree}'     # the candidate's tree hash
(cd "$FC/candidate-tree" && cargo build --release -p infinityd --features bench-fixture \
  --target-dir "$FC/target-cand") && cp "$FC/target-cand/release/infinityd" "$FC/candidate"
"$FC/inf-bench" env-check && "$FC/inf-bench" fork-cost --preflight
taskset -c 0-3,8-23 "$FC/inf-bench" fork-cost --base "$FC/base" \
  --candidate "$FC/candidate" --cells 2 --pin-start 4
```

The cells run on CPUs 4 and 6 (distinct P-cores on the dev box, their
hyperthreads 5 and 7 idle) and the generator on 0–3 and 8–23, 20 CPUs apart
from the cells' cores; two cells and five replicates by default, and the
unit tests run this command's placement. The read is per command, so the
cell count is placement. Four cells on 4, 6, 8 and 10 leave the
generator 0–3 and 12–23, 16 CPUs, of which the unpipelined row's 512
connections used 54 %, over its bar.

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

### The node of a binding run

A published number is read on the file a user downloads: the `infinityd` of a
directory that `scripts/release-build.sh` wrote, or of an unpacked release. The
harness judges `--infinityd-bin` and `--baseline-bin` by the `MANIFEST` beside
each, and the report's head says what it read: the release's commit, sum and
C library, or `node: native build, not the release's`, with the reason. A node
that `--attach-port` names is `not judged`, and a variable that moves a node from
outside its file has a line of its own.

No number is published that was read on another file than the release's. What
makes a file another one:

- a SHA-256 that is not the manifest's, no manifest, or another name than
  `infinityd`;
- a `-dirty` commit or recipe, and pins other than the `Dockerfile`'s that this
  harness was built with;
- a loader that is not glibc's for this box's architecture.

`GLIBC_TUNABLES`, and any `LD_*`, `MALLOC_*` or `INF_URING_*`, move a node from
outside its file. `cargo run` sets `LD_LIBRARY_PATH`: start
`target/release/inf-bench` itself.

The release's file is read again before each start, in every run: one that a
build has replaced since the head was written ends the run.

`--source <checkout>` of the script builds an older commit's baseline.
`boot-storm`, `fork-cost`, `idle-resident` and `scan-storm` know no
`--reference-box`, so they never bind. A script that starts its node itself asks
`inf-bench env-check --node <file>`, whose row `release-node` is the same judge.

## Reference-box requirements

`env-check` (and therefore `gate-run` without `--unsafe-env`) requires:

| Probe | Requirement | How to satisfy |
|---|---|---|
| `git-dirty-tree` | clean working tree | commit/stash; benchmark the committed binary |
| `cpufreq-governor` | every CPU `performance` | `cpupower frequency-set -g performance` |
| `cpufreq-epp` | every CPU `energy_performance_preference=performance` | write `performance` to each `…/cpufreq/energy_performance_preference` |
| `thermal-throttle` | zero `core/package_throttle_count` events during the run | adequate cooling; disable turbo for stability |
| `release-node`, with `--node FILE` | FILE is the `infinityd` of a clean `scripts/release-build.sh` directory, and no variable moves its libc | the line says what it read and what it wants |
| `foreign-load` | for 3 s before the rows, and in one of three reads of 3 s after them, no other thread bound to a cell's CPU or its hyperthread sibling, and at most 0.5 CPUs' time taken by all other processes together | stop what the line names; `--pin-start` and `--pin-stride` say where the cells run |

A run that passes all of them is "reference-box tier" and may bind a milestone
verdict; any other run is `DEV-TIER`/non-binding.

## What this tool deliberately is not

It is not memtier. The reference-box campaign runs memtier / redis-benchmark
*alongside* this loadgen and records both, so the in-house numbers are always
cross-checked against an independent, widely-used generator.
