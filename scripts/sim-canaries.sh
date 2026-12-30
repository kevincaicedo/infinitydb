#!/usr/bin/env bash
# Planted-bug canaries (ADR-0090 D5): each
# `--cfg inf_canary_*` disables one load-bearing rule in the product,
# removes from a harness leg what its engagement clause needs (a vacuity
# plant), or breaks the simulator's model of a contract that a leg's oracle
# takes as its premise (a premise plant); a vacuity plant is read in
# `bins/inf-sim` alone, and a premise plant in `bins/inf-sim` or in the
# simulated disk (`inf-log::fs::sim`), never on a product path. The scenario
# whose oracle owns that rule, clause or premise must go red on the planted
# build — and green on the plain build.
# A canary the fleet never plants
# proves nothing; `bins/inf-sim/tests/lanes.rs` fails when a cfg in the
# workspace's `check-cfg` list has no row here.
# Five row kinds:
#   `<cfg> <scenario> <expected violation substring> [flags…]` — an
#     `inf-sim` scenario (a sweep where one seed may not reach the rule).
#     A row whose flags carry their own `--seed` runs at that seed whatever
#     the lane's (`inf-sim` takes the last one): a named regression seed.
#     A log line carrying `VACUOUS` is an engagement clause, not the oracle
#     seeing the planted violation: it is a catch only where the substring
#     is the clause's own name, standing whole and closed by `:` or ` —`
#     (a vacuity row: `VACUOUS seed 0x1 cell 0: <substring> — …`,
#     `VACUOUS <substring>: …`, `<substring>: DRAW VACUOUS: …`). A planted
#     log whose every line carrying the substring is a clause it does not
#     name (`<substring> VACUOUS`, `<substring> leg VACUOUS`, a clause's
#     text) is red for another reason;
#   `<cfg> crate-test <package>[/<feature>[,<feature>…]]
#     <lib|bin|test:NAME> <test name> [witness…]` —
#     a crate's own test, for a rule whose oracle lives below the simulator
#     (the store-tier index rows, ADR-0139). The planted build must report
#     exactly that test `FAILED`; a build that is red for any other
#     reason — a compile error, another test — is not a catch. Nor is a
#     red whose log carries `VACUOUS`: that is the test's engagement check
#     failing, not its oracle seeing the planted violation. The words after
#     the test name are the row's witness, a phrase of the oracle's own
#     assertion that the planted log must also carry, for a test with more
#     than one way to fail. A row on `inf-sim` builds with `--features
#     dst`, as every simulator recipe does (ADR-0107 D1): its tests do not
#     compile without it. The features after the package's `/` are the
#     package's own that the test needs (`inf-runtime/uring`: its io_uring
#     driver and tests exist only under them), passed to both builds, so
#     the plain and the planted leg run the same test. `bin` is the unit
#     tests of the package's binary of its own name (`infinityd`), whose
#     private code no other target reaches;
#   `<cfg> loom <package> <test name> <witness>` — a Loom model in the
#     package's library, for a memory ordering no other oracle can see
#     (ADR-0159 A1.6): built `--cfg loom --cfg <cfg>` in release, judged
#     like a crate-test row, with the plain `--cfg loom` build as the
#     control. The planted log must also carry `<witness>`, a whitespace-
#     free piece of the model's own assertion: a Loom budget panic, the
#     model's VACUOUS check or an `expect` also fail the test, and none of
#     them is the oracle seeing the stale effect;
#   `<cfg> clippy <package>[/<feature>[,<feature>…]] <path>` — the
#     package's library under clippy, for an entry of clippy.toml's
#     `await-holding-invalid-types` that only a planted `await` can show
#     resolving (ADR-0241 I2): the planted build (`--cfg` in RUSTFLAGS, in
#     the cfg's directory) must print clippy's `holding a disallowed type
#     across an await point `<path>``, and the plain build must pass clippy
#     and print no such line for the path. A misspelt or renamed entry
#     resolves to nothing, so its planted build names nothing: not caught;
#   `<cfg> binary <instrument>[/<feature>[,<feature>…]] <token> <flags…>` —
#     the node built twice and read by an `inf-bench` instrument, for a
#     plant whose evidence only the running node shows: its resident memory
#     (`idle-resident`), the command table's lane reached from the wire
#     (`fork-cost`), or a cell's loop iterations and scan pace under a running
#     `.SCAN` (`scan-storm`). The plain node builds once a lane and the planted one
#     once a cfg, each `cargo build --release -p infinityd` alone with
#     RUSTFLAGS set (empty on the plain one), so the node is built as it
#     ships and the plant is its cfg alone. The features after the
#     instrument's `/` are `infinityd`'s own that the instrument's candidate
#     needs, passed to the planted build alone: the plain node is the
#     base, which the instrument reads without them; `inf-bench` builds once a lane by its own
#     command into the plain node's directory, first, and each instrument's
#     `--preflight` runs once a lane before any node builds. The row runs
#     `inf-bench <instrument> --base <plain> --candidate <planted>
#     <flags…>` and is caught when that exits 1 with a line beginning
#     `<token>:`. An `idle-resident` row's plain node is the run's own
#     control, its same-binary boots within the row's control (the
#     instrument's exit 1 needs them), so no plain leg runs apart. A
#     `fork-cost` row's plant is its liveness clause's, read before any
#     load leg, so its control runs apart and first: the plain node, whose
#     shipped table holds the row its liveness leg sends, read as the
#     candidate by the row's own command, must exit 0 with a line beginning
#     `FORK-COST-LIVE:`, else the row is red and its plant not built; a row
#     whose control is not LIVE catches nothing. It names no features: its
#     control is the plain node, so a feature would make its plant more
#     than its cfg. None runs under INF_CANARY_CONTROLS_ONLY: the row is
#     named there and not run. The flags are a plant's, as its instrument
#     reads one (binary_flags_ok): an `idle-resident` row without
#     `--plant-bytes-cell`, or with `--budget-bytes-cell`, is a scope
#     error; a `fork-cost` row with features, without `--liveness-only`,
#     or with `--control-command` is one too.
#     Another instrument is a scope error. Exit 0 is NOT CAUGHT; any exit
#     but 1 with the token, or 2 withheld (below), is red for another
#     reason.
# Every row of the other kinds runs its plain control first, and the
# control's own output must not carry the row's substring or witness: a line every run prints —
# a summary, a header, a report — carries it on any red as well, so a
# planted log naming it says nothing of the oracle, and the row is refused
# before its plant is built. A crate-test or loom control runs with
# `--show-output`, so a passing test's own prints are read too.
# A row's label, `<cfg> <kind> <subject>`, heads every line about it (one
# cfg owns many rows): the kind `crate-test`, `clippy`, `loom`, `scenario`
# or `binary`, the subject the test's name, the clippy entry's path, the
# scenario and its flags, or the instrument. Every row is read before the first build: a cfg that is not
# `inf_canary_<name>`, the name of letters, digits and `_` (the cfg names
# the row's planted directory), a wrong arity for its kind, an empty feature
# list, a target other than `lib`, `bin` or `test:NAME`, an instrument or token
# spelled otherwise than letters, digits, `_` and `-`, or a word beginning
# `deadline=` that is not the row's last or not `deadline=<N>s` (below) is a
# scope error. The deadline word is no part of the row's kind: the arity, the
# label, a witness and a flag list are read without it.
# A run that judged nothing is neither caught nor NOT CAUGHT: a crate test
# or Loom model that exits 0 with no verdict line for its test (cargo built
# no such test on this host), a scenario that exits 0 with a line beginning
# `WITHHELD:`, an instrument (a preflight, a binary row's run) that exits 2
# with a line beginning `WITHHELD:` (the host or the node is outside its
# scope). Linux is the lane's authoritative host (the shipped backend and
# the nightly run there), and there such a row is red; on another host it
# is NOT RUN, named in the summary, and the lane passes when every other row
# does and one was caught (ADR-0106 D18's rule for a host-bound plant).
# No other non-zero exit is judged nothing: a compile error, or cargo
# refusing a feature, is red on every host. On a row whose features name
# `uring`, a panic whose message begins `io_uring` (the test could not build
# its ring) is named as io_uring unavailable on this host.
# A row's red never stops another: every build and run of every kind is
# judged, and the lane's verdict waits for the last row.
# Every run has a deadline, the plain control's and the planted leg's alike:
# a crate test's or Loom model's run of its test, a simulator's run, an
# instrument's run and its preflight. A test leg builds first, alone
# (`--no-run`, the command its build ahead runs; a build that fails is the
# leg's status and log, as a compile error was), so a run's deadline bounds
# the test and never a compile. The deadline is the row kind's
# (kind_deadline_s holds each value and the data it was read from) or, when
# the row's last word is `deadline=<N>s` (N 1 to 99999, no leading zero; never
# a witness word or a flag), the row's own. Every build has one too, the
# build deadline: a leg's build, each simulator and node build, and a build
# ahead from its start. A run or a build is a job in a process group of its
# own; past its deadline that whole group (cargo, the test, every node it
# started) is sent SIGTERM, then SIGKILL once 3 s pass, and the run reads
# `HUNG after <N> s`: red on every host, on the plain leg a control that is
# not green, on the planted one never a catch whatever its log holds, as a row
# is caught by its oracle alone and a run that cannot end stalls the lane. A
# build ahead past it is ended and the leg builds again. A run that ends in
# time with a process of its group still alive (a node it did not reap) has
# that process named and its group ended. The limit: a process that leaves the
# group (a new session or group) is out of the lane's reach, so the pre-pass
# refuses a Rust file that spells a way out (the process-group premise, below).
# A planted run that a signal no plant raises ended (SIGKILL, SIGTERM, any but a
# process's own abort or fault) is red on every host and never a catch, whatever
# its log holds (ended_outside); an instrument's is no catch by its exit alone.
# A red leg's log is quoted by its panics: each `panicked at` line and the
# message lines after it (at most 4 panics of 8 lines, 160 bytes a line), then
# its last 5 lines, libtest's summary.
# Rows run grouped by cfg, each cfg at its first row's place in the table
# and its rows in the table's order, so the output's order is not the
# table's; each row keeps its own verdict. A planted cfg builds in
# `target/canary-<cfg>`, which goes once its last row is judged, or at exit
# when a signal stops the run; SIGKILL leaves it.
# Builds at once: the planted builds of INF_CANARY_BUILDS cfgs (K, default 4,
# at most 4) run at once. While a cfg's rows are judged, the next K - 1 cfgs
# are built ahead, each in a background job of its own that runs, one after
# another and each once, the commands its rows' planted legs run (a test's
# with `--no-run`), its output in a log of its own. A cfg's build ahead is
# waited for before its first row, and every leg still runs its own command,
# which finds its units built: each row is judged on its own cfg's build, in
# the order above, as at K = 1, which builds nothing ahead. A build ahead that
# failed is named with its log's last lines, and the leg builds again in
# order, its output then in the lane's. A planted simulator is built ahead
# only once the plain one is built. A cfg runs alone when it holds a binary
# row, or a crate-test or Loom row whose test `.config/nextest.toml` runs
# alone (an override with `threads-required = "num-test-threads"`, as the
# config's own gate parses it): it is never built ahead, and before its rows
# every build ahead ends and none starts until they are judged, as the node's
# resident memory, a test's time bound or a rate it reads would move with a
# build beside it.
# At most K planted directories live at once. A run a signal stops sends
# each build ahead's process group and the row's run in flight SIGTERM, then
# SIGKILL after 3 s, and waits until every group is gone before their
# directories go.
# The lane's compiles share J jobs: CARGO_BUILD_JOBS as cargo reads it (a
# count, `default`, or a negative count taken from the host's processors),
# else the host's processors; a cargo config's `build.jobs` is not read. At
# K > 1 the lane names to every cargo a job pool of J - K tokens
# (CARGO_MAKEFLAGS, `--jobserver-auth=fifo:<path>`; a cargo that inherits a
# pool ignores its own job bound), each of its at most K cargos holding one
# job of its own, and K is at most J: with nothing built ahead (the first cfg,
# or one that runs alone) the cargo in the foreground has 1 + J - K jobs. A
# pool inherited through CARGO_MAKEFLAGS, MAKEFLAGS or MFLAGS is a scope error
# at K > 1, as each of the lane's cargos would hold a job that pool does not
# count. Every command the lane runs has the pool's descriptor closed: a
# cargo opens the pool by its path. Controls alone and the table-only read
# build nothing ahead and read neither J nor a pool.
# Each row's elapsed seconds follow its verdict (`<label>: elapsed`), and a
# cfg's build ahead, its seconds and the wait for it head the cfg's rows, so
# the log alone breaks a run down.
# CARGO_ENCODED_RUSTFLAGS is unset for the whole lane: cargo reads it before
# RUSTFLAGS, so a set one would drop every plant's `--cfg` without a word.
# Usage: scripts/sim-canaries.sh [seed]
# INF_CANARY_CONTROLS_ONLY=1 runs every row's control alone and judges no
# plant: the sweep of that rule over the table, much cheaper than the lane.
# INF_CANARY_TABLE_ONLY=1 reads the table alone (every row well formed, the
# ordered part in its order) and builds and runs nothing: `just check`'s
# reading of the table, through the gates' self-test.
# Sharding: INF_CANARY_SHARD=I/K runs the rows of every K-th cfg from the
# I-th, cfgs counted by their first row in the table, so a cfg's planted
# build is made in one shard and the K shards run every row exactly once
# (the nightly's matrix: the whole lane outlasts one runner's job limit).
# Fixture mode (scripts/check-scripts-selftest.sh): INF_CANARY_ROWS_FILE
# replaces the row table, INF_CANARY_CARGO the cargo binary,
# INF_CANARY_SIM_TARGET the directory every run path is read from, a
# scenario row's simulators and a binary row's nodes and `inf-bench`
# (`target`; a stub cargo builds nothing there), and INF_CANARY_BENCH the
# `inf-bench` a binary row runs, which the lane then does not build.
# INF_CANARY_BENCH, like INF_CANARY_HOST below, is a scope error without
# INF_CANARY_ROWS_FILE or beside a real cargo. INF_CANARY_SIM_TARGET
# beside a real cargo (no INF_CANARY_CARGO, or one whose `--version` answers
# as cargo does) is a scope error: a row judges the simulators its own build
# wrote in this checkout's root (ADR-0204). INF_CANARY_HOST replaces
# `uname -s`, and only there: without INF_CANARY_ROWS_FILE, or beside a real
# cargo, it is a scope error, so a real run is judged on its own host.
set -euo pipefail
cd "$(dirname "$0")/.."
unset CARGO_ENCODED_RUSTFLAGS
seed=${1:-0xC0FFEE}
CARGO=${INF_CANARY_CARGO:-cargo}
sim_target=${INF_CANARY_SIM_TARGET:-target}
controls_only=${INF_CANARY_CONTROLS_ONLY:-0}
case "$controls_only" in
  0 | 1) ;;
  *)
    echo "sim-canaries: SCOPE ERROR — INF_CANARY_CONTROLS_ONLY wants 0 or 1, got '$controls_only'"
    exit 1
    ;;
esac
table_only=${INF_CANARY_TABLE_ONLY:-0}
case "$table_only" in
  0 | 1) ;;
  *)
    echo "sim-canaries: SCOPE ERROR — INF_CANARY_TABLE_ONLY wants 0 or 1, got '$table_only'"
    exit 1
    ;;
esac
# K, the cfgs' planted builds at once, is bounded by anonymous memory. The
# lane runs on the dev box in a scope whose memory.max is 12 GiB, with no
# swap: page cache counts toward the cap and fills it, the kernel reclaims
# that cache there, and only memory it cannot reclaim, anonymous memory above
# all, kills the run whole past the cap. Four planted test builds at once
# peaked at 6.0 GiB there, four simulators at 5.4 GiB and six at 7.5 GiB, each
# cargo on 10 jobs of its own (the pool holds them lower), and a simulation
# beside them at 3.5 GiB. Those peaks count page cache too, so they bound the
# anonymous memory from above: four builds and a run take at most about
# 9.5 GiB of the 12, and a fifth build would leave the run less than it
# takes. The box's heavy-run wrapper (box-heavy.sh) records each run's
# anonymous peak (memory.stat's anon, sampled each second), its memory.events
# and its memory stall: the instrument for this bound.
readonly builds_max=4
builds=${INF_CANARY_BUILDS:-4}
case "$builds" in
  [1-9]) [ "$builds" -le "$builds_max" ] ;;
  *) false ;;
esac || {
  echo "sim-canaries: SCOPE ERROR — INF_CANARY_BUILDS wants 1 to $builds_max, got '$builds'"
  exit 1
}
# Controls alone and the table-only read build no plant, so nothing ahead.
if [ "$controls_only" -eq 1 ] || [ "$table_only" -eq 1 ]; then builds=1; fi
# J, the jobs the lane's compiles share at K > 1, read as cargo reads
# CARGO_BUILD_JOBS: a count, `default`, or a negative count from the
# processors, at least 1.
build_jobs=1
if [ "$builds" -gt 1 ]; then
  processors=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)
  build_jobs=${CARGO_BUILD_JOBS:-default}
  case "$build_jobs" in
    default) build_jobs=$processors ;;
    [1-9] | [1-9][0-9] | [1-9][0-9][0-9]) ;;
    -[1-9] | -[1-9][0-9] | -[1-9][0-9][0-9])
      build_jobs=$((processors + build_jobs))
      if [ "$build_jobs" -lt 1 ]; then build_jobs=1; fi
      ;;
    *)
      echo "sim-canaries: SCOPE ERROR — at INF_CANARY_BUILDS $builds, CARGO_BUILD_JOBS wants a" \
        "count of 1 to 999, a negative one or 'default', got '$build_jobs'"
      exit 1
      ;;
  esac
  if [ "$builds" -gt "$build_jobs" ]; then builds=$build_jobs; fi
fi
if [ "$builds" -gt 1 ]; then
  for inherited in "${CARGO_MAKEFLAGS:-}" "${MAKEFLAGS:-}" "${MFLAGS:-}"; do
    case " $inherited" in
      *" --jobserver-auth="* | *" --jobserver-fds="*)
        echo "sim-canaries: SCOPE ERROR — at INF_CANARY_BUILDS $builds a job pool is inherited" \
          "('$inherited'): set INF_CANARY_BUILDS=1, or run the lane outside that pool"
        exit 1
        ;;
    esac
  done
fi
if [ -n "${INF_CANARY_HOST:-}" ] && [ -z "${INF_CANARY_ROWS_FILE:-}" ]; then
  echo "sim-canaries: SCOPE ERROR — INF_CANARY_HOST is the self-test's stub route and needs" \
    "INF_CANARY_ROWS_FILE: unset INF_CANARY_HOST, so the table is judged on this host"
  exit 1
fi
if [ -n "${INF_CANARY_BENCH:-}" ] && [ -z "${INF_CANARY_ROWS_FILE:-}" ]; then
  echo "sim-canaries: SCOPE ERROR — INF_CANARY_BENCH is the self-test's stub route and needs" \
    "INF_CANARY_ROWS_FILE: unset INF_CANARY_BENCH, so each binary row runs the inf-bench" \
    "the lane builds"
  exit 1
fi
host=${INF_CANARY_HOST:-$(uname -s)}

rows=(
  # ADR-0090 D5: the segment-blind scanner takes a foreign segment's
  # residue for this life's frames — an honest power-cut image of a
  # recycling log then refuses boot (RECYCLED RESIDUE REFUSED).
  "inf_canary_foreign_segment m2-recycle RESIDUE --sweep 64 --out target/canary-out"
  # F-L19-04: GET answers the stored value with one byte appended. The
  # shared-store replay cannot see it (both sides run the same code); the
  # shadow model (bins/inf-sim/src/harness/shadow.rs) must.
  "inf_canary_reply_lie m0-smoke divergence"
  # ADR-0129 A1 (batch 72): the durable and tiered runners keep their own
  # oracle — each writer expects the reply its own write sequence implies
  # (`REPLY VIOLATION`); the same cfg lies in the tiered read path too
  # (`plane/tiered.rs::read_value`), so both rows prove those teeth.
  "inf_canary_reply_lie m2-durable REPLY"
  "inf_canary_reply_lie m4-tiered REPLY"
  # Issue #11: the re-resolve after a cold wait takes a RAM record as
  # inline without reading its type, so a GET beside a read that promoted
  # a blob's 24-byte reference serves the reference (phase 7d's pair).
  "inf_canary_promoted_extent_inline m4-tiered PROMOTED-EXTENT"
  # ADR-0139 D2 rule 2 at the wire tier: the alias view is always empty,
  # so `DEL` of one alias takes the shared entry from the survivor — the
  # `m45-backfill` alias leg's from-scratch truth must see it.
  "inf_canary_alias_blind m45-backfill alias"
  # ADR-0139 — index identity under a hash alias, one plant per rule.
  # D2 rule 2: the alias view is always empty.
  "inf_canary_alias_blind crate-test inf-store test:index_alias alias_pair_equal_value_delete_one_keeps_the_survivor_indexed"
  "inf_canary_alias_blind crate-test inf-store test:index_alias_model tree_equals_the_model_over_a_collision_dense_universe"
  "inf_canary_alias_blind crate-test inf-store test:index_sidecar a_collision_history_survives_backfill_sidecar_replay_and_flush"
  # D4: coverage decided by hash — an alias's death is taken for the
  # write-set key's.
  "inf_canary_cover_by_hash crate-test inf-store test:index_alias an_evicted_alias_of_a_write_set_key_is_not_the_write_set_key"
  # D9: a 22-bit fragment match is taken as an alias.
  "inf_canary_alias_no_rehash crate-test inf-store test:index_alias a_fragment_neighbour_is_never_treated_as_an_alias"
  # D4: an evicted write-set key skips its hook (the rule before ADR-0139).
  "inf_canary_gate_covered crate-test inf-store test:index_alias gate_deaths_inside_a_bracket_converge_in_both_orders"
  "inf_canary_gate_covered crate-test inf-store test:index_alias pruned_bracket_whose_document_is_evicted_at_the_gate_leaves_no_entry"
  # D4 row 3: a covered death leaves the prune mask set.
  "inf_canary_prune_survives_death crate-test inf-store test:index_alias pruned_bracket_whose_document_the_body_reaps_leaves_no_entry"
  # D4: forgotten entries are skipped in place, not compacted.
  "inf_canary_forget_in_place crate-test inf-store test:index_alias forget_is_compacted_before_the_diff_dedups"
  # D3: the COPY mini-bracket aborts on a refused copy.
  "inf_canary_copy_abort_after_death crate-test inf-store test:index_alias copy_refused_after_reaping_its_expired_target_removes_the_targets_entries"
  "inf_canary_copy_abort_after_death crate-test inf-store test:index_alias cross_db_copy_refused_after_reaping_its_expired_target_removes_the_targets_entries"
  # D9: the held mark lands on one duplicate only.
  "inf_canary_held_on_one crate-test inf-store test:index_alias held_mark_covers_a_duplicated_write_set_key"
  "inf_canary_held_on_one crate-test inf-store test:index_alias wildcard_alias_holding_a_subset_keeps_exactly_the_shared_keys"
  # D9: an equal run is re-marked for every key a member emits — N × N
  # marks for a value repeated N times on both sides (both removal paths).
  "inf_canary_held_remark crate-test inf-store test:index_alias a_repeated_value_is_marked_held_once_by_the_bracket"
  "inf_canary_held_remark crate-test inf-store test:index_alias a_repeated_value_is_marked_held_once_by_the_death_hook"
  # D9: an excluded record's fetch is not charged to the re-hash budget.
  "inf_canary_fetch_uncharged crate-test inf-store lib an_excluded_record_is_a_charged_fetch"
  "inf_canary_fetch_uncharged crate-test inf-store test:index_alias a_write_set_of_aliases_is_charged_per_record_fetch"
  # D10: the death side shrinks without clearing (a no-op past the length).
  "inf_canary_death_scratch_kept crate-test inf-store lib death_scratch_is_released_after_a_large_death_and_a_large_backfill"
  "inf_canary_write_set_split_cap crate-test inf-store lib write_set_table_retention_is_one_combined_bound"
  # D9: every walk budget is ignored.
  "inf_canary_walk_unbounded crate-test inf-store test:index_alias alias_group_of_eight_serves_and_of_nine_degrades"
  # D9: the group budget is kept by the callback, not the traversal.
  "inf_canary_walk_callback_cap crate-test inf-store lib the_long_chain_state_loads_exactly_the_group_budget"
  # D12: the participating set is filled lazily, per evaluated index.
  "inf_canary_lazy_participation crate-test inf-store test:index_alias a_flooding_create_is_refused_and_a_trip_degrades_every_participating_index"
  # ADR-0250 D2: the loader skips the maintenance-rules compare.
  "inf_canary_sidecar_rules_ignored crate-test inf-store test:index_sidecar a_sidecar_written_under_older_maintenance_rules_is_discarded_and_rebuilt"
  # ADR-0099 A1 — the JSON reply account, one plant per rule the types
  # cannot carry; the registry-iterating reply oracle owns all four.
  # R2: `commit_delta` runs the effect before the builder.
  "inf_canary_json_reply_after_effect crate-test inf-server test:json_commands every_json_reply_is_charged_and_refused_before_its_effect"
  # R4: a bulk reply charges nothing.
  "inf_canary_json_reply_uncharged crate-test inf-server test:json_commands every_json_reply_is_charged_and_refused_before_its_effect"
  # R4: a bulk reply charges its payload but not its header and CRLF.
  "inf_canary_json_reply_framing_uncharged crate-test inf-server test:json_commands every_json_reply_is_charged_and_refused_before_its_effect"
  # R5: root `JSON.DEL` deletes before it reserves its reply.
  "inf_canary_json_fixed_unreserved crate-test inf-server test:json_commands every_json_reply_is_charged_and_refused_before_its_effect"
  # ADR-0008 A1 — one wheel node per key hash; a refused key is swept.
  # Rule 3 (I1): every changed deadline allocates a node; the old one lingers.
  "inf_canary_wheel_arm_per_change crate-test inf-store test:expiry one_key_keeps_one_wheel_node_under_every_ttl_rewrite"
  "inf_canary_wheel_arm_per_change crate-test inf-store test:expiry wheel_matches_reference_model_under_churn"
  # Rule 4: every removal leaves a tombstone (no successor copy) — O1's
  # one-tombstone-per-list bound.
  "inf_canary_wheel_tombstone_every_removal crate-test inf-store test:expiry one_key_keeps_one_wheel_node_under_every_ttl_rewrite"
  # Rule 2: a death path skips the schedule transition — O1's stale fire.
  "inf_canary_wheel_death_skips_transition crate-test inf-store test:expiry one_key_keeps_one_wheel_node_under_every_ttl_rewrite"
  # Rule 3's crossing: a refused placement does not owe the sweep (lazy-only).
  "inf_canary_wheel_refused_lazy crate-test inf-store test:expiry refused_keys_expire_actively_at_the_node_cap"
  "inf_canary_wheel_refused_lazy crate-test inf-store test:expiry a_small_node_budget_matches_the_reference_model_under_churn"
  "inf_canary_wheel_refused_lazy m1-cache RETAINED --wheel-nodes-max 64"
  # Rule 4: removal skips the group enumeration (a hash taken for a key).
  "inf_canary_wheel_release_by_hash crate-test inf-store test:expiry a_colliding_hash_keeps_its_node_when_its_twin_dies"
  # Rule 5 and I10: a fire reaps only its first expired member and files
  # its answer unclamped — into the slot being drained.
  "inf_canary_wheel_refile_at_or_before_now crate-test inf-store test:expiry colliding_keys_with_one_deadline_both_expire_actively"
  # Rule 6 (I11): only the sweep's own refusals keep a pass from idling.
  "inf_canary_sweep_owed_by_own_refusals crate-test inf-store test:expiry a_write_refused_behind_the_sweep_cursor_is_reaped"
  # ADR-0139 D9 through the schedule: a walk that never reports `Over`
  # leaves a ninth alias unscheduled and unswept.
  "inf_canary_walk_unbounded crate-test inf-store test:expiry a_ttl_alias_group_of_nine_owes_the_sweep"
  # ADR-0159 A1.6 — the orderings of late issuance, one plant each; the
  # Loom effect witness must see an effect written before an issue go
  # missing after a request that covers it.
  # The issue is Relaxed: issues no longer form a happens-before chain.
  "inf_canary_issue_clock_relaxed loom inf-foundation loom_an_effect_before_the_issue_is_visible_after_the_request A1.6:"
  # A request word is raised with a Relaxed RMW.
  "inf_canary_request_raise_relaxed loom inf-foundation loom_an_effect_before_the_issue_is_visible_after_the_request A1.6:"
  # A request word is read with a Relaxed load.
  "inf_canary_request_read_relaxed loom inf-foundation loom_an_effect_before_the_issue_is_visible_after_the_request A1.6:"
  # ADR-0159 A1.4: `WAIT CELL k`'s confirmation skips its LASTSAVE floor
  # raise, so a LASTSAVE after the WAIT trails the checkpoint it fenced.
  "inf_canary_lastsave_floor_skipped crate-test inf-server lib lastsave_after_wait_cell_covers_the_fenced_checkpoint trails the WAIT"
  "inf_canary_lastsave_floor_skipped crate-test inf-server lib lastsave_and_the_info_gauge_answer_one_value_after_a_wait_cell is below slot"
  # The confirmation raises the floor but does not write the cell's
  # `LastSave`: both surfaces stay below the checkpoint the WAIT fenced.
  "inf_canary_lastsave_cell_stale crate-test inf-server lib lastsave_and_the_info_gauge_answer_one_value_after_a_wait_cell is below slot"
  # INFO's `rdb_last_save_time` renders the sweep's term alone: after a
  # `WAIT CELL k` that confirms ahead of the sweep it differs from LASTSAVE.
  "inf_canary_info_lastsave_from_observation crate-test inf-server lib lastsave_and_the_info_gauge_answer_one_value_after_a_wait_cell rdb_last_save_time and LASTSAVE differ on one cell"
  "inf_canary_info_lastsave_from_observation crate-test inf-sim lib lastsave_and_info_answer_one_second_when_a_wait_confirms_ahead_of_the_sweep rdb_last_save_time and LASTSAVE differ on one cell"
  # The park guard without its own-slot term (interfaces-m2.md, "Cells
  # never fold the whole board"): a cell parks on top of a `WAIT` its own
  # publication satisfied.
  "inf_canary_ckpt_park_guard_own_slot_skipped crate-test inf-sim lib an_own_publication_with_a_waiter_does_not_park_before_its_wake a parked iteration between the publication and its wake"
  # The guard without its cursor term: beyond 64 cells a cell with a waiter
  # parks while its sweep is part-way.
  "inf_canary_ckpt_park_guard_cursor_skipped crate-test inf-sim lib a_part_way_sweep_holds_a_waiting_cell_awake a waiting cell parked while its sweep was part-way"
  # Every cell's sweep watches slot 0: the term is back to nothing on every
  # other cell of a multi-cell node.
  "inf_canary_ckpt_sweep_own_slot_zero crate-test inf-sim lib an_own_publication_on_a_peer_cell_does_not_park_before_its_wake a parked iteration between an own publication on cell 1 and its wake"
  "inf_canary_ckpt_park_guard_own_slot_skipped crate-test inf-sim lib an_own_publication_on_a_peer_cell_does_not_park_before_its_wake a parked iteration between an own publication on cell 1 and its wake"
  # A completed sweep leaves `own_seen` behind: the own-slot term never
  # ends, and a cell with an unsatisfied waiter never parks.
  "inf_canary_ckpt_own_seen_not_advanced crate-test inf-sim lib a_waiter_the_own_publication_does_not_satisfy_lets_the_cell_park the cell never parks after its publication"
  "inf_canary_ckpt_own_seen_not_advanced crate-test inf-server lib an_own_publication_is_unobserved_until_a_sweep_begun_after_it_completes the own-slot term never ended"
  # The own slot loaded as the cursor passes it, not at the sweep's start:
  # beyond 64 cells the term ends over a peer the sweep read too early.
  "inf_canary_ckpt_own_loaded_at_cursor crate-test inf-server lib an_own_publication_is_unobserved_until_a_sweep_begun_after_it_completes the term ended over a slot read before its publication"
  # ADR-0178 — an offer above its class cap is issued by a counted overrun.
  # The answer before it, "not this slice" for ever: the budget scenario's
  # arm (seeds ≡ 1 mod 4; the sweep reaches 0xC0FFF1) must see an oversized
  # checkpoint block wait past T_ckpt, and R1 and R2 must fail.
  "inf_canary_unattainable_deferred m2-device-budget T_ckpt --sweep 4"
  "inf_canary_unattainable_deferred crate-test inf-runtime lib a_checkpoint_block_above_the_class_cap_is_issued_within_its_bound"
  "inf_canary_unattainable_deferred crate-test inf-server test:node_e2e a_checkpoint_holding_a_value_above_the_class_cap_completes"
  # The overrun granted from any held credit: an attainable offer beside a
  # same-class overrunner starves (the class oracle's I12).
  "inf_canary_overrun_any_held crate-test inf-runtime lib no_background_offer_waits_past_its_bound"
  # A grant ends the rest pass and its refund leaves it ended: every
  # overrun behind a zero-work sibling starves (I14).
  "inf_canary_grant_clears_rest crate-test inf-runtime lib no_background_offer_waits_past_its_bound"
  # ADR-0178 D2: the checkpoint keep-up term floored on its own before the
  # max drops up to (α − 1)/α byte a refill near the crossover.
  "inf_canary_keepup_truncates crate-test inf-runtime lib the_keepup_floor_keeps_its_remainder_at_the_crossover"
  "inf_canary_keepup_truncates crate-test inf-runtime lib no_background_offer_waits_past_its_bound"
  # ADR-0178 D3's tier row — the tier flush's groups and the cell's turn,
  # one plant per rule, judged by the tier-budget shape's own oracles.
  # The group is every unsent write: a whole 1 MiB round offered at once,
  # above the class cap at the hostile share.
  "inf_canary_tier_group_whole_round m4-tier-budget TIER-CAP --tier-leg two-1mb-hostile"
  # The issue visit starts at index 0 and continues past a refusal: on the
  # thief leg the thief, first in the visit, takes every opening while it
  # holds a sealed backlog, and the second namespace's group, larger on
  # bytes and not smaller on ops, waits for that backlog, past n × T_c.
  # The plant's one row: with rounds bounded by the slice, a second
  # namespace with small groups is served between a backlog's rounds
  # whatever the visit order, and at the binary a starved writer's typed
  # timeout fails a test before its witness, so the binary tests stay
  # tests of the fair build.
  "inf_canary_tier_turn_index_order m4-tier-budget TIER-TURN --tier-leg two-1mb-thief"
  # A retry group reaches the driver with no offer: the spend falls below
  # what the disk saw, on the retry arm.
  "inf_canary_tier_retry_ungranted m4-tier-budget TIER-SPEND --tier-leg two-8mb --plant tier-write-eio"
  # The barrier group is offered with a write outstanding: the fsync lands
  # before the write, the round completes, and a cut loses bytes of a file
  # the unit names: the boot after it refuses the file, whose footer the
  # device never held, before any key audit. The scenario's row needs a cut
  # between the two completions, which one seed in six has: a change of the
  # tier's timing moves it (`canary-lane.py --reseed` finds the next). Its
  # row in the ordered part holds the order itself, at any timing.
  "inf_canary_tier_barrier_early m4-tier-budget footer --tier-leg eight-1mb --seed 0xC11E11"
  # Every idle namespace with work plans in the same turn: the eight
  # namespaces' per-iteration plan count reads two or more.
  "inf_canary_tier_plan_every_namespace m4-tier-budget TIER-PLAN --tier-leg eight-1mb"
  # The active file's cold window is planned from its staged length: a
  # read below the confirmable length reaches frames a held round has not
  # written, and the driver answers short.
  "inf_canary_cold_window_staged_len crate-test inf-server lib a_cold_read_below_the_confirmable_length_fills_its_window_while_a_round_is_held the window is filled"
  # ADR-0155 D2/D3: the tier round's plan reserves one batch window fewer
  # than its span takes — the round envelope test's stage must stop at the
  # take past the reservation.
  "inf_canary_tier_plan_window_short crate-test inf-log lib the_round_envelope_holds_over_its_two_hundred_cases past the round plan's reservation"
  # ADR-0155 D5: the round's windows return to the pool at its last
  # write's send — the custody test's held completion must read a
  # recycled window.
  "inf_canary_tier_window_early_put crate-test inf-log lib a_held_completion_reads_its_own_window_until_the_round_ends reads a recycled window"
  # ADR-0163 D2: the cell's loop never takes its serve mark, so the census
  # its containers registered with stays assembling — what a loop marking
  # another census leaves. The assembly rule's liveness, on every cell; no
  # `Assembly` row is needed (the counter's own plant is the census test's).
  "inf_canary_serve_mark_skipped m0-smoke census-never-marked"
  # ADR-0163 D2 — the capped deque's admission compare, both plants on the
  # reclaim marks' wedge leg. The first admits one entry fewer on a
  # `Serving` row (it reads the row's fill): the row reaches 15 of its 16 and
  # the leg's engagement reads it unfilled. The second admits at the cap: the
  # row holds 17 and the census's cap bound reads it over.
  "inf_canary_cap_minus_one m4-epoch-marks cap-row-unfilled --marks-leg wedge"
  "inf_canary_cap_admits_at_cap m4-epoch-marks cap-high-water-over --marks-leg wedge"
  # The first plant read by the census's crossing rule on the same leg:
  # the marks cross their cap on every seed, and one short the row answers
  # `Full` at 15 live, below the 16 it admits now — a crossing short of
  # the cap, which only that clause prints.
  "inf_canary_cap_minus_one m4-epoch-marks cap-crossed-short --marks-leg wedge"
  # The same two plants on the fsync ledger's frame queue, on the reorder
  # window's leg, whose wedged plain write fills the queue on the row's seed.
  # One short, the frame's hold answers at 15 of its 16 and the leg's clause
  # reads the queue's row below its cap on a cell that held a frame for it;
  # at the cap the queue takes a 17th frame, which the census reads over
  # its cap.
  "inf_canary_cap_minus_one m2-reorder-window frame-queue-unfilled"
  "inf_canary_cap_admits_at_cap m2-reorder-window cap-high-water-over"
  # The leg's vacuity plant: no wedge, so the queue never fills, no footer's
  # sync waits one out, and the leg's engagement reads it.
  "inf_canary_reorder_wedge_zero m2-reorder-window frame-queue-unengaged"
  # The fsync ledger's rotation class on the ledger-wedge leg, whose sim
  # disk holds a seal while the log keeps rotating. The seals left out of
  # their class's count: the rotations run unpaced and three or more
  # segment ids appear inside the hold, which the leg's disk clause reads
  # from the sim disk's names, and the hold counter reads none.
  "inf_canary_ledger_rotation_unpaced m2-ledger-wedge wedge-ids-over --wedge-leg main"
  "inf_canary_ledger_rotation_unpaced m2-ledger-wedge wedge-hold-uncounted --wedge-leg main"
  # The same plant read by the derived-counter clause: each unpaced
  # rotation owes a fresh segment's prealloc barrier, and behind the held
  # seal those barriers stay unfolded until their class is at its budget,
  # so MAINTAIN skips the next one, which the clause reads (0 on every
  # durable scenario's plain build).
  "inf_canary_ledger_rotation_unpaced m2-ledger-wedge ledger-prealloc-deferred --wedge-leg main"
  # The ack map sized as the frame queue alone: inside the hold sixteen
  # write-through frames keep their points behind the held seal, and the
  # seventeenth finds the map full, which the derived-counter clause reads.
  "inf_canary_ack_map_window_only m2-ledger-wedge ack-map-held --wedge-leg main"
  # The leg's three vacuity plants, one per clause: the log `Buffered` (no
  # class-upgrade rotation, so no arming), the hold on the first segment
  # (no fdatasync names it after the arming), and a 1 ms hold (too short
  # for sixteen frames to land behind the seal).
  "inf_canary_wedge_buffered m2-ledger-wedge wedge-arming-unreached --wedge-leg main"
  "inf_canary_wedge_wrong_name m2-ledger-wedge wedge-hold-unengaged --wedge-leg main"
  "inf_canary_wedge_short_hold m2-ledger-wedge wedge-window-unreached --wedge-leg main"
  # The first plant at the edges of the capped holders no leg fills to
  # their cap, at the unit tier, each test's own token: the fsync ledger
  # (44, the class budgets' sum), the ack map (61, the queue, the ledger
  # and one) and a tier round's holders (70 writes, 4 barriers, 3 effects,
  # 2 staged seals). Each test probes a holder of the cap before any push
  # that would meet the product's fail-stop.
  "inf_canary_cap_minus_one crate-test inf-log lib the_ledger_cap_admits_every_class_at_its_budget ledger-edge-short"
  "inf_canary_cap_minus_one crate-test inf-server lib the_ack_map_cap_admits_the_queue_the_ledger_and_one ack-map-edge-short"
  "inf_canary_cap_minus_one crate-test inf-log lib every_round_holder_admits_the_widest_round round-edge-short"
  # The first plant at the marks' cap edge, at both unit tiers: 15 and 16
  # ack classes held with the watermark held keep one mark each. One
  # short, the 16th class merges into the back, and the edge's count
  # assertion reads 15 where 16 by its token, which no other assertion of
  # the two tests prints.
  "inf_canary_cap_minus_one crate-test inf-server lib fifteen_and_sixteen_sealed_ticks_hold_one_mark_each_without_a_crossing marks-edge-short"
  "inf_canary_cap_minus_one crate-test inf-server lib fifteen_and_sixteen_sealed_ticks_keep_one_mark_each_and_cross_nothing marks-edge-short"
  # The same plant on a `Retire` slab, whose arm admits one occupant fewer
  # than its capacity now: two slots retire one at a time (the high water
  # stays 1, the capacity now falls to 2), so the fill answers `Full` at 1
  # live and the census's crossing rule reads the row crossed below its
  # capacity now. Two slots live before the retirements would raise the
  # high water to 2 first, and the rule could not go red.
  "inf_canary_cap_minus_one crate-test inf-sim lib a_retire_slab_crossing_after_two_retirements_reads_its_capacity_now cap-crossed-short"
  # The same plant on a map, whose admission compare admits one entry
  # fewer than its cap on a serving row: the fill answers `Full` at 3 of
  # 4 live, and the census's crossing rule reads the row crossed below its
  # capacity now, which for a map is always its cap.
  "inf_canary_cap_minus_one crate-test inf-sim lib a_map_crossing_while_serving_reads_its_full_cap cap-crossed-short"
  # ADR-0171 A2.2: the slab's access skips the instance compare, so another
  # slab's live handle, holding the same index and generation, reads and
  # takes this slab's occupant; the two-instance model test reads it.
  "inf_canary_slab_instance_blind crate-test inf-foundation lib another_slabs_live_handle_is_stale_and_changes_neither slab-instance-blind"
  # The same plant on the timer set (ADR-0194 D6): two sets on one census,
  # built and reserved alike, so another set's owner names a live owner of
  # this set; its close must be Stale, and planted it releases that owner.
  "inf_canary_slab_instance_blind crate-test inf-runtime test:timer_model another_sets_close_releases_nothing another set's close is Stale"
  # ADR-0154 D2: a cancel removes its arm's entry. Planted, it leaves it,
  # and the model reads the heap's entries off its Armed owners.
  "inf_canary_timer_lazy_cancel crate-test inf-runtime test:timer_model the_set_matches_the_model_on_two_sets_driven_alike the bijection"
  # ADR-0154 D3: nothing falls due before its rounded deadline. Planted,
  # the minimum is due a millisecond early.
  "inf_canary_timer_fires_early crate-test inf-runtime test:timer_model the_set_matches_the_model_on_two_sets_driven_alike the set's due is the model's"
  # ADR-0154 D2: no position is handed out while its owner's callback
  # runs. Planted, a close in the callback frees the position at once.
  "inf_canary_timer_reuse_in_callback crate-test inf-runtime test:timer_model the_set_matches_the_model_on_two_sets_driven_alike D2's outcome for a close"
  # A heap entry stays fresh by order: a close removes an Armed owner's
  # entry before its position's take. Planted, the entry outlives the take.
  "inf_canary_timer_close_keeps_entry crate-test inf-runtime test:timer_model the_set_matches_the_model_on_two_sets_driven_alike the bijection"
  # ADR-0154 D3: a turn begins at most 64 timer callbacks, each spending
  # one unit of its allowance. Planted, a callback spends none, and the
  # delivery test's turn begins all 65 due timers.
  "inf_canary_timer_allowance_unspent crate-test inf-runtime test:reactor sixty_five_due_timers_take_two_turns_and_no_park callbacks begun per iteration"
  # ADR-0154 D3: a due timer is ready work, which the park decision polls
  # on. Planted, the decision parks on it, at spin_iters 1 and 0.
  "inf_canary_timer_park_hides_due crate-test inf-runtime test:reactor sixty_five_due_timers_take_two_turns_and_no_park callbacks begun per iteration"
  # ADR-0154 D4: the everysec tick arms its successor a second on. Planted,
  # it ticks once, so the fill scenario's one everysec writer, with no
  # always barrier to cover its frames, loses acked writes at the cut, and
  # the audit's everysec bound reads them.
  "inf_canary_everysec_no_successor m2-fill-tick DURABILITY"
  # ADR-0154 D1: the server's timer cap is its role count, every position
  # reserved at the assembly. Planted one short, every assembly's last
  # reserve is refused before the cell's loop exists, by its own token.
  "inf_canary_timer_owners_short m0-smoke timer-owners-full-at-assembly"
  # ADR-0163 D2: the census is born serving, so the timer set's `Assembly`
  # row registers and fills after the serve mark: the census counts each
  # as an assembly violation, and the census verdict reads the count.
  "inf_canary_serve_mark_first m0-smoke cap-assembly-violated"
  # ADR-0277, ADR-0092 D1: a hold arms its window, so a parked loop wakes
  # to seal it. Planted, each hold's episode holds its owner's arm cancelled
  # at the build and arms nothing: TM3 reads a held frame's park outliving
  # its window on both hold legs, and the binary's owning cell reads one
  # timer armed at most, its everysec owner's.
  "inf_canary_hold_arms_nothing m2-fill-tick held-park-outlives-window --park-at-once"
  "inf_canary_hold_arms_nothing m2-group-hold held-park-outlives-window --park-at-once"
  "inf_canary_hold_arms_nothing crate-test infinityd test:timer_owners a_burst_of_fill_episodes_leaves_one_fill_timer_per_cell its everysec and fill owners"
  # TM3's engagement: planted, the oracle reads no held state, so a leg's
  # run judges nothing and is vacuous.
  "inf_canary_wake_never_held m2-fill-tick held-park-unengaged --park-at-once"
  "inf_canary_wake_never_held m2-group-hold held-park-unengaged --park-at-once"
  # ADR-0118 D2: the accept retry re-arms a parked listener one window
  # after its failure. Planted, its callback pushes no accept arm: on the
  # broken-listener leg, which no `Close` resumes, the accept-retry oracle
  # reads every parked arm still open at the run's end, and the queued
  # clients stall.
  "inf_canary_accept_retry_no_rearm m0-smoke accept-retry-missing --plant accept-broken"
  # The accept-retry oracle's engagement: planted, it reads no park, so the
  # leg's run judges nothing and is vacuous.
  "inf_canary_accept_retry_park_unread m0-smoke accept-retry-unengaged --plant accept-broken"
  # The accept-retry leg rests on the driver contract: a `Close` resumes an
  # exhaustion park only. Planted in the simulator's driver, a `Close`
  # resumes the broken park too, and the oracle reads each park resumed with
  # no retry.
  "inf_canary_accept_close_resumes_any m0-smoke accept-retry-by-close --plant accept-broken"
  # The retry waits its window, so a persistent failure costs one accept a
  # window, never a spin (ADR-0118 D2). Planted, the failure re-arms the
  # listener at once, and the oracle reads each retry before its deadline.
  "inf_canary_accept_retry_at_once m0-smoke accept-retry-early --plant accept-broken"
  # The retry falls due within its rounding millisecond of the window
  # (ADR-0154 D3). Planted, it falls due 2 ms past the window, and the
  # oracle reads each retry past its bound.
  "inf_canary_accept_retry_late m0-smoke accept-retry-late --plant accept-broken"
  # The oracle judges each park against its own deadline, so a retry one
  # rounding millisecond early is red as well: the timer set's due test
  # planted a millisecond early (the model's row above), on this leg.
  "inf_canary_timer_fires_early m0-smoke accept-retry-early --plant accept-broken"
  # ADR-0151 D5: a retire step drops the rest of the slab whole, the retire
  # path every site uses. On a serving cell the census counts the unsliced
  # drop, and this debug build asserts it with its token.
  "inf_canary_unsliced_drop crate-test inf-foundation lib a_live_slab_retires_by_steps_with_no_unsliced_drop unsliced-drop"
  # The same two plants on the extent-seal window's burst leg. One short,
  # the window holds 15 of its 16 and the leg's engagement reads it
  # unfilled; at the cap it admits a 17th extent barrier, which the census
  # reads over its cap and the sim disk reads as a 17th open extent file.
  "inf_canary_cap_minus_one m4-extent-window cap-row-unfilled --window-leg burst"
  "inf_canary_cap_admits_at_cap m4-extent-window cap-high-water-over --window-leg burst"
  "inf_canary_cap_admits_at_cap m4-extent-window extent-handles-over --window-leg burst"
  # The first plant read by the crossing rule on the burst, which must
  # cross the window: one short, it answers `Full` at 15 of its 16.
  "inf_canary_cap_minus_one m4-extent-window cap-crossed-short --window-leg burst"
  # The first plant on the window's cap leg, whose 16 writers each hold at
  # most one entry, so at exactly the cap the window fills and never
  # crosses. One short, the row holds 15 of its 16 and the 16th arrival of
  # the first burst finds the window full and parks: both of the leg's
  # clauses read it, each by its own token, on every seed (the refusal is
  # the writer count's, not the timing's).
  "inf_canary_cap_minus_one m4-extent-window cap-row-unfilled --window-leg cap"
  "inf_canary_cap_minus_one m4-extent-window cap-row-crossed --window-leg cap"
  # ADR-0163 D2 — the extent-seal window's queue, one plant per rule. The
  # handout skips its wakes: the writers parked behind the first window are
  # never woken, and the run stops with replies owed.
  "inf_canary_extent_window_no_wake m4-extent-window writer-left-parked --window-leg burst"
  # The same plant reaches the burst's file count: the client that left
  # while parked is never woken, so its write never lands, and the files
  # created fall one short of the writes acknowledged and the writes of the
  # clients that left (16 against 16 and 1 on 256 of 256 seeds from
  # 0xC0FFEE, so one seed catches).
  "inf_canary_extent_window_no_wake m4-extent-window extent-files-under-writes --window-leg burst"
  # The handout wakes every parked writer and each retries as an arrival:
  # some 50 cold resolves at once overflow a cold FIFO of 16 places, and a
  # writer reads `BUSY`.
  "inf_canary_extent_window_wake_all m4-extent-window extent-reply-busy --window-leg cold"
  # The fold hands its freed units out at once and nothing closes the
  # window: blob writers keep registering behind the held frame, so the
  # first writers' frame waits for the whole queue and they have no reply
  # by the step that creates the 33rd extent file.
  "inf_canary_extent_window_handout_at_fold m4-extent-window extent-hold-overran --window-leg burst"
  # The arrival test ignores the turns out and the writers parked while the
  # window is open: the 57th writer, sent while the first handout's turns
  # resolve, takes a unit, and the 16th turn finds the window full.
  "inf_canary_extent_window_arrival_blind m4-extent-window turn-refused --window-leg cold"
  # ADR-0163 D2 — the reclaim marks, one plant per rule. The back merge
  # takes the later epoch and keeps the earlier seq: a merged mark pops at
  # the earlier class's barrier and reclaims deaths whose killing records
  # are not durable, so the wedge leg's cut (the first extent reclaim after
  # a crossing) loses an acknowledged blob value's extent. Only some seeds
  # do: the cut must land while the later class's write-through entry is
  # still in flight. On the planted build 104 of 1,024 seeds from 0xC0FFEE
  # are red (about 1 in 10; the longest green run is 72 seeds), so the row
  # sweeps 256, where all green has a chance of about 1e-12. The rule: at
  # least twice the seeds that bring that chance below 1e-3 at the measured
  # rate (130 here); re-measure on 1,024 seeds whenever the wedge leg's
  # traffic changes. The expected text is the audit's token for a key whose
  # extent read fails after the reboot, which no other violation carries.
  "inf_canary_epoch_mark_keeps_old_seq m4-epoch-marks blob-extent-unreadable --marks-leg wedge --sweep 256"
  # The class search answers the builder for every seq: a tick replaces the
  # back by every later pair, so a standalone over the written frame leaves
  # its death waiting — the model test reads the reclaim epoch below the
  # uncapped rule's.
  "inf_canary_epoch_mark_class_blind crate-test inf-server lib a_standalone_over_the_written_frame_reclaims_its_death below the list's"
  # The marks' everysec leg, below the cap: no wedge, so every merge is
  # exact, no crossing, and at least two marks held. A class search that
  # reads every seq above the watermark as its own class merges nothing:
  # the hundreds of ticks inside one barrier period fill the marks and
  # cross their cap. On the planted build 256 of 256 seeds from 0xC0FFEE
  # are red (at least 16 crossings a cell), so one seed catches;
  # re-measure on 256 seeds whenever the leg's traffic changes.
  "inf_canary_epoch_mark_class_per_seq m4-epoch-marks everysec-marks-crossed --marks-leg everysec"
  # The class-blind search on the same leg: every tick replaces the back,
  # so one mark is held where the leg holds two, and its vacuity clause
  # reads it. On the planted build 256 of 256 seeds from 0xC0FFEE are red
  # (one mark on every cell), so one seed catches.
  "inf_canary_epoch_mark_class_blind m4-epoch-marks everysec-marks-unheld --marks-leg everysec"
  # ADR-0174 D2 rule 6: `room` answers `Demote(tail)` where the need lies
  # above the tail — no pad. The room property judges every demote target
  # (a page multiple above the head, at or below the tail) and the placed
  # record by the window inequality written out in the test.
  "inf_canary_replay_no_pad crate-test inf-store lib room_reaches_fits_in_four_asks_exhaustively_at_a_four_unit_page"
  "inf_canary_replay_no_pad crate-test inf-store lib room_pads_the_hostile_specs_at_the_commit_page"
  # The same plant in the DST's spec-variant class (m4-recovery): a boot
  # at a window below its ring meets a need above its tail and, unpadded,
  # asks a fifth time. Case (a)'s window is above half its ring, where no
  # page pad is placed, so this row is red on a ring-top need.
  "inf_canary_replay_no_pad m4-recovery RoomAsks --spec-variant ring-top"
  # Case (b)'s answer alone removed — a page pad's need demotes to the
  # tail, the ring-top pad kept: the page case asks a fifth time on a page
  # need.
  "inf_canary_replay_no_page_pad m4-recovery RoomAsks --spec-variant page"
  # ADR-0174 D3: `ColdKey`'s constructor checks nothing — another key's
  # record, a type tag of 0 and a length past the file each parse, and the
  # rebuild answers "distinct" (or `lookup`'s own hash check, in debug)
  # where the identity refusal is expected.
  "inf_canary_replay_settle_unchecked crate-test inf-store test:tiered_shadow a_rebuilt_slot_settles_only_on_a_verified_record_of_its_hash"
  # ADR-0174 D1: the replay entry answers a `Demote` with the refusal HEAD
  # made — a tail above the window fails the boot again.
  "inf_canary_replay_no_demote crate-test inf-store test:tiered_recovery a_tail_of_three_windows_replays_into_the_recovered_table Store(OutOfMemory)"
  # ADR-0174 D3 R7 skipped at the seal: a sealed winner leaves its
  # same-key cold twin, which the lookup serves — the key census.
  "inf_canary_replay_seal_no_settle crate-test inf-store test:tiered_replay a_shadow_pair_in_the_unit_settles_at_the_sealed_winner (a)"
  # ADR-0174 D3 R10's end settle skipped: the rebuild tickets same-key pairs in a
  # namespace that demoted — census (d).
  "inf_canary_replay_no_end_settle crate-test inf-store test:tiered_replay rewrites_still_open_at_the_end_of_replay_are_settled_before_ready (d)"
  # ADR-0174 D3 R6's reads skipped: a replayed DEL leaves the key's demoted
  # copy, which serves — census (a).
  "inf_canary_replay_del_no_verify crate-test inf-store test:tiered_replay deletes_in_the_tail_resolve_against_demoted_copies (a)"
  # The same plant in the DST: m4-tiered's class deletes aged keys whose
  # copies the reboot demoted; a resurrected one is outside the admissible
  # set (the smoke seed draws three windows, so its keys age).
  "inf_canary_replay_del_no_verify m4-tiered DURABILITY --replay-above-window"
  # The same plant at the shipped topology: the four-cell binary's replayed
  # deletes of keys written over a window ago leave the demoted copies.
  "inf_canary_replay_del_no_verify crate-test infinityd test:replay_spill a_tail_above_every_cells_window_boots_under_fsync_always DELETED KEY PRESENT"
  # ADR-0174 D3 R8: the boot's ref settle chains nothing, so the next
  # delete stages no marker for it and the key resurrects on the second
  # boot — census (a).
  "inf_canary_replay_origin_drop crate-test inf-store test:tiered_replay a_ref_settled_by_boot_one_stays_deleted_across_a_second_crash (a)"
  # The same rule where a dead tail copy of the key lies below the live
  # one: the ref must ride the live copy's origins, or it resurrects.
  "inf_canary_replay_origin_drop crate-test inf-store test:tiered_replay a_ref_settles_into_the_live_tail_copy_not_the_dead_one_below_it (a)"
  # The same plant in the DST's two-crash row (m4-recovery's class, last
  # life): the live DEL stages no marker for the settled ref, so the ref
  # outlives the second boot's tail and the deleted key returns.
  "inf_canary_replay_origin_drop m4-recovery outlived --replay-above-window"
  # ADR-0174 D3 R9 skipped: the settled ref's blob reference stays
  # with no slot — the blob census.
  "inf_canary_replay_blob_release_skip crate-test inf-store test:tiered_replay a_blob_ref_settled_during_image_load_is_released_at_the_end_of_the_checkpoint reference"
  # ADR-0174 D3 R8: the ref arm charges the record's bytes — a recovered
  # file above its true dead bytes (the dead-byte census).
  "inf_canary_replay_ref_settle_charges crate-test inf-store test:tiered_replay a_death_the_crashed_life_charged_is_not_charged_again over-counts"
  "inf_canary_replay_ref_settle_charges crate-test inf-store test:tiered_replay a_death_the_crashed_life_charged_by_a_del_of_a_blind_set_pair_is_not_charged_again over-counts"
  # ADR-0174 D3 R11 skipped: a live-set entry names a boot file and
  # overwrites its counters — a boot file that is not byte-exact.
  "inf_canary_replay_restore_unguarded crate-test inf-store test:tiered_replay a_live_set_entry_naming_a_boot_file_restores_nothing byte-exact"
  # ADR-0174 D5: the hand-over closes the boot-sealed handles instead
  # of returning them — fewer handles than sealed files.
  "inf_canary_replay_handles_dropped crate-test inf-store test:tiered_replay committed_pages_around_the_window_decide_whether_the_boot_demotes one handle per sealed file"
  # ADR-0174 D2 rule 5: the step seals the file to free the partial frame
  # — a boot file with the stall reason (the seal-reason census).
  "inf_canary_replay_stall_seal crate-test inf-store test:tiered_replay a_rewritten_key_keeps_one_slot_with_the_newest_value Stall"
  # The same plant breaks the barrier arithmetic: a seal the writer made
  # that the boot pipeline's counters do not hold.
  "inf_canary_replay_stall_seal crate-test inf-store test:tiered_replay record_lengths_and_slices_demote_with_one_barrier_per_step_and_per_seal the counter is the writer's"
  # The same plant in the DST's spec-variant class, each case: m4-recovery's
  # boot-file census reads every boot file's footer from the tier directory
  # — a boot file with the stall reason.
  "inf_canary_replay_stall_seal m4-recovery SEAL-REASON --spec-variant ring-top"
  "inf_canary_replay_stall_seal m4-recovery SEAL-REASON --spec-variant page"
  # ADR-0174 D2 rule 5: a boot seals at the capacity target only before a
  # range that would take its file past it. Planted, the boot pipeline
  # seals before every range: the census sees a capacity-sealed file whose
  # successor does not overflow it, and more files than the bound on the
  # span the boot flushed (⌊2D ÷ C⌋, or ⌊D ÷ (C − S)⌋ under ranges below the
  # capacity, + ⌈D ÷ ring⌉ + page pads + the hand-over's one).
  "inf_canary_replay_seal_every_range m4-recovery successor --replay-above-window"
  "inf_canary_replay_seal_every_range m4-recovery FILES-SEALED-BOUND --replay-above-window"
  # ADR-0174 D4 skipped: a namespace no manifest section names keeps its
  # dead-life tier files, and the first flush after the boot fails on the
  # existing file (tier creation is `create_new`).
  "inf_canary_replay_no_section_gc crate-test inf-server test:recover_no_section a_namespace_without_a_manifest_section_removes_its_dead_life_files_before_the_first_flush AlreadyExists"
  # The same plant under a power cut of a demoting boot: the cut boot's
  # files outlive it and the next boot's first demote step refuses on one
  # (ADR-0174 D5: a crash during a demoting boot changes nothing the next
  # boot recovers).
  "inf_canary_replay_no_section_gc crate-test inf-server test:recover_replay_steps a_demoting_boot_cut_at_each_point_once_or_twice_recovers_the_uncut_boot the next boot refused"
  # ADR-0174 R10: the driver hands the end settle no budget, so one step
  # walks the whole open span and the last step's charge passes its
  # budget, one record's unit and the hand-over's drain.
  "inf_canary_replay_settle_unbudgeted crate-test inf-server test:recover_replay_steps every_step_yields_at_the_first_boundary_where_its_reads_and_charge_reach_the_budget SETTLE BUDGET VIOLATION"
  # The same rule at twice the budget: at 8 MiB the whole settle is the
  # last step, so the hand-over's drain bound (one barrier and the
  # rebuild's reads) is what sees it.
  "inf_canary_replay_settle_doubled crate-test inf-server test:recover_replay_steps every_step_yields_at_the_first_boundary_where_its_reads_and_charge_reach_the_budget SETTLE BUDGET VIOLATION"
  # The same oracle's other two rules: a replay step's yield test that
  # leaves the boot I/O out (at 8 MiB a step spans several demote steps),
  # and a driver that charges no boot I/O (a step wrote tier bytes
  # uncharged).
  "inf_canary_replay_yield_uncharged crate-test inf-server test:recover_replay_steps every_step_yields_at_the_first_boundary_where_its_reads_and_charge_reach_the_budget passes the budget by more than one record's unit"
  "inf_canary_replay_charge_dropped crate-test inf-server test:recover_replay_steps every_step_yields_at_the_first_boundary_where_its_reads_and_charge_reach_the_budget tier files grew under a charge of 0"
  # ADR-0174 A1, a replay step bounded by its budget and one unit: the
  # step judge prices each step from what the filesystem saw. Planted, the
  # frame walk never asks its budget and a demote step runs whole inside
  # the step that enters the frame (the shape before the walk resumed
  # inside a frame); or the seal walk ignores the budget left.
  "inf_canary_recover_frame_whole crate-test inf-server test:recover_replay_steps a_frame_of_rewrites_of_demoted_keys_is_replayed_under_the_step_judge JUDGE"
  "inf_canary_recover_seal_unbudgeted crate-test inf-server test:recover_replay_steps a_frame_of_rewrites_of_demoted_keys_is_replayed_under_the_step_judge JUDGE"
  # A delete that read its demoted copy is a priced answer the walk asks
  # after. Planted, it answers unpriced: a whole walk runs every read.
  "inf_canary_recover_del_unasked crate-test inf-server test:recover_replay_steps a_frame_of_deletes_of_demoted_keys_asks_after_each_priced_delete JUDGE"
  # Every record is applied once, in log order, at every budget: budget
  # independence against the run that never parks. Planted, a resumed walk
  # passes a record that needs room (the room it waits on outlives the log,
  # and the boot refuses), or applies its last consumed record again (the
  # counters differ).
  "inf_canary_recover_skip_on_resume crate-test inf-server test:recover_replay_steps every_budget_recovers_the_state_of_the_unparked_boot a record waiting for room"
  "inf_canary_recover_twice_on_resume crate-test inf-server test:recover_replay_steps every_budget_recovers_the_state_of_the_unparked_boot BUDGET INDEPENDENCE"
  # The begin-LSN test runs on every walk. Planted, only on one that starts
  # at a frame's entry: a resumed walk applies records older than the
  # checkpoint.
  "inf_canary_recover_begin_skip_entry_only crate-test inf-server test:recover_replay_steps a_parked_frame_across_the_begin_lsn_skips_below_and_applies_above_once BEGIN:"
  # The move that leaves no record runs the record iterator's end check.
  # Planted, the frame ends on its count alone and a short-count frame
  # boots.
  "inf_canary_recover_frame_end_counted crate-test inf-server test:recover_replay_steps a_frame_whose_count_is_short_refuses_the_boot_at_every_budget SHORT COUNT"
  # A record's room asks count across suspensions (ADR-0174 D2 rule 1, A1.3).
  # Planted, a resumed demote step's room question counts as a new ask.
  "inf_canary_recover_room_reask_counted crate-test inf-server test:recover_replay_steps room_asks_count_across_suspensions_and_the_hostile_spec_boots RoomAsks"
  # A walk that fits asks its budget once. Planted, a whole walk asks after
  # every record.
  "inf_canary_recover_ask_per_record crate-test inf-server test:recover_replay_steps a_unit_that_fits_asks_once_per_frame_and_per_section ASK COUNT"
  # A checkpoint step yields at the next record or entry inside a section,
  # and asks after each index-sidecar section. Planted, a section's walk
  # never parks: a records section's demote steps run inside the step that
  # enters it, an entry section applies every entry, and a run of sidecar
  # sections loads in one step.
  "inf_canary_recover_section_whole crate-test inf-server test:recover_replay_steps a_records_section_of_rewrites_of_cold_keys_is_loaded_under_the_step_judge (Ick)"
  "inf_canary_recover_section_whole crate-test inf-server test:recover_replay_steps entry_sections_and_the_end_of_the_checkpoint_are_applied_under_the_step_judge ENTRIES"
  "inf_canary_recover_section_whole crate-test inf-server test:recover_replay_steps a_run_of_index_sidecar_sections_yields_after_each_section JUDGE"
  # The end of the checkpoint's releases are RAM units at their price.
  # Planted, they charge nothing: one step walks the whole list.
  "inf_canary_recover_probe_uncharged crate-test inf-server test:recover_replay_steps entry_sections_and_the_end_of_the_checkpoint_are_applied_under_the_step_judge RELEASES"
  # A resumed section walk passes no record unapplied. Planted, it passes
  # a record that needs room (the boot refuses, or a key is absent).
  "inf_canary_recover_skip_on_resume crate-test inf-server test:recover_replay_steps every_budget_recovers_the_checkpoint_of_the_unparked_boot BUDGET INDEPENDENCE"
  # A step that parks inside the section it entered adds to its work gauge
  # the section's bytes it left. Planted, it adds their price: the RAM price
  # of every entry no step has applied yet.
  "inf_canary_recover_parked_priced crate-test inf-server test:recover_replay_steps entry_sections_and_the_end_of_the_checkpoint_are_applied_under_the_step_judge GAUGE"
  # The end of the checkpoint releases its listed addresses in settle order
  # at every step budget. Planted, a call that resumes inside the list
  # releases its batch in reverse.
  "inf_canary_replay_release_reordered crate-test inf-store lib the_end_of_the_checkpoint_releases_blob_references_in_settle_order two a call"
  "inf_canary_replay_release_reordered crate-test inf-server test:recover_replay_steps every_budget_recovers_the_checkpoint_of_the_unparked_boot reclaim queue's order"
  # ADR-0061 D6: the 0x05 pass lists the entry of a record the walk imaged
  # (a ticket winner below the watermark, ADR-0093 A12) — the boot
  # registers the extent at both addresses and its count stays one above
  # its slots (the blob census).
  "inf_canary_ckpt_image_listed crate-test inf-store test:tiered_replay an_imaged_ticket_winner_is_not_also_a_blob_reference_entry its refcount is the slots that name it"
  # The same plant in the DST, on a seed of each of m4-recovery's
  # spec-variant cases that meets the shape: the refcount oracle.
  "inf_canary_ckpt_image_listed m4-recovery refcount --spec-variant page --seed 0xD5EE000D"
  "inf_canary_ckpt_image_listed m4-recovery refcount --spec-variant ring-top --seed 0xD5EE002E"
  # The same plant from the wire: the published checkpoint read back, and
  # the extents live after the restart's `DEL` of the key.
  "inf_canary_ckpt_image_listed crate-test inf-server test:node_e2e a_checkpoint_names_a_ticketed_blob_winner_in_its_image_alone the 0x05 section lists the imaged winner's extent"
  # ADR-0093 A12: a walk fixes each record's form when it begins.
  # Unlatched, a ticket that ends between the passes leaves its winner in
  # neither (the key census), and one that ends after the images puts the
  # winner's entry in the 0x05 section too (the blob census).
  "inf_canary_ckpt_form_unlatched crate-test inf-store test:tiered_replay a_ticket_that_ends_before_the_images_keeps_its_winner_imaged (a)"
  "inf_canary_ckpt_form_unlatched crate-test inf-store test:tiered_replay a_ticket_that_ends_after_the_images_keeps_its_blob_entry_out_of_the_section its refcount is the slots that name it"
  # The same plant in the DST, on a seed of m4-recovery's spec-variant
  # class where a collision ticket ends between the two index passes and
  # the power cut comes before the key is written again: the checkpoint
  # holds the winner in neither pass, so the boot loses an acknowledged key.
  "inf_canary_ckpt_form_unlatched m4-recovery never-none --spec-variant ring-top --seed 0xC12004"
  # ADR-0093 A12: the walk holds release at its lowest latched winner
  # until it ends. Pinned at the watermark alone, a winner whose ticket
  # ends under the walk loses the hold the moment its own pin lifts.
  "inf_canary_ckpt_pin_at_watermark crate-test inf-store test:tiered_replay a_ticket_that_ends_before_the_images_keeps_its_winner_imaged the walk holds release at its lowest image"
  # ADR-0190: a reply's outcome travels beside its bytes. An error in
  # RESP3's second encoding (`!`) turns red the oracle that owns "an error
  # is `-` on the wire"; the plane rows are green under it once no site
  # reads a first byte.
  "inf_canary_resp3_blob_error crate-test inf-wire lib resp2_surface_is_byte_exact"
  # The writer leaves an error's outcome `Success`: a refused remote pair
  # reads as an applied one and the fan answers `+OK`.
  "inf_canary_reply_outcome_untagged crate-test inf-server lib reply_outcome_mset_remote_error_leg_is_the_reply"
  # The owner tags an error reply `Bytes` on the fabric: the counted fold
  # takes the leg's error for a non-count success.
  "inf_canary_fabric_error_as_bytes crate-test inf-server lib reply_outcome_dbsize_drain_error_is_the_reply"
  # ADR-0221 D3: a segment holds two of the largest frame its staging ring
  # can seal, the pool wait's bound and one block. Planted, the geometry
  # skips that row: the pair the simulator first met (4 MiB of staging beside
  # 64 KiB segments) is built, and the geometry's own oracle reads the
  # missing refusal.
  "inf_canary_log_geometry_unchecked crate-test inf-log test:geometry segment_below_the_largest_frame_is_refused expected SegmentBelowFrame"
  # ADR-0199 D1: the sync due is a coverage target. Planted, a tick over a
  # covering entry, once counted covered, owes one byte past the queue: the
  # due a flag kept, which no barrier on a quiet cell discharges.
  "inf_canary_due_outlives_coverage crate-test inf-log lib a_tick_over_a_covering_standalone_owes_nothing a due with nothing to cover outlives every barrier"
  # ADR-0199 D2.4: only coverage that reaches the target discharges it.
  # Planted, the target reads covered while any entry is unfolded, so a
  # standalone that leaves a frame in flight outside it discharges the due.
  "inf_canary_due_covered_by_any_entry crate-test inf-log lib everysec_due_survives_a_standalone_that_leaves_a_frame_in_flight B's bytes are queued outside the coverage"
  # ADR-0199 D3 at the stop: the first plant again, on the shape that holds
  # every log fdatasync from the stop's arming. The quiet cell's stranded due
  # holds its drain, and the clean-stop liveness verdict names the term.
  "inf_canary_due_outlives_coverage m2-stop-tick BarrierOwed"
  # The stop-tick shape's vacuity plants: the hold never armed, and a hold
  # lifted 1 ms after it engages, before a tick can meet a held barrier. The
  # stop's final sync is no tick and counts none.
  "inf_canary_stop_tick_unheld m2-stop-tick stop-tick-unheld"
  "inf_canary_stop_tick_short_hold m2-stop-tick stop-tick-uncovered --seed 0xC0FFEE"
  # The hand-over's units are priced (ADR-0174 A1.3): a parked death stamped
  # or an extent id seeded at the RAM unit price, a revive rename at the
  # file-operation price, a probe group the ticket rebuild scans at its
  # bytes. Planted, they charge nothing: one step runs every stage.
  "inf_canary_recover_probe_uncharged crate-test inf-server test:recover_replay_steps the_end_of_a_boot_at_size_is_handed_over_under_the_step_judge STAMPS"
  "inf_canary_recover_probe_uncharged crate-test inf-server test:recover_replay_steps the_end_of_a_boot_at_size_is_handed_over_under_the_step_judge SEEDS"
  "inf_canary_recover_probe_uncharged crate-test inf-server test:recover_replay_steps the_end_of_a_boot_at_size_is_handed_over_under_the_step_judge RENAMES"
  "inf_canary_recover_probe_uncharged crate-test inf-server test:recover_replay_steps the_end_of_a_boot_at_size_is_handed_over_under_the_step_judge GROUPS"
  # A step that parks inside the section or the frame it read adds the bytes
  # it left to its work gauge, so the gauge reads at least what the step
  # read. Planted, a park adds nothing of its unit: the gauge reads under.
  "inf_canary_recover_parked_dropped crate-test inf-server test:recover_replay_steps entry_sections_and_the_end_of_the_checkpoint_are_applied_under_the_step_judge under the step's reads"
  "inf_canary_recover_parked_dropped crate-test inf-server test:recover_replay_steps a_frame_of_rewrites_of_demoted_keys_is_replayed_under_the_step_judge under the step's reads"
  # ADR-0189 D2, D3, D5: the catalog writer and the DDL notice, one plant
  # per rule, each oracle reading the disk or the wire. The slot and the
  # word published before the META write: a requester reads its answer
  # while the writer is held inside that write.
  "inf_canary_ns_answer_before_swap crate-test inf-server test:catalog_requests an_answer_waits_for_its_own_meta_write answered before its META write returned"
  # The epoch taken at send: the second sender's swap answers first, and
  # the word decreases when the held DDL's own swap lands.
  "inf_canary_ns_epoch_at_send crate-test inf-server test:catalog_requests a_create_held_before_its_send_is_answered_after_its_own_meta the published word decreased"
  "inf_canary_ns_epoch_at_send crate-test inf-server test:catalog_requests a_drop_held_before_its_send_is_answered_after_its_own_meta the published word decreased"
  # The payload shaped before the state moves: a DDL's own META lacks its
  # change.
  "inf_canary_ns_intent_after_shape crate-test inf-server test:catalog_requests every_payload_carries_the_ddl_in_flight own META names the namespace"
  # The strip keeps a dropped namespace's index records: the written META
  # does not decode.
  "inf_canary_ns_index_record_kept crate-test inf-server test:catalog_requests an_index_on_the_dropped_namespace_leaves_meta_with_it IndexUnknownNamespace"
  # A refusal writes META: the recording file system sees it.
  "inf_canary_ns_refusal_writes_meta crate-test inf-server test:catalog_requests a_refused_request_writes_nothing the refusal touched the disk"
  # The `ns_drop_after_meta` exit forgets its notice: the next DDL meets a
  # pending one.
  "inf_canary_ns_notice_forgotten crate-test inf-server test:node_e2e a_ddl_stopped_after_its_answer_leaves_no_ddl_pending another namespace DDL is pending"
  # ADR-0148 D4: a namespace id moves only when the catalog writer accepts
  # its CREATE, by one, never past u32::MAX - 1; the wire's ids oracle reads
  # each +OK's id. The reservation committed when made: every refusal after
  # it spends the id, and the next +OK's id skips.
  "inf_canary_ns_id_spent_on_refusal crate-test inf-server test:node_e2e every_accepted_create_takes_the_last_committed_id_plus_one the id is not its successor"
  # The exhaustion check off: the spent counter issues u32::MAX, and wraps.
  "inf_canary_ns_id_wraps crate-test inf-server test:node_e2e the_last_namespace_id_is_issued_once_and_then_the_space_refuses no id follows the last issuable one"
  # ADR-0189 D6, N7: the cap counts the slot its own admission takes. The
  # verdict forgets it and (I) is off: a durable DROP at 256 tombstones,
  # none ready, is admitted and META holds a 257th.
  "inf_canary_ns_cap_unreserved crate-test inf-server test:catalog_requests a_durable_drop_at_the_cap_writes_no_257th_tombstone the cap admitted a 257th"
  # ADR-0189 D6, N14: the cap is the writer's verdict alone. The program
  # paces on the gauge word's ready count before it asks, a count the
  # writer folded before the cells published: the stale fold paces.
  "inf_canary_ns_cap_from_gauges crate-test inf-server test:node_e2e a_drop_at_the_cap_with_every_tombstone_ready_issues_no_pacing_checkpoint a pacing checkpoint beside its cleanup"
  "inf_canary_ns_cap_from_gauges m2-ns-drop-window STALE-FOLD"
  # ADR-0189 D5: the origin applies a DROP before its request, the order
  # the receipt replaces: a checkpoint the origin publishes in the wait
  # omits the namespace, and a cut before the answer loses its share.
  "inf_canary_ns_apply_before_swap crate-test inf-server test:node_e2e a_checkpoint_inside_a_durable_drop_wait_keeps_every_acked_key writes acknowledged before the drop are not served"
  "inf_canary_ns_apply_before_swap m2-ns-drop-window DROP-WINDOW-LOSS --seed 0xd0a50002"
  # ADR-0189 D3 step 5: a pending drop is not stripped from a payload, so
  # a lagging export inside the DROP's window keeps the namespace in META.
  "inf_canary_ns_pending_drop_kept m2-ns-drop-window LAGGING-EXPORT-DROP"
  # ADR-0189 D5: the rollback keeps the CREATE's notice, which posts as the
  # rollback replaces it, and the writer matches notices by id alone: the
  # CREATE's notice retires the rollback's drop, and a lagging export
  # brings the namespace back.
  "inf_canary_ns_notice_at_replacement m2-ns-drop-window LAGGING-EXPORT-ROLLBACK"
  # The same post at replacement, kind and id matching kept: the stale
  # notice is counted, and the DST's zero assertion goes red.
  "inf_canary_ns_notice_posted_at_replacement m2-ns-drop-window NOTICE-STALE"
  # ADR-0148 D4 (F9): the directory's generation is bumped `Relaxed`, or
  # before the publish's slot stores; either way a cell's pass can record
  # the new generation and read the old slot, so it never passes again and
  # the Retiring grant's receipt is never written.
  "inf_canary_grants_generation_relaxed loom inf-foundation loom_a_pass_that_sees_the_generation_sees_the_retiring F9:"
  "inf_canary_grants_generation_first loom inf-foundation loom_a_pass_that_sees_the_generation_sees_the_retiring F9:"
  # ADR-0148 D2: the writer returns a tiered grant at its CREATE's notice,
  # while every cell holds the owner: the next tiered CREATE's apply finds
  # its position held and answers an internal error.
  "inf_canary_grant_return_at_create_applied m4-ns-lifetimes REPLY:"
  # ADR-0148 D4: the reclaim accepts any receipt, so one left from an
  # earlier grant of the position returns a grant whose owners still hold
  # it on a cell: the CREATE granted it finds the position held.
  "inf_canary_receipt_id_blind m4-ns-lifetimes REPLY:"
  # ADR-0202 D1, D2, D5: a directory listing resumes one bounded batch at a
  # time, and every name present from the open to its end is returned once.
  # Planted, the std stream drops the name a full batch could not take.
  "inf_canary_listing_carry_dropped crate-test inf-log test:dir_listing a_listing_ends_its_batches_at_both_bounds returned 0 times"
  # The in-memory streams resume at their batch's first name, not its
  # greatest: the next batch returns that batch's names again.
  "inf_canary_listing_resume_rewinds crate-test inf-log test:dir_listing a_listing_ends_its_batches_at_both_bounds mem: ONCE:"
  # A stream answers More with an empty batch before its End.
  "inf_canary_listing_more_empty crate-test inf-log test:dir_listing a_listing_ends_its_batches_at_both_bounds MORE EMPTY"
  # ADR-0174 A1, ADR-0202: the start step's tier map runs under the step
  # budget, one unit at a time. Planted, it asks its budget only between
  # namespaces: a namespace's files and whole listing run in one step.
  "inf_canary_recover_map_whole crate-test inf-server test:recover_replay_steps the_start_of_a_boot_at_size_is_mapped_under_the_step_judge JUDGE"
  # ADR-0202 D3: a listed name the stream returns again after its removal
  # is that earlier removal. Planted, the second removal refuses the boot.
  "inf_canary_recover_listing_repeat_refused crate-test inf-server test:recover_replay_steps the_start_of_a_boot_takes_a_repeated_name_as_its_earlier_removal REPEAT: the boot refused"
  # The same rule in m4-tiered's listing-repeat class (ADR-0202 D5): the
  # post-drop reboot's sweep reads its dropped namespace past one batch over
  # the disk's repeat mode, and planted, a repeated name refuses that reboot.
  "inf_canary_recover_listing_repeat_refused m4-tiered post-drop-reboot-failed --listing-repeats"
  # A premise plant in the simulated disk: a call that served a repeat moves
  # its key past one name it never returns, so a repeat takes a fresh name's
  # place. The leg's residue oracle and the repeat-mode test see the name.
  "inf_canary_listing_repeat_skips m4-tiered survived --listing-repeats"
  "inf_canary_listing_repeat_skips crate-test inf-log test:dir_listing the_repeat_mode_returns_removed_names_again_and_moves_no_key ONCE: untouched"
  # A vacuity plant: the leg writes no residue, so every sweep fits one batch
  # and the draw's engagement check must read it unengaged.
  "inf_canary_listing_residue_unscaled m4-tiered listing-repeats-unengaged --listing-repeats"
  # ADR-0202 D3: a boot consumer of a listing counts a `Removed` only, never
  # a `Gone`, a repeated name's earlier removal. Planted, the live map counts
  # a `Gone`: the boot's dead-life count reads above the files it removed.
  "inf_canary_recover_map_gone_counted crate-test inf-server test:recover_replay_steps the_start_of_a_boot_takes_a_repeated_name_as_its_earlier_removal REPEAT: REMOVED"
  # Planted, the dropped namespace's sweep counts a `Gone`: its swept count
  # reads above the names its directory held.
  "inf_canary_recover_sweep_gone_counted crate-test inf-server test:recover_replay_steps the_start_of_a_boot_takes_a_repeated_name_as_its_earlier_removal REPEAT: SWEPT"
  # ADR-0148 D3: a drop returns its position and publishes its receipt at
  # once, the owner parked aside with its handles open: the successor the
  # returned grant admits is flushed beside the dropped owner's files, so a
  # 65th directory holds open files under one shard.
  "inf_canary_grant_return_at_drop m4-ns-lifetimes LIFETIMES:"
  # ADR-0148 D3: the terminal step ignores every hold on the owner, a
  # directory sync's among them: its position is granted again with that sync
  # owed, and the attach refuses it before a 65th directory is open.
  "inf_canary_lifetime_holds_ignored m4-ns-lifetimes attach-over-a-sync"
  # ADR-0148 D3: a dropped namespace's owner closes its handles at the drop,
  # whatever the cold reads queued on its files: a read held at the device
  # across the DROP is then submitted on a closed descriptor.
  "inf_canary_drop_closes_handles m4-ns-lifetimes CUSTODY:"
  "inf_canary_drop_closes_handles m4-tiered CUSTODY:"
  # ADR-0003 A1.7 — the wake bridge's lane, one plant per load-bearing
  # ordering and per protocol rule, each red on the Loom model that holds
  # it (`Causality` is Loom's report on a tomb: a free not ordered after an
  # access, or an access after a free).
  # A foreign drop decrements in one read-modify-write and sets Q in a
  # second: the owner's reuse lands between them.
  "inf_canary_wake_drop_notify_split loom inf-foundation loom_a_foreign_last_drop_never_races_the_owners_reuse Causality"
  # The push's compare-and-swap is Relaxed: a take reads a stale link.
  "inf_canary_wake_push_relaxed loom inf-foundation loom_pushes_and_drains_lose_no_bridge drained-once"
  # The drain clears Q before it reads the link: a push between them
  # rewrites it.
  "inf_canary_wake_clear_before_link loom inf-foundation loom_pushes_and_drains_lose_no_bridge drained-once"
  # Neither the foreign lane nor a close compares its count with
  # LANE_COUNT_MAX: the count wraps, and the child exits instead of aborting.
  "inf_canary_wake_count_unbounded crate-test inf-foundation lib a_foreign_lane_clone_at_the_bound_aborts not by SIGABRT"
  # A foreign call adds to waker_foreign_ops after its push: the
  # executor's drop can free the stack first.
  "inf_canary_wake_count_after_push loom inf-foundation loom_the_executors_drop_never_races_a_foreign_call Causality"
  # A foreign wake sets W and not Q, so it pushes nothing: the wake is lost.
  "inf_canary_wake_without_queue loom inf-foundation loom_two_foreign_wakes_against_a_drain_are_delivered_once delivered-at-least-once"
  # The foreign swap of the lane word is Relaxed: a drop that pushes
  # nothing is not ordered before the last drop's free.
  "inf_canary_wake_lane_relaxed loom inf-foundation loom_a_closed_headers_last_drops_free_it_once Causality"
  # The drain's take is Relaxed: it reads a stale link.
  "inf_canary_wake_take_relaxed loom inf-foundation loom_pushes_and_drains_lose_no_bridge drained-once"
  # The drain's clear is Relaxed: a last drop that found Q set is not
  # ordered before the owner's reuse.
  "inf_canary_wake_clear_relaxed loom inf-foundation loom_a_foreign_last_drop_never_races_the_owners_reuse Causality"
  # A close's swap is Relaxed: the owner part's drop is not ordered before
  # another thread's free.
  "inf_canary_wake_close_relaxed loom inf-foundation loom_a_closed_headers_last_drops_free_it_once Causality"
  # The release of a stack count is Relaxed: the stack's freer does not
  # follow the other count's release.
  "inf_canary_wake_retain_relaxed loom inf-foundation loom_the_executors_drop_never_races_a_foreign_call Causality"
  # A closed header's last drop frees it with Q set: the last take then
  # reaches the freed bridge.
  "inf_canary_closed_free_ignores_queue loom inf-foundation loom_the_executors_drop_never_races_a_foreign_call Causality"
  # A tiered table's seal marks: the stride planted at one commit page, so
  # a ring past the cap's reach fills the marks and the back mark takes
  # later starts, which the stride test reads as a crossing at its widest
  # window.
  "inf_canary_seal_mark_stride_one crate-test inf-store lib the_stride_keeps_the_seal_marks_under_their_cap_at_every_window stride-short"
  # The first plant at a tiered table's marks' cap edges, at the unit tier:
  # no leg fills them (the stride keeps the seal marks at half their cap,
  # the window's arithmetic the hole marks at two of three). One short, the
  # 8,192nd seal mark merges into the back and the third planted hole is
  # refused, each read by its edge test's own token.
  "inf_canary_cap_minus_one crate-test inf-store lib the_seal_marks_cap_admits_its_last_mark_and_merges_the_next seal-marks-edge-short"
  "inf_canary_cap_minus_one crate-test inf-store lib the_hole_marks_cap_admits_three_and_refuses_a_fourth hole-marks-edge-short"
  # The same stride plant at the pressure storm's wide ring, whose engagement
  # is the stride above one commit page: planted at one page, the leg's stride
  # clause is VACUOUS by its own name.
  "inf_canary_seal_mark_stride_one m4-pressure pressure-stride-unengaged --pressure-leg wide-ring"
  # The executor's lanes (ADR-0003 A1): each plant breaks one rule of the wake header, and
  # the test that holds the rule goes red at its own assertion.
  # The lane compare answers the owner part on every thread: a foreign wake counts nothing.
  "inf_canary_waker_owner_unchecked crate-test inf-runtime test:waker_threads a_wake_from_another_thread_takes_the_foreign_lane one foreign wake, counted"
  # Reuse reads `o` and not the lane word: a slot whose header a foreign clone names is freed.
  "inf_canary_wake_reuse_owner_count_only crate-test inf-runtime test:waker_threads a_foreign_clone_keeps_a_finished_tasks_header a foreign clone keeps the finished task's header"
  # A completing first poll frees its slot with a wake queued: the next task is polled twice.
  "inf_canary_ready_ignores_queued crate-test inf-runtime test:waker_threads a_foreign_wake_queued_for_a_finished_task_never_polls_the_next the next task was polled once"
  # The swap that leaves a closed header unnamed and unqueued frees nothing.
  "inf_canary_closed_header_kept crate-test inf-runtime test:waker_close an_executor_dropped_before_its_threads_last_wakers_frees_each_at_its_drop the array, freed whole"
  "inf_canary_closed_header_kept crate-test inf-runtime test:waker_close executors_created_and_dropped_keep_nothing allocated less freed over both threads"
  # The owner lane's half of the count's bound: an owner clone at the bound does not abort.
  "inf_canary_wake_count_unbounded crate-test inf-runtime lib an_owner_lane_clone_at_the_bound_aborts not by SIGABRT"
  # An owner-lane drop settles a Finished, undecided header: inside the future's own drop.
  "inf_canary_settle_on_dead crate-test inf-runtime test:waker_threads a_future_that_keeps_its_own_waker_clone_is_freed_once linked no reclaim"
  # An owner-lane drop of a Retired header's last waker does not settle it.
  "inf_canary_settle_held_skipped crate-test inf-runtime test:waker_threads a_waker_dropped_during_another_tasks_poll_frees_the_first_held_header reclaimed"
  # ADR-0003 A1.2.7: every park a cell loop issues carries a timeout of at most its ceiling;
  # planted, a park with no timer armed passes none and waits without limit.
  "inf_canary_park_without_ceiling crate-test inf-runtime test:reactor an_idle_park_carries_its_ceiling at most its ceiling"
  # Every waker operation takes the foreign lane: the simulator's wiring check reads the count
  # above 0, and the binary at two cells, where cells are threads, reads it on its cells.
  "inf_canary_waker_foreign_lane_always m0-smoke waker-foreign-ops"
  "inf_canary_waker_foreign_lane_always crate-test infinityd test:waker_cells no_waker_takes_the_foreign_lane_at_two_cells waker_foreign_ops above 0"
  # ADR-0173 D1, D4: the cross-cell JSON.MGET gather admits every leg
  # without charging its account. The gather oracle serves the split
  # fixture at L - 1, where only the whole crosses; m3-document's model
  # refuses its repeated audit, which the planted gather serves.
  "inf_canary_json_gather_unaccounted crate-test inf-server test:node_e2e every_split_json_row_is_charged_whole_in_a_numbered_database reply mismatch"
  "inf_canary_json_gather_unaccounted m3-document REPLY"
  # ADR-0192 D3: the publish fan's legs are general sends that wait for a
  # credit, as if none were kept for the fan; each owner's pump waits for a
  # credit only the other owner's replies return, and the liveness detector
  # reads the stall.
  "inf_canary_fan_draws_general m1-pub-cross STALL"
  # ADR-0192 D2: a general send may take the fan's last credit; a leg then
  # finds none and is counted before it waits, and the run's end reads the
  # count on every cell.
  "inf_canary_reserve_unguarded m1-pub-cross RESERVE"
  # The thief leg's premise: a thief of two writers with a tenth of its
  # window mutable seals late and holds a backlog below its slice inside the
  # wait bound's window, so the leg's premise clause reads it vacuous (a
  # vacuity plant, read in the simulator alone).
  "inf_canary_thief_premise_short m4-tier-budget thief-premise-short --tier-leg two-1mb-thief"
  # The spend's queued term reads the driver's own queue, which every entry
  # drains, in place of the cell loop's, where a grant waits one step: the
  # equality breaks at the first step a grant waits, and no step finds a
  # tier op queued (a vacuity plant, read in the simulator alone).
  "inf_canary_tier_spend_driver_queue m4-tier-budget TIER-SPEND --tier-leg two-1mb-thief"
  "inf_canary_tier_spend_driver_queue m4-tier-budget tier-spend-unqueued --tier-leg two-1mb-thief"
  # ADR-0181 R4: a cold-read host mints each identity pair once and never returns one; planted,
  # a cancelled request's pair returns to the issuer, so the next request repeats its ids.
  "inf_canary_cold_identity_recycled crate-test inf-runtime lib every_identity_the_issuer_mints_is_fresh_and_typed_by_parity an id repeats"
  # ADR-0181 R2: a turn's cold delivery runs before either executor pass; planted, it runs at
  # parse_execute's head, so with remote_first_execute a woken task polls first.
  "inf_canary_cold_delivery_after_execute crate-test inf-runtime test:reactor a_turns_cold_delivery_precedes_a_woken_tasks_poll_in_both_modes polled before the turn's delivery"
  # ADR-0181 R2: a parked loop never holds ready cold delivery; planted, the park veto ignores
  # it, so an idle loop parks with a ready window.
  "inf_canary_cold_park_without_delivery crate-test inf-runtime test:reactor a_ready_cold_window_keeps_the_loop_from_parking parked with ready delivery"
  # The same plant on the shipped plane over the sim driver: the server's
  # before_park asks the same function, so at spin_iters 0 a cell whose turn
  # left cold-read members to visit begins an iteration parked.
  "inf_canary_cold_park_without_delivery crate-test inf-sim lib a_cell_with_cold_members_to_visit_begins_no_iteration_parked began parked while the step before it left cold-read members"
  # ADR-0181 R1: one host turn visits at most 64 cold-read members, one allowance a turn shared
  # by every delivery call. Planted, each receipt renews the allowance; an orphaned member
  # spends no unit; coldstorm begins a turn at each pump. m4-cold's dense and cancel-all legs
  # count each round's visits independently of the host.
  "inf_canary_cold_delivery_budget_per_cqe m4-cold cold-delivery-work-over --cold-leg dense"
  "inf_canary_cold_cancel_uncharged m4-cold cold-delivery-work-over --cold-leg cancel-all"
  "inf_canary_cold_turn_budget_per_pump m4-cold cold-delivery-work-over --cold-leg dense"
  # ADR-0181 R2 (A1.1): every lend of a native iteration, at any step, shares one turn, built at
  # its first lend. Planted, every lend builds the turn, so one iteration visits more than 64.
  "inf_canary_cold_turn_per_lend crate-test inf-runtime test:reactor every_lend_of_an_iteration_shares_one_turn share one turn"
  # ADR-0181 R2 (A1.1): a native iteration in which no step lends builds no turn. Planted, the
  # loop builds one as each iteration begins: the loop's stamp moves with no lend, and on the
  # shipped plane over the sim driver it moves after a burst's last member is visited.
  "inf_canary_cold_turn_eager crate-test inf-runtime test:reactor an_iteration_that_lends_nothing_builds_no_turn lent nothing built a turn"
  "inf_canary_cold_turn_eager crate-test inf-sim lib a_cell_with_cold_members_to_visit_begins_no_iteration_parked built a cold turn after the burst's last member"
  # ADR-0181 R1: a turn visits 64 cold-read members, so m4-tiered's phase 7e answers a burst of
  # ready members within ⌈members / 64⌉ + 2 steps of its receipt. Planted, a turn visits 8, and
  # each of the scenario's four smoke forms answers late.
  "inf_canary_cold_turn_of_eight m4-tiered cold-burst-late"
  "inf_canary_cold_turn_of_eight m4-tiered cold-burst-late --plant tier-read-eio"
  "inf_canary_cold_turn_of_eight m4-tiered cold-burst-late --replay-above-window"
  "inf_canary_cold_turn_of_eight m4-tiered cold-burst-late --listing-repeats"
  # m4-tiered's phase 7e delivers a cold burst in rounds: a reader that reads again after its
  # resume (its candidate held another key's record) is judged against the next round's receipt,
  # and a reader still waiting at the third round's bound is a stuck client. Planted, the phase
  # allows no round after the first, and the regression seed's re-reader stalls at the cap.
  "inf_canary_cold_burst_one_round m4-tiered cold-burst-round-cap --seed 0x51ee0630"
  # A held read shows that some reader reads again, not that each one left does, so phase 7e
  # releases no round while the owner's cold host has a member left to visit. Planted, a turn that
  # no new receipt precedes leaves the host's last ready member unvisited, and at the regression
  # seed the round's re-read is held while that member waits.
  "inf_canary_cold_ready_left_to_receipt m4-tiered cold-burst-unvisited --seed 0x51ee0630"
  # Past a round's bound phase 7e judges the host's pending count at every step to the next
  # release: the count the wait begins with and each step's own. Planted, the host's last ready
  # member waits until the 15th delivery turn after its receipt's own, so it is visited on the
  # shortest wait's last step; or until the 7th, the wait's first step.
  "inf_canary_cold_ready_left_fifteen_turns m4-tiered cold-burst-unvisited --seed 0x51ee0630"
  "inf_canary_cold_ready_left_seven_turns m4-tiered cold-burst-unvisited --seed 0x51ee0630"
  # m4-tiered's SCAN batching oracle judges a page that put 16 tier reads or more at its cell's
  # device once the cell held the whole command, no other reader's among them, and is red when
  # every driver entry that took a read took one. Phase 6e gives it such a page on each cell at
  # every seed. Planted, a page awaits each cold key before it names the next, and those are red.
  "inf_canary_scan_chunk_of_one m4-tiered scan-one-read-an-entry"
)
# The rows above keep the order they were added in and take no new row:
# `historical_rows` counts them, and falls only as one is deleted. The rows
# below are ordered by cfg name (byte order, a cfg's rows together), and a
# new row joins them in its cfg's place, so two changes that each add a row
# touch different lines and merge without a conflict.
historical_rows=293
ordered_rows=(
  # An accept that ends speaks for the arm that names it alone. Planted, a closed listener's clears
  # the arm of the next listener on its number, whose own accept is then in flight unnamed.
  "inf_canary_accept_end_clears_any_arm crate-test inf-runtime/uring test:driver_conformance a_closed_listeners_accept_leaves_the_next_listeners_alone unnamed-operation"
  # Two merged ack points keep the older `everysec` mark: the later point stands for both
  # frames' records (ADR-0263 D3). Planted, it keeps its own, as it keeps its own seq, and the
  # cell shows an age under that of a write a power cut can take.
  "inf_canary_ack_merge_keeps_later crate-test inf-server lib a_merged_point_keeps_the_oldest_mark_it_stands_for everysec-mark-lost"
  # A first poll's compare is the watermark gate's proof of coverage: Ready only when the
  # watermark is at or above the wait's LSN (ADR-0177 D5). Planted, the compare answers covered
  # for any LSN, and a wait above the watermark is Ready at its first poll.
  "inf_canary_ack_wait_covered_early crate-test inf-runtime test:watermark_gate the_gate_wakes_exactly_the_models_covered_waits_in_lsn_order above the watermark"
  # A queued watermark wait's drop removes its entry from the gate's heap at its node's position
  # (ADR-0177 D5). Planted, the drop skips the removal and releases the node, so after the
  # queued drops the heap holds more entries than the model's queued waits, the pool as many nodes.
  "inf_canary_ack_wait_drop_keeps_entry crate-test inf-runtime test:watermark_gate every_drop_leaves_the_heap_and_the_pool_at_once the heap's and the pool's counts"
  # The same plant where the product drops a queued wait, in its executor's drop: three writers
  # parked, closed by a FIN and a reset, then the node dropped as the cut drops it. Planted, no
  # removal runs, and the gate's view reads 3 queued where 0.
  "inf_canary_ack_wait_drop_keeps_entry crate-test inf-sim lib a_task_its_executor_drops_with_its_wait_queued_leaves_the_heap waits-left-at-the-cut"
  # The heap's hook stores each placed entry's position in its node, so a queued drop removes
  # its own entry (ADR-0177 D5). Planted, the store is skipped, and a drop removes the entry at
  # a position that names another.
  "inf_canary_ack_wait_no_position crate-test inf-runtime test:watermark_gate every_drop_leaves_the_heap_and_the_pool_at_once a queued node's position names its entry"
  # A pushed watermark entry sifts to its place by LSN, so the heap's minimum is the least
  # queued LSN (ADR-0177 D5). Planted, every entry orders as one and none moves: in falling
  # order an advance leaves a covered wait under a higher minimum.
  "inf_canary_ack_wait_no_sift crate-test inf-runtime test:watermark_gate the_gate_wakes_exactly_the_models_covered_waits_in_lsn_order woke other than the model"
  # A sync's batch draws on the turn's wake count, which the LOG step alone refills, so several
  # syncs reaped in one turn wake at most the budget between two LOG steps (ADR-0177 A2.2).
  # Planted, each sync's batch takes a full budget, and two covering completions in one turn
  # leave 3 waits queued where 5.
  "inf_canary_ack_wakes_allowance_ignored crate-test inf-sim lib several_covering_syncs_in_one_turn_wake_at_most_the_budget wakes-past-the-budget"
  # The LOG step wakes the next batch of a sync's covered acks, so a storm's waits past the
  # first batch leave a turn apart and an owing cell never parks (ADR-0177 A2.2). Planted, the
  # LOG step wakes none: the waits after R read off the schedule, and R + 1 parks while owing.
  # One row a witness, both in the bound row's one message.
  "inf_canary_ack_wakes_log_batch_skipped crate-test inf-sim lib acks_past_the_budget_follow_the_loops_schedule_and_an_owing_cell_never_parks wakes-schedule"
  "inf_canary_ack_wakes_log_batch_skipped crate-test inf-sim lib acks_past_the_budget_follow_the_loops_schedule_and_an_owing_cell_never_parks parked-owing"
  # A reservation's chunks are the ones its pools lack, and a close keeps the one the next write
  # needs (ADR-0139 D5's release): over one-entry writes every chunk taken is one the trees hold.
  # Planted, each acquire takes a chunk before its owned-free check and the close returns it.
  "inf_canary_acquire_takes_fresh crate-test inf-store test:index_prospect one_entry_writes_take_a_chunk_only_as_the_tree_grows a bracket freed what it took"
  # ADR-0229 D7: the count's test runs before each frame in every parsing state. Planted, an
  # active slot's parse runs none, and the 1,025th entry meets the full queue.
  "inf_canary_active_parse_unadmitted crate-test inf-server lib a_pipeline_past_the_count_stops_there_and_resumes_in_order conn-queue-full-past-admit"
  # ADR-0266 D2: new bytes are let in up to 95 % of the budget until copies have files of their own.
  # Planted, the rewrite room is taken off that line now, and fewer new keys fit than before.
  "inf_canary_adds_line_lowered crate-test inf-store test:tiered_disk_rooms no_fewer_new_keys_are_let_in_than_by_one_line FEWER NEW KEYS"
  # A rename's move admit sits after every resolve and early return (ADR-0223 D5, I8): a rename
  # that returns before its write makes none. Planted, the admit is made first, and the counter
  # of admits sees it.
  "inf_canary_admit_before_resolve crate-test inf-store test:index_prospect a_rename_that_returns_before_its_write_makes_no_admit no admit before"
  # An admit is one word, encoded in one place and decoded in another, so each kind reads back
  # as itself. Planted, a moveless admit's high half is written 0: it reads back as a move whose
  # source is slot 0.
  "inf_canary_admit_moveless_word crate-test inf-store lib every_admit_kind_reads_back_from_its_word reads back as the kind it was made from"
  # After publication the commit-half's tree ops draw what the admit reserved and call no
  # allocator (ADR-0139 D5, I4). Planted, the admit reserves nothing: a fresh tree's draws grow
  # its pools inside the window, and the per-thread counter sees them.
  "inf_canary_admit_reserves_nothing crate-test inf-store test:index_admit_alloc after_publication_the_trees_allocate_nothing the commit-half called the allocator"
  # The admit's seeded claim judges a cost the settle adds (ADR-0227 F17). Planted, an out-of-line
  # multiply chain between two fences runs in every settle and counts itself: one indexed write
  # settles one admit, so the tally reads it.
  "inf_canary_admit_tax crate-test inf-store test:index_admit_alloc an_indexed_write_settles_its_admit_untaxed the planted admit tax ran in the settle"
  # A walk counts the store's holders with the walking index, on one meter and the caps' sums
  # (ADR-0223 D15). Planted, the walking index is measured alone, and the second build converges:
  # the schedule's store then holds a document its converged indexes cannot hold together.
  "inf_canary_alias_members_share_walk crate-test inf-store test:index_maint_meter an_alias_member_measures_on_its_own_meter an alias member's diff walk shared the key's meter"
  # m45-ambient's own nine. A refusal whose strike is credited to no span has no cause; an answered
  # write taken as never sent is not what a boot reads; an arm's seed drawn from a count of the
  # process makes a seed's second run another run; and a storm with nothing armed is right in every
  # reply and tree, which only the shard's counts of strikes see, a stopping point's among them.
  # One cell applies the `CREATE` or the `REBUILD` that another refused, by the plane's entries for a
  # test host; a refused write is answered as an applied one; and a trip is read one step early, so
  # the index it stopped has a cause in the round and none in its own step. A strike credited to two
  # effects is the unit test's: a sound engine never asks one twice.
  "inf_canary_ambient_blames_nothing m45-ambient amb-line: --sweep 8 --seed 0xD5EE0000"
  "inf_canary_ambient_cause_outlives m45-ambient amb-cause: --sweep 8 --seed 0xD5EE0000"
  "inf_canary_ambient_forgets_ack m45-ambient amb-kept: --sweep 16 --seed 0xD5EE0000"
  "inf_canary_ambient_refusal_reads_ok m45-ambient amb-line: --sweep 8 --seed 0xD5EE0000"
  "inf_canary_ambient_refused_applies m45-ambient amb-catalog: --sweep 8 --seed 0xD5EE0000"
  "inf_canary_ambient_refused_rebuilds m45-ambient amb-catalog: --sweep 16 --seed 0xD5EE0000"
  "inf_canary_ambient_reseeds m45-ambient determinism: --sweep 8 --seed 0xD5EE0000"
  "inf_canary_ambient_spends_nothing crate-test inf-sim/dst lib a_strike_is_the_cause_of_one_effect a second refusal by one strike"
  "inf_canary_ambient_vacuous m45-ambient amb-struck-idx_reserve_refuse --sweep 100 --seed 0xD5EE0000"
  "inf_canary_ambient_vacuous m45-ambient amb-struck-catalog_cut_after_swap --sweep 100 --seed 0xD5EE0000"
  # A cell's wall anchor is the Unix time of its clock's origin, whatever the setup spends
  # between the two reads (ADR-0111 D2). Planted, the wait is not counted.
  "inf_canary_anchor_wait_uncounted crate-test infinityd bin a_wait_between_the_clock_and_its_anchor_moves_no_wall_time a cell's wall time is Unix time"
  # A connection holds its subscriptions' sets from its first name (ADR-0248 D8), and an
  # apply's context holds none. Planted, that context is built with its sets.
  "inf_canary_apply_subscriptions_kept crate-test inf-server lib an_apply_s_context_holds_no_box an apply's context holds a box"
  # An op's arguments are a view of its frame: every length is read before the view exists.
  "inf_canary_args_unchecked_tail crate-test inf-fabric lib a_frame_cut_in_any_argument_is_refused args cut at"
  # A SET with NX or XX stays on its pump while its cold record is read (ADR-0278 D9). Planted, it leaves
  # for a lane as a plain one does.
  "inf_canary_asking_set_leaves crate-test inf-sim lib a_set_with_a_condition_stays_on_its_pump condition-left-its-pump"
  # A call on an index state its edge does not leave asserts in a debug build and is counted in a
  # release one, which the simulator is: every cell's count and cell 0's `INFO` line read 0.
  # Planted, each attach table's first install makes one such call: both read 1.
  "inf_canary_attach_defect_once m45-backfill attach-defects:1"
  "inf_canary_attach_defect_once m45-backfill idx_attach_defects:1"
  # An attach syncs the three directories its files rest on (ADR-0261 D4). Planted, `cold/` alone:
  # a cut takes `ns-N`, and an acknowledged value with it.
  "inf_canary_attach_names_unsynced crate-test inf-sim/dst lib boot_order::attach::a_new_namespaces_first_extent_outlives_a_cut_of_the_unsynced_names acknowledged: true"
  "inf_canary_backfill_one_index crate-test inf-store test:index_maint_meter a_later_index_that_passes_the_ceiling_parks_its_own_build the walking index measured alone"
  "inf_canary_backfill_one_index crate-test inf-store test:index_maint_meter a_later_index_that_passes_the_entry_cap_parks_its_own_build the walking index measured alone"
  "inf_canary_backfill_one_index crate-test inf-store test:index_maint_schedule a_schedule_keeps_every_index_state_judged passes its converged indexes together"
  "inf_canary_backfill_one_index crate-test inf-store test:index_maint_meter a_key_the_indexes_measured_together_is_deleted the later index's DEL"
  # ADR-0236 A2.2: attempts in a row that gave nothing wait twice as long each. Planted, each waits
  # as the first, so a full device takes an image every two seconds.
  "inf_canary_barren_wait_stands crate-test inf-server lib attempts_that_give_nothing_wait_twice_as_long_each EARLY: a barren pause of 4 s"
  # A barrier hold keeps every barrier on the files it names: a standalone sync, a write's
  # linked sync and a write-through write, each whole until the hold lifts. Planted,
  # hold_barriers keeps standalone syncs alone, and the frame barriers complete while held.
  "inf_canary_barrier_hold_standalone_only crate-test inf-sim test:disk a_barrier_hold_keeps_every_barrier_until_it_lifts barrier-completed-while-held"
  # A table command's form and its refusals (ADR-0143 A2.2), judged by P1 against a literal
  # model. Each witness names every shape and cell that differs, so another red is no catch.
  # Planted, the INTERNAL fence is judged after the form: a client that asks an INTERNAL row
  # with no base reads the row's own error, so it learns that the row exists.
  "inf_canary_base_fence_after_form crate-test inf-wire lib resolve_answers_as_the_model_over_every_shape_origin_argc_and_word P1 differs at [Subs/Fenced]:"
  # Planted, a name is compared with bit 5 of every byte cleared: 0x0D names a `-`.
  "inf_canary_base_fold_bit5 crate-test inf-wire lib resolve_answers_as_the_model_over_every_shape_origin_argc_and_word P1 differs at [Subs/NamesNone SubsOrOther/NamesNone]:"
  # Planted, a word is compared without its last byte, at the name's length.
  "inf_canary_base_last_byte_ignored crate-test inf-wire lib resolve_answers_as_the_model_over_every_shape_origin_argc_and_word P1 differs at [Subs/NamesNone SubsOrOther/NamesNone]:"
  # Planted, a sub-row that refuses the argc gives its base: a bare `EXPLAIN` is a statement.
  "inf_canary_base_on_sub_arity crate-test inf-wire lib resolve_answers_as_the_model_over_every_shape_origin_argc_and_word P1 differs at [SubsOrOther/Named]:"
  # Planted, a row with a base for any other word refuses a word that names no sub-row.
  "inf_canary_base_other_refused crate-test inf-wire lib resolve_answers_as_the_model_over_every_shape_origin_argc_and_word P1 differs at [SubsOrOther/NamesNone]:"
  # Planted, a longer word is compared over the name's length alone, so it names the sub-row.
  "inf_canary_base_prefix_names crate-test inf-wire lib resolve_answers_as_the_model_over_every_shape_origin_argc_and_word P1 differs at [Subs/NamesNone SubsOrOther/NamesNone]:"
  # A begin inside an open index bracket is refused `NoBracket` at the cell's guard, and the open
  # bracket commits untouched (ADR-0139 A1.1). Planted, the guard admits the begin, which wipes the
  # open bracket's scratch.
  "inf_canary_begin_wipes_open crate-test inf-store test:index_prospect a_begin_inside_an_open_bracket_is_refused_and_the_open_one_commits answers NoBracket"
  # The shipped command table holds `INF.QL`, which `inf-bench fork-cost`'s liveness leg sends
  # from the wire (ADR-0143 A1.5). Planted, the table is built without it: no command reaches
  # the table lane, and the liveness leg reads the candidate VACUOUS; its control, the plain
  # node, reads LIVE.
  "inf_canary_bench_fixture_dropped binary fork-cost FORK-COST-VACUOUS --liveness-only --unsafe-env --cells 2"
  # One origin has 128 of the blob writes it sees in flight toward one owner (ADR-0255 D3).
  # Planted, the list asks for no place among them: 1,100 writers take every general credit, and
  # the victim waits at its origin.
  "inf_canary_blob_list_uncounted m4-extent-window peer-victim-held --window-leg peer-credits"
  "inf_canary_blob_list_uncounted crate-test inf-server lib blob_writes_hold_their_count_and_their_share left: Ok(())"
  # While a blob write waits, the pair's other frames keep to one of its two shares (ADR-0255 D3).
  # Planted, they fill both, and a 2 MiB write finds no room between frames of 1 MiB.
  "inf_canary_blob_share_taken crate-test inf-server lib a_blob_write_waits_for_one_reply_of_each_frame_ahead blob-share-taken"
  # A boot's last barrier alone covers a byte, and it covers the end of what the replay applied
  # (ADR-0243 D2, D6). Planted, it covers the append cursor, so a cut that took the resumed
  # segment's first frame alone reads as a loss of covered bytes and the boot refuses.
  "inf_canary_boot_floor_at_cursor crate-test inf-sim lib a_cut_of_a_lifes_first_frame_is_no_refusal BOOT REFUSED after a cut"
  # Planted, every boot entry covers that end, so a frame sealed behind the first directory's
  # fold attests a segment whose sync is still out: the third boot leaves it unsynced, and a cut
  # that takes it leaves a frame that swears to it, which the boot refuses.
  "inf_canary_boot_floor_at_first_fold crate-test inf-sim lib a_frame_sealed_inside_the_boots_barriers_attests_nothing BOOT REFUSED after a cut"
  # ADR-0148 D4: every payload of the reservation is reserved fallibly.
  # Planted, the receipts are made by an infallible `collect`, and the child
  # whose receipts' allocation is refused dies by SIGABRT.
  "inf_canary_boot_payload_infallible crate-test inf-server test:tier_boot_reservation boot_reservation_refusals_are_typed CHILD_SIGNALED:"
  # ADR-0148 D4: no cell is built after a refused boot reservation. Planted,
  # the assembly reserves again and builds the node regardless.
  "inf_canary_boot_reservation_ignored crate-test inf-server test:tier_boot_reservation boot_reservation_refusals_are_typed CELL_BUILT_AFTER_REFUSAL:"
  # A boot syncs every replayed segment no stamp attests before it acknowledges (ADR-0243 D6).
  # Planted, the segment with data that is newest alone: the sealed one's tail is a cut's.
  "inf_canary_boot_run_newest_only crate-test inf-sim lib both_segments_of_an_unfolded_seal_are_durable_before_an_acknowledgment ACKNOWLEDGED OVER A LOSS"
  # Planted, the segment the log resumes in alone, which after a kill is the empty next one.
  "inf_canary_boot_run_skipped crate-test inf-sim lib a_killed_lifes_segment_is_durable_before_an_acknowledgment_over_it ACKNOWLEDGED OVER A LOSS"
  # Planted, a segment past the boot's two entries is dropped with no sync.
  "inf_canary_boot_run_third_dropped crate-test inf-sim lib a_third_unattested_segment_is_durable_before_an_acknowledgment late is gone"
  # A removal borrows at most once (ADR-0139 D5): the rightmost split leaves the last leaf short,
  # and it heals an entry a removal. Planted, the leaf borrows until it is back at its minimum.
  "inf_canary_borrow_loops crate-test inf-store lib the_leaf_a_removal_empties_borrows_or_merges one borrow"
  # The turn takes the closed, then the kept, then the lowest id. Planted, the id alone.
  "inf_canary_build_turn_by_id crate-test inf-store test:index_maint_meter the_turn_takes_the_kept_before_a_lower_id a kept or closed one waited behind a lower id"
  # A store's indexes are measured in one order: the holders, then the building index on
  # what they left (ADR-0223 D15). Planted, the building index first: its share is the
  # holders', and a state they hold is refused.
  "inf_canary_building_measured_first crate-test inf-store test:index_maint_meter a_later_index_is_measured_last_and_stops_alone the later build's stop was its"
  # A state's meter is one across its indexes: the building index goes on from what the
  # converged left (ADR-0223 D15). Planted, its share starts anew, so a state spends 2 × B.
  "inf_canary_building_meter_restarts crate-test inf-store test:index_maint_meter a_state_past_the_building_index_parks_it_and_the_holder_keeps_it 2 × B spent on one state"
  # Step 1 measures every key's holders, then the building index on what each key's meter
  # left (ADR-0223 D15). Planted, one pass: a key's build entries precede the next key's
  # holders, which pass the entry cap, and a DEL the holders hold together is refused.
  "inf_canary_building_one_pass crate-test inf-store test:index_maint_meter a_two_key_del_measures_the_holders_first DEL of two keys refused"
  "inf_canary_building_one_pass crate-test inf-store test:index_maint_meter a_two_key_mset_measures_the_holders_first MSET of two keys refused"
  # The building index's shortage of memory, ids or scratch is its own stop: noted, never
  # the command's refusal (ADR-0223 D5, D17). Planted, it refuses the write.
  "inf_canary_building_shortage_refuses crate-test inf-store test:index_maint_meter a_building_index_s_shortage_refuses_no_write the write refused for a building index's shortage"
  # Its share of the commit half's scratch is reserved apart at step 1 (ADR-0223 D10).
  # Planted, that share refused refuses the write.
  "inf_canary_building_shortage_refuses crate-test inf-store test:index_maint_meter a_building_index_s_refused_new_side_is_noted the write refused for a building index's shortage"
  # The schedule property arms the build's point for one JSON.SET: where it fires, the write
  # stands and the build parks for its shortage. Planted, the property sees the refusal.
  "inf_canary_building_shortage_refuses crate-test inf-store test:index_maint_schedule a_schedule_keeps_every_index_state_judged the write refused for the build's scratch"
  # Planted under strikes at random, a write is refused by a point of the build's alone.
  "inf_canary_building_shortage_refuses m45-ambient amb-line: --sweep 96 --seed 0xD5EE0000"
  # The building index's stop at step 1 is its own: noted, and parked where a key changed
  # (ADR-0223 D17). Planted, it sweeps the participating set, and the holder is vetoed.
  "inf_canary_building_stop_is_the_set crate-test inf-store test:index_maint_meter a_later_index_is_measured_last_and_stops_alone holder vetoed by a building index's stop"
  # A cold candidate shares the key's 22-bit filter and seldom its hash, so whether it still
  # stands is asked by its slot. Planted, it is asked by the key's hash: a neighbour of the filter
  # reads as gone for ever, and the key behind it answers `BUSY`.
  "inf_canary_candidate_by_key_hash m4-tiered NEIGHBOUR"
  "inf_canary_candidate_by_key_hash crate-test inf-server lib a_neighbour_that_goes_cold_inside_the_read_hides_no_key the key was hidden"
  # The capped slab's admission compare on the `conn` class, whose cap is the cell's share
  # (ADR-0177 D2), at its control: the fan leg's share of clients on one cell. One task short,
  # the class holds 3 of its 4 and the last client's accept is refused there, so the leg reads
  # the row unfilled and crossed, each clause by its own token.
  "inf_canary_cap_minus_one m0-capacity cap-row-unfilled --close-leg fan"
  "inf_canary_cap_minus_one m0-capacity cap-row-crossed --close-leg fan"
  # The same plant on the tasks leg, whose draining slots keep the share's `occupied < C`
  # refusing ahead of the class: one task short, the first wave holds 3 of 4, and every accept
  # the share then admits is refused at the class instead, which never crosses on the plain build.
  "inf_canary_cap_minus_one m0-capacity cap-row-unfilled --close-leg tasks"
  "inf_canary_cap_minus_one m0-capacity cap-row-crossed --close-leg tasks"
  # ADR-0266 D3: copies that wait for one landing raise the rewrites' line to the disk's top and no
  # further. Planted, each raises it by its live bytes, and the budget is no bound.
  "inf_canary_caps_no_copies crate-test inf-store test:tiered_disk_rooms rewrites_beside_a_copy_leave_it_the_rest_of_its_bytes PAST THE TOP"
  # A program's payload holds the whole index book (ADR-0216 D11). Planted, one that moves an
  # index leaves out another that is Ready, and a boot after a cut there does not read it.
  "inf_canary_catalog_index_left_out m45-index-equiv equiv-declared: --sweep 96 --seed 0xD5EE0000"
  # A boot sweeps a dropped namespace behind its catalog's barrier (ADR-0243 D2). Planted,
  # the boot trusts the `META` it read, so a cut brings the namespace back without its files.
  "inf_canary_catalog_undurable crate-test inf-sim lib a_dropped_namespaces_files_go_behind_the_catalogs_barrier A LIVE KEY'S VALUE IS GONE"
  # A catalog that sets no path entry limit is written as before the limit (ADR-0244 D5).
  # Planted, the writer pivots every catalog to v5 and the pinned v2 to v4 bytes move.
  "inf_canary_catalog_v5_always crate-test inf-store lib catalogs_without_a_path_limit_keep_their_pinned_bytes the writer's bytes for"
  # ADR-0157 D3: a cell's every failure after its transport part arrived
  # exits without a destructor. Planted, its error returns from the cell,
  # dropping the part and the plane: exit 101, not 1.
  "inf_canary_cell_exit_drops_plane crate-test infinityd test:graceful_stop a_held_control_thread_ends_the_stop_at_its_deadline HELD_NODE_EXIT:"
  "inf_canary_cell_exit_drops_plane crate-test infinityd test:graceful_stop a_cell_failure_after_its_part_arrived_exits_one CELL_FAILURE_EXIT:"
  # A panicked cell's ring is closed, and its memory freed, under the kernel's requests (the panic's end, inf-runtime).
  "inf_canary_cell_panic_unwinds crate-test inf-runtime/uring test:owner_hold a_panicked_cells_memory_is_whole_until_its_process_has_ended memory the kernel is over was freed"
  "inf_canary_cell_panic_unwinds crate-test infinityd test:owner_hold a_panicked_cell_ends_the_node_with_its_ring_and_its_log_open ring is open until the process has ended"
  # A checkpoint walk's chain position is honoured only by the record table that issued it
  # (ADR-0213 D3). Planted, by any table rebuilt as often.
  "inf_canary_chainpos_rebuilds_only crate-test inf-store lib a_chain_position_is_void_in_a_table_that_did_not_issue_it a new table restarts the group"
  "inf_canary_chainpos_rebuilds_only crate-test inf-store test:ckpt_walk_resume a_position_is_void_in_the_table_a_keyspace_replaces every key of the new table"
  # ADR-0249 D7: a pair charge returns by its op's whole key. Planted, its holder's index alone
  # is read, and a second outcome of a settled op releases the charge of the holder's next op.
  "inf_canary_charge_index_only crate-test inf-server lib a_second_outcome_releases_no_later_ops_charge the later op's charge was released"
  # A slot takes the largest power-of-two chunk one 64 KiB allocation holds, at most 64 slots,
  # and the builder takes no other count (ADR-0194 A1). Planted, chunk_slots_for answers 64 at
  # every width, the fixed chunk, and a slab of 1,032 B slots in chunks of 32 is refused.
  "inf_canary_chunk_slots_fixed crate-test inf-foundation lib a_slot_takes_the_largest_chunk_one_allocation_holds wide-slot-refused"
  # The same plant on the shipped classes (ADR-0194 A1): `conn`'s slot at 64 a chunk is past
  # one allocation, so the node's layout refuses its class at boot.
  "inf_canary_chunk_slots_fixed crate-test inf-server lib every_class_registers_at_its_chunk class-refused"
  # An attempt that ends before its name is durable hands back what began it, as that
  # cause (ADR-0221 D4). Planted, whatever began it is handed back as a request.
  "inf_canary_ckpt_abandon_requests crate-test inf-server lib an_ended_attempt_hands_back_what_began_it the latch, (Interval,"
  # A MANIFEST names an image once the log is durable through the image's end (ADR-0221
  # D1). Planted, the end is the begin marker's seq. The footer's own sync outlasts the
  # swap's other barriers on the held rows, so each form of the loss is red there; the
  # rows that cut once the log covers the commit stay green.
  "inf_canary_ckpt_begin_gate crate-test inf-sim lib everysec_held_an_image_is_named_once_the_durable_log_completes_it captured past durable"
  "inf_canary_ckpt_begin_gate crate-test inf-sim lib always_an_image_is_named_once_the_durable_log_completes_it captured past durable"
  "inf_canary_ckpt_begin_gate crate-test inf-sim lib everysec_held_a_loaded_index_is_its_tables captured past durable"
  "inf_canary_ckpt_begin_gate crate-test inf-sim lib everysec_held_a_cold_blob_keeps_its_extent captured past durable"
  # The same read by the commit's observer in the sweep's own scenarios. On the reference
  # device the footer's barrier ends within the swap's, but for a stall: red in 2 seeds of
  # 15,000, of which this is one. On the slow one it ends after them.
  "inf_canary_ckpt_begin_gate m2-durable ckpt-captured --seed 0xd5ee1fcd"
  "inf_canary_ckpt_begin_gate m2-slow-barrier ckpt-captured --seed 0xd5ee0003"
  # A rename discharges nothing (ADR-0221 D4). Planted, it answers what began the attempt,
  # an abandon after it finds none to hand back, and the abandoned attempt reads as the
  # last checkpoint.
  "inf_canary_ckpt_discharge_at_rename crate-test inf-server lib an_ended_attempt_hands_back_what_began_it the latch, (Request, Abandon,"
  "inf_canary_ckpt_discharge_at_rename crate-test inf-sim lib an_abandoned_attempt_is_not_the_last_checkpoint the last checkpoint's gauges moved"
  "inf_canary_ckpt_discharge_at_rename crate-test inf-sim lib an_ended_attempts_interval_is_due_still the interval was lost"
  "inf_canary_ckpt_discharge_at_rename crate-test inf-sim lib an_ended_attempts_request_and_interval_are_one_commits both were lost: Abandoned"
  # An image's end is read at its footer's push, behind every phase (ADR-0221 D1).
  # Planted, it is read at the images' end, ahead of the sidecar's leaves.
  "inf_canary_ckpt_end_at_images crate-test inf-sim lib everysec_held_a_loaded_index_is_its_tables captured past durable"
  # The footer's sync owes the frame the builder holds (ADR-0221 D2). Planted, it owes the
  # queued bytes alone, and a swap whose last write is staged in the footer's own iteration
  # stands until the next tick.
  "inf_canary_ckpt_footer_owes_no_frame crate-test inf-sim lib a_write_in_the_footers_own_iteration_waits_for_no_tick barrier ended the swap"
  # The slice that pushes the footer owes the log's sync (ADR-0221 D2). Planted, it owes
  # none and a quiet cell's swap stands until the next tick, a stop's checkpoint with it;
  # and no frame behind a wedged write is held for one, so the shard's footer class is empty.
  "inf_canary_ckpt_footer_owes_no_sync crate-test inf-sim lib a_quiet_cells_swap_waits_for_no_tick barrier ended the swap"
  "inf_canary_ckpt_footer_owes_no_sync crate-test inf-sim lib a_stops_checkpoint_waits_for_no_tick barrier ended the stop"
  "inf_canary_ckpt_footer_owes_no_sync m2-reorder-window wedge-classes --sweep 64 --seed 0xD5EE0000"
  # An ended attempt's marker begins the next while no record follows it (ADR-0221 D3).
  # Planted, every attempt stages a marker of its own.
  "inf_canary_ckpt_marker_per_attempt crate-test inf-server lib an_ended_attempts_marker_begins_the_next_until_a_record_follows_it attempt 2"
  "inf_canary_ckpt_marker_per_attempt crate-test inf-sim lib a_closed_cell_spends_one_marker_a_life_whatever_its_attempts 1 ended attempts spent 2 markers"
  # A marker asks the ring ahead of its frame's segment (ADR-0221 D3). Planted, it asks
  # the segment alone, and meets a full builder.
  "inf_canary_ckpt_marker_skips_ring crate-test inf-sim lib a_begin_waits_for_the_full_buffer_the_exhaustion_is_found_over admission pre-checked: StagingFull"
  # A checkpoint directory that cannot be opened asked no barrier (ADR-0221 D4). Planted,
  # its refusal abandons the image and the dataset is walked again.
  "inf_canary_ckpt_open_abandons crate-test inf-sim lib a_refused_open_keeps_its_image a second walk"
  # A staging `.ick.new` is no unit until its MANIFEST names it. Planted, a boot takes the
  # orphan a cut left inside its sidecar section, beside a published unit and with none.
  "inf_canary_ckpt_orphan_loaded crate-test crash-matrix test:sidecar mid_sidecar_write_orphan_is_harmless_and_collected boot:"
  "inf_canary_ckpt_orphan_loaded crate-test crash-matrix test:sidecar mid_sidecar_write_without_any_published_unit_rebuilds boot:"
  # The phase is live until the rename succeeds, so a refused one is an abort (ADR-0221
  # D4). Planted, it is Idle ahead of the rename: nothing is counted or handed back.
  "inf_canary_ckpt_publish_idles crate-test inf-sim lib an_ended_attempts_request_is_answered_by_the_next the request was lost: RefusedRename"
  "inf_canary_ckpt_publish_idles crate-test inf-sim lib an_ended_attempts_interval_is_due_still RefusedRename seed 0: the ended attempt was not counted"
  # A `ckpt` states the greater of its image's begin and its section's own start: a section
  # created inside the walk keeps its `create`'s (ADR-0225 D5). Planted, every `ckpt` of a
  # commit states the begin.
  "inf_canary_ckpt_start_by_begin crate-test inf-server lib each_descriptor_states_its_batch A CKPT STATED A START BELOW ITS SECTION'S OWN"
  # A checkpoint asks for the log's sync once, at its footer's push (ADR-0221 D2).
  # Planted, every walk slice asks.
  "inf_canary_ckpt_sync_each_slice crate-test inf-sim lib a_quiet_cells_swap_waits_for_no_tick the checkpoint asked for"
  # The checkpoint wait list holds its one key from its build, before the cell serves, its map
  # filled whole at assembly (ADR-0177 D5). Planted, the build holds a second key, past the
  # map's cap of one, and the plane's assembly refuses it.
  "inf_canary_ckpt_waiter_key_extra m0-smoke ckpt-waiter-keys-full-at-assembly"
  # A slice of a checkpoint's walk that stopped at its visits has pushed no write, and the cell
  # does not park before the next one (ADR-0221 D11). Planted, it waits out a park at each.
  "inf_canary_ckpt_walk_slice_parks crate-test inf-sim lib a_walk_that_stages_nothing_does_not_park_between_its_slices the walk parked between its slices"
  # An attached path keeps the class its program was given once (ADR-0043 D1). Planted, no path is
  # of one value: the evaluator answers each alike, and only the read that is missing shows it.
  "inf_canary_class_is_general crate-test inf-doc lib a_single_path_reads_as_the_evaluator a path of one-value steps has its direct read"
  # A close ends the receive: the io_uring driver queues the fd's cancels before the close and
  # posts Closed after them, so no Recv with bytes follows Closed. Planted, Close posts Closed
  # as it queues the close, ahead of the reap that brings the bytes. One row a shape: the
  # receive and the close in one enter on the shipped ring, and the receive armed an enter
  # earlier on a ring without deferred task work.
  # ADR-0196 A2: the names that stop counting in a turn are bounded, a slot past the budget counts
  # until MAINTAIN's lap uncounts it and keeps its `Close` till then, and the cell does not park.
  "inf_canary_close_before_fall crate-test inf-server lib a_slot_that_owes_moves_as_any_other close-before-fall"
  "inf_canary_close_cursor_restarts crate-test inf-server lib the_falls_that_wait_go_round_the_slots close-lap"
  "inf_canary_close_debt_dropped crate-test inf-server lib a_fall_past_the_budget_is_paid_for close-names-debt"
  "inf_canary_close_fall_lost crate-test inf-server lib resets_of_one_turn_fall_a_budget_a_turn close-fall-drift"
  "inf_canary_close_fall_lost m45-push-order numsub.drift"
  "inf_canary_close_fall_parks crate-test inf-server lib a_cell_that_owes_a_fall_does_not_park close-fall-parks"
  # A close cancels its descriptor's sends and no other's. Planted, it leaves them in flight, or
  # takes every send of the list that descriptors 4,096 apart share.
  "inf_canary_close_misses_sends crate-test inf-runtime/uring test:driver_conformance a_close_ends_every_operation_of_its_descriptor comes back once"
  "inf_canary_close_names_unbounded crate-test inf-server lib hang_ups_in_one_turn_fall_a_budget_a_turn close-names-turn"
  "inf_canary_close_posts_closed_early crate-test inf-runtime/uring test:driver_conformance close_with_receive_posts_no_recv_after_closed recv-after-closed"
  "inf_canary_close_posts_closed_early crate-test inf-runtime/uring test:driver_conformance close_posts_no_recv_after_closed recv-after-closed"
  "inf_canary_close_takes_the_list crate-test inf-runtime/uring test:driver_conformance a_close_leaves_every_other_descriptors_operations its own three alone"
  # A close runs the queue to its end (ADR-0123 A2): a draining slot holds it. Planted, Closed
  # drops the queue, and the reset client's queued SETs never run.
  "inf_canary_closed_conn_queue_dropped m0-capacity closed-queue-unrun --close-leg close"
  # Closed wakes a parked pump, so its draining slot retires and frees its conn task. Planted,
  # the wake is skipped, and a closed connection keeps its task and its slot.
  "inf_canary_closed_pump_not_woken crate-test inf-server lib a_closed_connection_frees_its_conn_task conn-task-kept"
  # A half-closed slot parses the bytes reaped beside its end of stream (ADR-0196 A1.1). Planted,
  # PARSE releases a flushing or closing Peer entry unparsed, and the SET sent before the FIN
  # never runs.
  "inf_canary_closing_inbox_released m0-capacity pre-eof-unrun --close-leg eof-with-data"
  # ADR-0229 D7: a reader whose stream ended tests too. Planted, its pass runs no test.
  "inf_canary_closing_parse_unadmitted m0-capacity conn-queue-full-past-admit --close-leg half-close-stopped"
  # A closing slot holds no descriptor, so nothing is sent after its Close (X1). Planted, it keeps
  # a copy and RESPOND sends to it; the net reads bytes for a closed fd.
  "inf_canary_closing_slot_sends m0-capacity bytes-after-close --close-leg close"
  # A write keeps the cold record it read over a wait for room (ADR-0278 D9). Planted, it reads it again
  # after each wait, and later writes take the room meanwhile.
  "inf_canary_cold_place_forgotten crate-test inf-sim lib a_write_that_waits_for_room_reads_its_record_once cold-record-read-again"
  # A client row is inserted only through the plane's admission. Planted, SETNAME and the
  # state mirror insert, and a command run after Closed puts the closed client back.
  "inf_canary_command_registers_client m0-capacity ghost-client-row --close-leg registry-reset"
  # A numbered-db bracket ends only in its commit (ADR-0139 A1.1). Planted, the plane drops the token
  # instead: its guard's exit closes the index, the leg's next write is refused, and the census leg
  # counts the lost bracket after the inline entry.
  "inf_canary_commit_forgotten m45-backfill inline-entry:"
  # ADR-0247 D3: a commit seals each file below its walk's watermark before its unit names
  # it. Planted (the model's `CommitNoSeal`), no file is marked: the image holds refs into a
  # file its unit does not name.
  "inf_canary_commit_no_seal crate-test inf-store test:tiered_replay a_ref_settles_into_the_live_tail_copy_not_the_dead_one_below_it it names no file of the unit"
  # ADR-0156 D1: a file a landed swap retired keeps its owner until its
  # unlink answers. Planted, the commit drops the owner, and the life after
  # the cut's R0 file is on the disk when its window closes.
  "inf_canary_commit_retirement_forgets m4-ns-lifetimes RETIRE-R0"
  # A new state is measured under the building index at its admit (ADR-0223 D15, D17).
  # Planted, its share stops nothing, and the build takes a state past its meter.
  "inf_canary_commit_uncounts_building crate-test inf-store test:index_maint_meter a_state_past_the_building_index_parks_it_and_the_holder_keeps_it the build converges over a state past its meter"
  # A compaction read is taken only by spending a slot of its pass's room, so no namespace is
  # marked in flight with no task to run its chain (ADR-0177 D2). Planted, the read is taken
  # and marked first, the room asked after, and a one-slot pass marks its second namespace.
  "inf_canary_compact_take_before_permit crate-test inf-server lib a_full_compact_room_paces_and_marks_nothing compact-mark-without-slot"
  # A turn's slice of the connections' lap goes on where the last one stopped. Planted, each
  # begins at the slab's first slot, and the slots past one slice are never read.
  "inf_canary_conn_lap_restarts crate-test inf-server lib every_slot_is_read_within_a_lap_and_its_slices lap-order:"
  # A connection's slot and task end only after its close, so a client that has read a reply
  # and is not closed holds both (O1's third clause). Planted, a pump whose queue is empty after
  # its first reply returns and vacates its slot, the socket left open, and the admitted reader
  # outnumbers its cell's slots.
  "inf_canary_conn_owner_lost m0-capacity conn-under-clients --close-leg close"
  # ADR-0229 D7: an accept gives back the whole pages of its queue's reserve, which an idle
  # connection never writes. Planted, it keeps those a freed buffer wrote.
  "inf_canary_conn_reserve_kept crate-test inf-server test:idle_connection_pages an_idle_connection_holds_a_page_of_its_reserve reserve-resident:"
  # A slot stays occupied until its pump returns, so the conn tasks alive equal the occupied
  # slots at every step (O1). Planted, the slot is vacated at Closed, before its pump returns,
  # and O1 reads fewer slots than tasks.
  "inf_canary_conn_slot_frees_at_closed m0-capacity conn-tasks-unequal --close-leg close"
  # The same plant on the tasks leg's engagement: a slot that vacates at Closed never drains, so
  # no client reads the maxclients refusal while its cell's occupied slots outnumber its clients.
  "inf_canary_conn_slot_frees_at_closed m0-capacity drain-refusal-unengaged --close-leg tasks"
  # The `conn` class's slots are the cell's share (ADR-0177 D2), resident whole from its build
  # and billed by the idle row. Planted, it is built over (1 + k) C slots, k from its stride:
  # the idle node's resident memory a cell rises by k x C x s_conn, 2,500 x 2,968 B at 4 cells
  # (k = 1), over the idle-resident tool's 256 KiB control a cell, which the plain node's three
  # boots stay within. The bytes are that product at the stride the plane's layout test prints;
  # a stride that moves moves them with it.
  "inf_canary_conn_slots_doubled binary idle-resident IDLE-RESIDENT-OVER --plant-bytes-cell 7040000 --control-bytes-cell 262144 --plant-row conn-tasks"
  # A finished conn task's header is reclaimed once no waker names it, so a settled node holds no
  # Retired conn header (O1's leak clause). Planted, the pump keeps a clone of its own waker past
  # its return: the reset client's header stays Retired with every per-step clause green.
  "inf_canary_conn_waker_kept m0-capacity conn-retired-kept --close-leg close"
  # A counted index's entries and key bytes join the half's sums (ADR-0223 D15). Planted, its
  # key bytes are left out, and a key past the key-bytes cap is admitted.
  "inf_canary_count_key_bytes_unsummed crate-test inf-store test:index_maint_meter a_counted_index_sums_its_key_bytes a counted index's key bytes left the sum"
  # ADR-0237 D7.2: a count leg counts the members it matched, not the entries. Planted, the
  # leg counts entries with a match: two members of one entry count 1.
  "inf_canary_count_leg_counts_entries crate-test inf-query test:leg a_count_leg_counts_members_and_resumes_after_its_entry left: (Exhausted, 2, 2)"
  # ADR-0237 D7.2: a count leg ends only between entries, so a resume after its position's
  # entry passes no member unread. Planted, the bound is checked after each member.
  "inf_canary_count_leg_stops_in_entry crate-test inf-query test:leg a_count_leg_counts_members_and_resumes_after_its_entry left: (Budget, 2, 2)"
  # A count line's one-look reading takes one or two digits with no leading zero, and leaves any
  # other shape to the general reading. Planted, it takes `01` too.
  "inf_canary_count_line_leading_zero crate-test inf-wire lib only_one_and_two_digits_are_read_in_one_look read in one look"
  # ADR-0156 D1: a failed create spends no file id. Planted, the id moves
  # before `create_tier`, so the create after a failure names a fresh path.
  "inf_canary_create_id_spent_on_failure m4-ns-lifetimes FAILED-CREATE --lifetimes-leg create-fault"
  # ADR-0156 D1: a failed create's file is owned until its unlink answers.
  # Planted, the slot is left empty, so the next create meets the name: Ok
  # with no unlink between, or `EEXIST` where the file was made.
  "inf_canary_create_residue_dropped m4-ns-lifetimes FAILED-CREATE --lifetimes-leg create-fault"
  # ADR-0156 D1: no create runs while its residue's job is out. Planted, a
  # create runs with the residue's unlink held, before that unlink.
  "inf_canary_create_while_residue_out m4-ns-lifetimes FAILED-CREATE --lifetimes-leg create-fault"
  # The credit wait list holds one key for each peer from its build, before the cell serves,
  # its map filled whole at assembly (ADR-0177 D5). Planted, the build also holds the cell's
  # own id, past the map's cap of `cells - 1`, and the plane's assembly refuses it.
  "inf_canary_credit_waiter_key_extra m0-smoke credit-waiter-keys-full-at-assembly"
  # The INF.QL cursor's trailer is the engine's CRC32C (ADR-0142 A2.3). Planted, CRC-32 (IEEE):
  # the known token's text changes.
  "inf_canary_cursor_crc_ieee crate-test inf-query lib a_known_token_is_its_bytes_and_its_text the known token's text"
  # An index cursor's hint is honoured only by the tree that issued it (ADR-0213 D3). Planted, by
  # any tree at the hint's mutation count.
  "inf_canary_cursor_epoch_only crate-test inf-store lib a_hint_is_void_across_each_site_that_empties_a_tree the first past the resume"
  "inf_canary_cursor_epoch_only crate-test inf-store lib a_hint_is_void_in_a_tree_that_did_not_issue_it the first pair past the resume pair"
  # A client's extent takes a life's id, past every one a start took (ADR-0257 D3). Planted, the
  # cursor goes on in the start's space, and the next start of the checkpoint removes the file.
  "inf_canary_cursor_follows_starts crate-test crash-matrix test:boot_extents a_clients_extent_outlives_the_start_whose_life_wrote_it cut false: mine:0"
  # The INF.QL cursor's magic is `QC` little-endian (ADR-0142 A2.2). Planted, big-endian.
  "inf_canary_cursor_magic_big_endian crate-test inf-query lib a_known_token_is_its_bytes_and_its_text the known token's text"
  # The INF.QL cursor's text is RFC 4648 section 4 base64 (ADR-0142 A2.3). Planted, the
  # URL-safe alphabet: the known token's `++//` reads `--__`.
  "inf_canary_cursor_url_alphabet crate-test inf-query lib a_known_token_is_its_bytes_and_its_text the known token's text"
  # ADR-0266 D6: the region is cut for its dead bytes alone. Planted, a table all live has it cut for
  # a write that is refused after it too, and nobody is told.
  "inf_canary_cuts_for_all_live crate-test inf-store lib a_table_all_live_is_owed_no_landing_whatever_it_refuses the owner is told"
  # The data directory's own entry is synced before `LOCK` is made (ADR-0243 D2). Planted, no
  # parent is, so a cut after a first boot can take the directory with all in it.
  "inf_canary_data_dir_unnamed crate-test inf-server lib a_stopped_boots_entry_is_synced_by_the_next LOCK over an entry a cut can take"
  # ADR-0216 D6: a REBUILD's apply lowers the veto and leaves the window until
  # the walk it starts ends. Planted, the apply opens the window.
  "inf_canary_ddl_apply_clears_window crate-test inf-store test:index_prospect a_lost_bracket_closes_at_its_exit_and_reopens_when_its_rebuild_walks the apply lowers the veto and leaves the window"
  # ADR-0216 D6: a REBUILD's apply clears the request with the old generation, so
  # one loss runs one rebuild. Planted, the apply keeps an asked request.
  "inf_canary_ddl_apply_keeps_asked crate-test inf-store test:index_prospect a_lost_bracket_closes_at_its_exit_and_reopens_when_its_rebuild_walks the apply clears the request"
  # ADR-0216 D6: a REBUILD's apply clears the request with the veto. Planted, it keeps
  # both, and the request stands at the new generation, never walked.
  "inf_canary_ddl_apply_keeps_asked_with_veto crate-test inf-store test:index_prospect a_lost_bracket_closes_at_its_exit_and_reopens_when_its_rebuild_walks the apply clears the request"
  # ADR-0216 D5, D6: an asked or in-flight rebuild returns by itself, the cell's own program
  # running it: CapacityBusy. Planted, it answers the limit, as before the program was built.
  "inf_canary_ddl_asked_answers_limit crate-test inf-store test:index_prospect a_lost_bracket_closes_at_its_exit_and_reopens_when_its_rebuild_walks an asked rebuild runs by itself"
  # ADR-0216 D8: a boot walks every copy again from zero. Planted, a copy whose record META
  # read Ready is committed as loaded with no sidecar, empty and unwalked: a cut life's tree
  # is not its documents once Ready.
  "inf_canary_ddl_boot_trusts_ready m45-ddl-cut tree-truth: --sweep 96 --seed 0xD5EE0000"
  # The same plant under m45-ddl's three cuts: each boot's copies are compared with the documents.
  "inf_canary_ddl_boot_trusts_ready m45-ddl tree-truth:"
  # ADR-0227 D21 rule 1: a mark's park names the marking cell. Planted, the reading cell.
  "inf_canary_ddl_cause_names_reader m45-ambient amb-cause: --sweep 16 --seed 0xD5EE0000"
  "inf_canary_ddl_cause_names_reader m45-ddl park-cause:"
  # ADR-0216 D6: a degrade of a converged tree asks the node-wide rebuild.
  # Planted, it asks nothing, and the vetoed copy waits for an operator.
  "inf_canary_ddl_degrade_asks_nothing crate-test inf-store test:index_maint_meter a_degrade_of_a_converged_copy_asks_the_rebuild_and_withdraws_its_word a degrade of a converged tree asks the rebuild"
  "inf_canary_ddl_degrade_asks_nothing m45-ambient ql-stall: --sweep 32 --seed 0xD5EE0000"
  # ADR-0216 D9: a DROP's validate leg reserves its reclaim slot. Planted, a
  # full queue passes the leg and meets the apply after the catalog's swap.
  "inf_canary_ddl_drop_ignores_full_queue crate-test inf-store lib a_drop_finds_the_reclaim_queue_full_in_its_validate_leg a full queue refuses the validate leg"
  # ADR-0227 D21 rule 1: a mark names its generation alone. Planted, the board's
  # `marked_by` answers any mark at the slot, and a copy of another generation parks.
  "inf_canary_ddl_fan_ignores_generation crate-test inf-server lib a_stop_mark_names_its_generation_alone a mark parks no other generation"
  # ADR-0227 D21 rule 3: a stop mark's park drops an asked rebuild, which would
  # walk into the same stop. Planted, the park keeps it.
  "inf_canary_ddl_fan_keeps_asked crate-test inf-store test:index_maint_meter a_mark_takes_kept_and_every_request_of_the_copy_it_parks the mark drops the asked rebuild"
  # ADR-0227 D18, D21 rule 1: a stop mark's park takes the copy's kept bit.
  # Planted, the park leaves it.
  "inf_canary_ddl_fan_keeps_kept crate-test inf-store test:index_maint_meter a_mark_takes_kept_and_every_request_of_the_copy_it_parks the mark's park takes kept"
  # ADR-0227 D21 rule 3: a stop mark's park drops a restart owed. Planted, the
  # park keeps it, and the parked copy would walk again.
  "inf_canary_ddl_fan_keeps_restart crate-test inf-store test:index_maint_meter a_mark_takes_kept_and_every_request_of_the_copy_it_parks the mark drops the restart owed"
  # ADR-0227 D21 rule 1: each tick reads the board's marks, so a copy a CREATE's apply
  # installs after its cell read a peer's mark parks at the next read. Planted, a mark is
  # read once, and the copy walks.
  "inf_canary_ddl_fan_once m45-ddl fan-once:"
  # ADR-0227 D21 rule 2 (OD-A1-4 (c)): a mark spares a copy whose bit is set.
  # Planted, the reader ignores its bit and parks a served copy.
  "inf_canary_ddl_fan_parks_served crate-test inf-store test:index_maint_meter a_stop_mark_parks_every_copy_of_its_generation_that_never_read_ready a copy that read Ready is spared"
  # ADR-0216 D6, I22 (the member's R1): a refusal held on one index delays the cell's next
  # program each time. Planted, its second refusal in a row sets no delay, and its third
  # attempt starts at once.
  "inf_canary_ddl_held_refusal_sets_no_delay m45-ddl own-refused-held:"
  # M4.5-S10 K8: `INF.IDX LIST` is a node fold. The fold answers
  # from its own cell alone, so a peer's declaration is missing from it.
  "inf_canary_ddl_list_one_cell crate-test infinityd test:index_ddl create_reaches_ready_on_every_cell_and_list_folds_them every cell holds the declaration"
  "inf_canary_ddl_list_one_cell m45-ambient amb-catalog: --sweep 8 --seed 0xD5EE0000"
  # ADR-0227 D21 rule 5 across a power cut, judged by the durable plane's own watermark: META
  # reads Ready while a copy's walk end is not durable. Planted, the tick hands the keyspace its
  # last staged seq as the watermark, so the word stands before the log's sync.
  "inf_canary_ddl_log_staged_as_durable m45-ddl-cut was-ready-unsynced: --sweep 96 --seed 0xD5EE0000"
  # ADR-0227 D13 step 3: a loss on a Ready replica asks the node-wide rebuild.
  # Planted, it asks nothing.
  "inf_canary_ddl_loss_asks_nothing crate-test inf-store test:index_prospect a_lost_bracket_closes_at_its_exit_and_reopens_when_its_rebuild_walks Ready: asked"
  # ADR-0216 D6: a loss vetoes the converged tree it noted. Planted, the tree stays served.
  "inf_canary_ddl_loss_keeps_serving crate-test inf-store test:index_prospect a_lost_bracket_closes_at_its_exit_and_reopens_when_its_rebuild_walks the guard's exit closed the noted index"
  # ADR-0216 D5, D7: a loss reads this cell's replica, so a copy converged here before the
  # flip restarts its own walk. Planted, the settle reads the cell machine and asks.
  "inf_canary_ddl_loss_reads_cell_scope crate-test inf-store test:index_prospect a_loss_on_a_copy_converged_before_the_flip_restarts_its_own_walk converged before the flip: a restart"
  # The same for a copy a sidecar seeded at the boot, converged before the flip.
  "inf_canary_ddl_loss_reads_cell_scope crate-test inf-store test:index_sidecar a_loss_on_a_sidecar_seeded_copy_before_the_flip_restarts_its_walk a restart, no ask"
  # ADR-0227 D21 rule 1: a stop mark replaces a loss's cause on the copy it
  # parks. Planted, the loss's cause stands.
  "inf_canary_ddl_mark_keeps_loss crate-test inf-store test:index_maint_meter a_mark_replaces_a_loss_alone a loss's park the mark replaces"
  # ADR-0233 D2 (the member's R2): the second of two programs asked on a quiet cell starts within
  # one tick of the first's end. Planted, a start due as the slot frees waits two ticks more.
  "inf_canary_ddl_next_starts_late m45-ddl own-two:"
  # ADR-0227 D21 rule 2's reverse case: a REBUILD's apply leaves the bit.
  # Planted, the apply clears it.
  "inf_canary_ddl_rebuild_clears_served crate-test inf-store test:index_maint_meter a_copy_that_read_ready_stops_alone_and_marks_nothing a REBUILD's apply leaves the bit"
  # ADR-0233 D2 (the member's R2 control): one index asked on a quiet cell starts at its ask's
  # tick or the next. Planted, step (2) holds every start two ticks past its first chance.
  "inf_canary_ddl_rebuild_late m45-ddl own-one:"
  # ADR-0216 D9: a retired tree leaves the reclaim queue a budget at a time.
  # Planted, the queue's step frees nothing and keeps its entry.
  "inf_canary_ddl_reclaim_never_steps crate-test inf-store lib a_retired_tree_is_freed_a_budget_at_a_time a step that keeps its entry frees something"
  # ADR-0216 D3 step 2: a validate leg changes nothing but its reservation. Planted, it
  # applies its verb, and a program another cell refuses leaves it declared.
  "inf_canary_ddl_refused_applies crate-test inf-store test:index_prospect a_released_create_leaves_the_cell_as_it_was a released validate leg declared nothing"
  # ADR-0216 D6: a refused program delays its cell's next by its retry delay on the loop's
  # clock. Planted, the refusal sets no delay, and the next program starts at once.
  "inf_canary_ddl_refused_sets_no_delay m45-ddl own-refused:"
  # ADR-0216 D3: a refused program's release fan ends every cell's reservation.
  # Planted, it leaves the origin's.
  "inf_canary_ddl_release_skips_cell m45-ddl reservation-ends:"
  "inf_canary_ddl_release_skips_cell m45-ambient amb-rest: --sweep 96 --seed 0xD5EE0000"
  # ADR-0227 D21 rule 2: a copy that has read Ready stops alone and marks
  # nothing. Planted, the reporter ignores its bit.
  "inf_canary_ddl_reporter_ignores_bit crate-test inf-store test:index_maint_meter a_copy_that_read_ready_stops_alone_and_marks_nothing a copy that has read Ready marks nothing"
  # ADR-0216 D6: the cell's own program rechecks its request under the ticket, so a request a
  # client's REBUILD moved runs no second rebuild. Planted, the recheck is skipped.
  "inf_canary_ddl_request_skips_recheck crate-test inf-store test:index_prospect a_moved_request_fails_the_programs_rechecks the ticket's recheck sees the request moved"
  # The same at the wire: a client's REBUILD takes the ticket first, and the cell's program
  # finds its request gone and ends overtaken, delaying nothing. Planted, it runs on to the
  # stale generation's refused leg, whose delay holds the cell's next program back.
  "inf_canary_ddl_request_skips_recheck m45-ddl own-race:"
  # ADR-0227 D14: a restart owed is a rebuild that walks by itself, so its window
  # answers `CapacityBusy`. Planted, it answers the stopped window.
  "inf_canary_ddl_restart_answers_limit crate-test inf-store test:index_prospect a_loss_during_a_first_walk_restarts_the_cells_walk_which_reopens_it its restart will walk"
  # The same at the wire: a first walk's loss through the plane's bracket.
  "inf_canary_ddl_restart_answers_limit m45-backfill first-backfill-window:"
  # ADR-0216 D5: the restart lowers the loss's veto and queues the walk.
  # Planted, the veto stays, and no walk begins.
  "inf_canary_ddl_restart_keeps_veto crate-test inf-store test:index_prospect a_loss_during_a_first_walk_restarts_the_cells_walk_which_reopens_it a walk begun after the loss ended and reopened it"
  # ADR-0216 D5 (its falsifier 5's control): a loss during a first walk restarts
  # that cell's walk at its next tick. Planted, the restart never runs.
  "inf_canary_ddl_restart_never_starts crate-test inf-store test:index_prospect a_loss_during_a_first_walk_restarts_the_cells_walk_which_reopens_it a walk begun after the loss ended and reopened it"
  # The same at the wire: a first walk's loss through the plane's bracket.
  "inf_canary_ddl_restart_never_starts m45-backfill first-backfill-reopen:"
  # ADR-0216 D6: the same recheck at the send, after the validate fan. Planted, it is skipped.
  "inf_canary_ddl_send_skips_recheck crate-test inf-store test:index_prospect a_moved_request_fails_the_programs_rechecks the send's recheck sees the request moved"
  # ADR-0216 D6: the serving gate reads the veto. Planted, a parked tree is served.
  "inf_canary_ddl_serve_ignores_veto crate-test inf-store test:index_prospect a_loss_during_a_first_walk_restarts_the_cells_walk_which_reopens_it a read is refused"
  # ADR-0216 D6: a spent generation counter sticks the request; no attempt follows. Planted,
  # the end asks again, so attempts follow a refusal no retry clears.
  "inf_canary_ddl_spent_counter_retries crate-test inf-store test:index_prospect a_cells_own_request_runs_in_flight_and_ends_by_its_program a spent counter asks nothing more"
  # ADR-0227 D21 rules 1-2 (its falsifier 14's control): a copy that stops on its own, its bit
  # clear, marks its generation, and every such copy elsewhere parks. Planted, no mark.
  "inf_canary_ddl_stop_reports_nothing crate-test inf-store test:index_maint_meter a_stop_mark_parks_every_copy_of_its_generation_that_never_read_ready every copy that never read Ready is parked by the mark"
  # ADR-0233 OD-5 (a): a cell past Serving starts no program of its own. Planted, a stopping
  # cell starts one at its delay's end.
  "inf_canary_ddl_stopping_cell_starts m45-ddl stop-starts-none:"
  # ADR-0216 D5, D6: a stuck request answers LimitReached, as no retry clears it. Planted, it
  # answers CapacityBusy, as if it returned by itself.
  "inf_canary_ddl_stuck_answers_busy crate-test inf-store test:index_prospect a_cells_own_request_runs_in_flight_and_ends_by_its_program a stuck request answers the limit"
  # The same plant at the wire: cell 0's own program ends on the spent generation counter, and
  # both protocols' writes into the stopped window answer TRYAGAIN, not the limit.
  "inf_canary_ddl_stuck_answers_busy m45-backfill stopped-window:"
  # The DDL wait list holds its one key from its build, as the checkpoint list does. Planted,
  # the build holds a second key, and the plane's assembly refuses it.
  "inf_canary_ddl_waiter_key_extra m0-smoke ddl-waiter-keys-full-at-assembly"
  # ADR-0227 D21 rule 5 (its rule 6 closes D18's residue 2): a word waits for the cell's log to be
  # durable through its walk's end. Planted, the word is reported before the sync.
  "inf_canary_ddl_word_before_sync crate-test inf-store test:index_maint_meter a_converged_copys_word_waits_for_its_log_through_the_walks_end no word before the log is durable through the walk's end"
  # The same plant across a power cut: META reads Ready while a copy's walk end is not durable.
  "inf_canary_ddl_word_before_sync m45-ddl-cut was-ready-unsynced: --sweep 96 --seed 0xD5EE0000"
  # ADR-0216 D7: a word stands only for a converged, unvetoed, open tree.
  # Planted, a vetoed tree keeps its word.
  "inf_canary_ddl_word_kept_on_veto crate-test inf-store test:index_maint_meter a_degrade_of_a_converged_copy_asks_the_rebuild_and_withdraws_its_word the word leaves the board at the veto"
  # A replayed death's extent goes behind the boot's barriers (ADR-0243 D2). Planted, the reclaim
  # epoch is open from the start, so a cut takes the DEL back and leaves the unlink.
  "inf_canary_death_before_boot_durable crate-test inf-sim lib a_replayed_deaths_extent_goes_behind_the_boots_barriers A LIVE KEY'S VALUE IS GONE"
  # A MAINTAIN tick's wheel, sweep and eviction share its one run of deaths (ADR-0223 D15).
  # Planted, each loop starts a budget of its own, and a tick spends past twice it.
  "inf_canary_death_run_a_loop crate-test inf-store test:index_maint_meter a_run_of_deaths_is_one_budget_a_tick a budget a loop: 2 × 2²² exceeded"
  # A run of deaths spends one budget, read after each death (ADR-0223 D15). Planted, the
  # budget is never read, and the gate's 512 victims die each at half of it.
  "inf_canary_death_run_unbounded crate-test inf-store test:index_maint_meter a_run_of_deaths_stops_at_its_budget 512 deaths under a half budget"
  # A document's rows leave its trees with it, at an expiry, an eviction or a delete. Planted, a
  # death keeps every second row, which no bracket's plant reaches.
  "inf_canary_death_skips_delete m45-index-equiv equiv-tree: --sweep 96 --seed 0xD5EE0000"
  "inf_canary_death_skips_delete m45-ambient amb-tree: --sweep 96 --seed 0xD5EE0000"
  # A death takes its rows and leaves every tree served. Planted, it stops them all, and the
  # walk that follows rebuilds each right: no comparison of trees reads the loss.
  "inf_canary_death_stops_trees m45-index-equiv equiv-rebuilt: --sweep 96 --seed 0xD5EE0000"
  # A building index's stop at step 1 is noted, never the write's refusal (ADR-0223 D17).
  # Planted, it refuses: a DEL the holders hold is refused for a build that never converged.
  "inf_canary_del_refused_for_building crate-test inf-store test:index_maint_meter a_del_past_the_building_index_is_admitted DEL refused for a never-converged build"
  # ADR-0151 D6: a capped deque built over slots its host will not write soon lends them all,
  # once, before an entry, so the host gives their pages back. Planted, it lends none.
  "inf_canary_deque_lends_no_slot crate-test inf-foundation lib the_loan_is_every_slot_and_the_cap_is_not_the_backing slots-unlent:"
  # A barrier that lands says the device has room again (ADR-0063 D4). Planted, a seal's is no
  # answer: the retry whose refused write was the end of a file leaves the table refused.
  "inf_canary_device_latch_outlives_seal crate-test inf-store test:tiered_diskfull a_slice_refused_for_space_clears_the_latch_as_it_lands the latch outlives the slice that landed"
  # `fsync(2)` promises a directory's entry for a full sync alone (ADR-0261 D1). Planted, a
  # directory's sync asks for its data, as a file's does.
  "inf_canary_dir_sync_data_only crate-test inf-runtime/uring lib a_directorys_sync_is_a_full_one a directory's sync asks for its names"
  # A directory's failed sync stops the node (ADR-0084 D4). Planted, it proves the names.
  "inf_canary_dir_sync_error_swallowed crate-test inf-sim/dst lib boot_order::attach::a_failed_sync_of_a_new_namespaces_directory_stops_the_node the node ran on over a failed directory sync"
  # A directory's sync holds its namespace's position (ADR-0261 D4). Planted, it holds none.
  "inf_canary_dir_sync_no_hold crate-test inf-server lib a_directorys_sync_holds_the_drain HANDED ON UNDER A DIRECTORY'S SYNC"
  # A directory has one sync in the driver at a time (ADR-0261 D4). Planted, a second goes beside.
  "inf_canary_dir_sync_twice crate-test inf-server lib an_attach_syncs_three_directories_one_at_a_time_and_holds_its_namespace one sync a turn"
  # A directory's sync is charged at its push (ADR-0261 D3). Planted, it is not.
  "inf_canary_dir_sync_unmetered crate-test inf-sim/dst lib boot_order::attach::an_attach_syncs_its_three_directories_once_and_charges_each UNMETERED"
  # A write the disk budget refused asks compaction for its bytes until they fit (ADR-0063 D2).
  # Planted, the refusal is forgotten at the next refresh, which leaves a few bytes to admit: the
  # table is refused for good beside its dead bytes.
  "inf_canary_disk_refusal_forgotten crate-test inf-store test:tiered_diskfull a_refused_write_is_given_the_dead_bytes_of_its_table refused beside dead bytes"
  # A write displaces the record that stands in the step it takes effect in. Planted, it displaces the one
  # it read, which another connection's write had displaced meanwhile.
  "inf_canary_displaces_what_it_read crate-test inf-sim lib two_writes_of_one_cold_key_displace_it_once replace target present"
  # A flat durable apply goes by the pump while its lane number has a lane open, which may hold what its
  # connection sent before. Planted, it runs inline and the earlier write lands after it.
  "inf_canary_divert_passes_the_lane crate-test inf-sim lib a_flat_write_behind_its_own_in_a_lane_keeps_its_order later-write-lost"
  # The divert parks an origin's durable apply behind its pump while the pump is applying or
  # holds its work (ADR-0083 D1): one connection's commands take effect in the order it sent them
  # (ADR-0255 D1). Planted, the queue alone diverts, and an apply passes the one its pump holds.
  "inf_canary_divert_queue_only crate-test inf-server lib a_flat_apply_waits_behind_the_one_its_pump_holds divert-passed-the-pump"
  # A document write takes one pair of its key and its hash through its lookup, its admit and its
  # record (ADR-0232 K1). Planted, the admit hashes the key again: every answer stands, and only
  # the count of the hashes shows it.
  "inf_canary_doc_write_rehashes crate-test inf-store lib a_document_write_hashes_its_key_once a write hashes its key more or less"
  # ADR-0156 D3: a dropped namespace's tier files leave only through the
  # control thread's worker. Planted, the walk unlinks them on the cell, and
  # the disk logs a cell-marked tier-file unlink after recovery.
  "inf_canary_drain_unlink_on_cell m4-ns-lifetimes RETIRE-STEP"
  # The same plant on m4-tiered's drop race: the dropped namespace's file is
  # unlinked under a cell's mark after its DROP answered.
  "inf_canary_drain_unlink_on_cell m4-tiered DROP-CLAUSE"
  # The slab's draining count, which the accept's active share reads, leaves with a draining
  # slot's removal (ADR-0123 A1). Planted, the removal keeps it, and MAINTAIN's sweep asserts
  # the count against its own walk once the first drained slot vacates: the lowered plane test
  # at its thaw, the tasks-lowered leg at its admitted clients' ends.
  "inf_canary_draining_count_kept crate-test inf-server lib a_draining_slot_counts_against_the_boot_share_alone draining-count-drift"
  "inf_canary_draining_count_kept m0-capacity draining-count-drift --close-leg tasks-lowered"
  # ADR-0123 A2 rule 3: nothing behind a `QUIT` runs. Planted, a draining slot's `QUIT` keeps the
  # reader, and the next pass runs what it kept.
  "inf_canary_draining_reader_kept_at_quit m0-capacity post-quit-ran --close-leg queued-quit-stopped"
  # A Peer parser ends at the run-out once a take of the inbox completed since its stamp
  # (ADR-0196 D2). Planted, the run-out's test reads false, and the FIN-only client's slot never
  # closes.
  "inf_canary_draining_reader_never_ends m0-capacity half-close-unclosed --close-leg stall"
  # The same plant read by O1's leak half: the FIN-only client's task and slot are kept together,
  # so the per-step clauses stay green and the settled cell holds a slot its leg did not keep.
  "inf_canary_draining_reader_never_ends m0-capacity slot-not-vacant --close-leg stall"
  # A draining Peer parser parses the entries a stall held past Closed (ADR-0196 D2). Planted,
  # PARSE releases them, and the reset client's SETs never run.
  "inf_canary_draining_releases_held_entry m0-capacity pre-eof-unrun --close-leg stall"
  # A draining slot vacates only after its 1→0 deltas are acknowledged, so the stop's barrier
  # counts it until then. Planted, the slot vacates first, and the stop passes with deltas in
  # flight.
  "inf_canary_draining_vacates_before_acks crate-test inf-server lib the_stop_waits_for_a_draining_slots_acks quiet-before-acks"
  # An exit waits for its line. Planted, it leaves the line in the queue.
  "inf_canary_end_unwaited crate-test infinityd test:stderr_lines a_refused_swap_ends_the_node_whatever_its_standard_error FAILSTOP_LINE_LOST:"
  # ADR-0058 A1.3: an entry's count is not exact while a walk holds a settle's bytes back (ADR-0260
  # D9). Planted, it is called so, and after the next boot those bytes are counted by nobody.
  "inf_canary_entry_exact_over_settled crate-test inf-store lib an_entry_calls_a_count_exact_where_the_walk_left_no_death_out SETTLED"
  # ADR-0058 A1.3: a file that ends past the walk's watermark holds records that the image writes
  # whole, dead in the file from the next boot on. Planted, its count is called exact.
  "inf_canary_entry_exact_over_watermark crate-test inf-store lib an_entry_calls_a_count_exact_where_the_walk_left_no_death_out WATERMARK"
  # ADR-0058 A1.3: so does a file that holds one of the walk's winners (ADR-0093 A12).
  "inf_canary_entry_exact_over_winner crate-test inf-store lib an_entry_calls_a_count_exact_where_the_walk_left_no_death_out WINNER"
  # ADR-0058 A1.3: an entry says that its count is every dead byte, so a file's next life reads none
  # of it. Planted, it says so of a fully dead file alone, and every boot reads the others again.
  "inf_canary_entry_low_for_ever crate-test infinityd test:tier_crash a_stopped_nodes_files_are_not_read_again READ AGAIN"
  # Every numbered-db write entry opens the index bracket (ADR-0139 A1.1 row 3). Planted, the
  # inline lane and the parse stage write unbracketed: the store refuses the inline lane's
  # JSON.SET `NoBracket` at its admit (ADR-0223 D13), and the census leg names the entry.
  "inf_canary_entry_skips_bracket m45-backfill inline-entry:"
  # The end of stream keeps the parser and answers what was read before it (ADR-0196 A1.1).
  # Planted, it closes the slot at once, and the half-closed client misses its replies: one row
  # with the last chunk and the FIN in one reap, one behind a held reply.
  "inf_canary_eof_closes_at_once m0-capacity half-close-unanswered --close-leg half-close-eof-with-data"
  "inf_canary_eof_closes_at_once m0-capacity half-close-unanswered --close-leg half-close"
  # The equivalence run with no statement sent: its trees compared alone. The row names the
  # count.
  "inf_canary_equiv_vacuous m45-index-equiv probes_sent"
  # An `always` write whose verdict is an error reply leaves at once, not gated (ADR-0177 D6).
  # Planted, the error waits as a verdict for the next record's `seq`, and so for the hold.
  "inf_canary_error_reply_gated m0-capacity error-held --close-leg gated-error"
  # An index holds every match of its path. Planted, the engine's evaluator steps over an array's
  # last element: maintenance and the walk agree with each other, and the truth's own evaluator
  # derives the row the trees lack.
  "inf_canary_eval_drops_last_element m45-backfill db0-tree:"
  # A cell tells the node of a mark it sets and not of one it clears (ADR-0263 D3): with every
  # write covered `INFO`'s age is not 0 and grows.
  "inf_canary_everysec_age_unpublished m2-everysec-slow-disk everysec-age-at-rest --seed 0x1"
  # ADR-0154 D4, read by the timers whatever syncs the log: the everysec owner is armed at
  # every step between hold episodes. Planted, the tick runs once and the cell holds none
  # armed from its first delivery on; the DURABILITY row's audit reads the same plant.
  "inf_canary_everysec_no_successor m2-fill-tick everysec-unarmed"
  # Two everysec ticks of three owe nothing, so a write of a segment that fills slowly waits up
  # to three periods for its flush: past ADR-0263 D1's bound, which the harness computes from the
  # disk's own flush and write. No reply and no cut after the flush shows it.
  "inf_canary_everysec_tick_owes_every_third m2-everysec-slow-disk everysec-age-over --seed 0x2"
  # The guard halves held to the registry's lanes (ADR-0143 A1.3): P2, every registry form at
  # three arity points, every built state, every lane. Planted, the owner's half reads no
  # dropped namespace, and a form a registry lane refuses there runs.
  "inf_canary_exec_guard_skip crate-test inf-server lib the_guard_halves_answer_as_the_old_lanes P2 differs outside KNOWN:"
  # The executor's drop drops every live future in place and resumes past one whose drop
  # unwinds, then closes, frees and releases as it would have. Planted, the drop stops at that
  # future, and the slabs are freed under the live futures after it.
  "inf_canary_executor_drop_stops_at_unwind crate-test inf-runtime test:executor the_executors_drop_resumes_past_an_unwinding_drop drop-unwind-stopped"
  # The documents a scan of the cells meets are those the wire counts. Planted, `EXISTS` answers
  # a document's key absent, and the trees, right by the scan alone, tell nothing of it.
  "inf_canary_exists_misses_documents m45-index-equiv equiv-docs: --sweep 96 --seed 0xD5EE0000"
  # EXPIRE and PERSIST carry their document: nothing is admitted, so a B lowered since it was
  # stored refuses neither (ADR-0223 D5, D15). Planted, the document is measured at B.
  "inf_canary_expire_measured crate-test inf-store test:index_maint_meter expire_and_persist_leave_every_index EXPIRE refused under a lowered B"
  # `INF.QL EXPLAIN` renders the program bytes a leg of the statement carries, never a second
  # derivation (ADR-0238 D2), read at a peer's leg arm. Planted, it renders the decoded access
  # re-encoded with its residual dropped.
  "inf_canary_explain_from_ast crate-test inf-server lib explain_is_what_a_leg_runs range: EXPLAIN is not the program a leg ran"
  # The simulated ring ends an extent's close one entry after its push (ADR-0261 D5). Planted, in
  # the same one.
  "inf_canary_extent_close_same_entry crate-test inf-sim/dst test:tier_ops an_extents_close_ends_an_entry_after_its_push an extent's close ended in its own entry"
  # A name is proved by a sync pushed after it was made (ADR-0261 D5). Planted, by any.
  "inf_canary_extent_name_any_sync crate-test inf-log lib a_unit_ends_once_with_nothing_out_in_every_order a receipt before its name's sync"
  # A write and its linked barrier are both reaped before the close (ADR-0261 D5). Planted, a
  # failed write closes the descriptor its barrier names.
  "inf_canary_extent_pair_reaped_half crate-test inf-log lib a_unit_ends_once_with_nothing_out_in_every_order a close beside an operation"
  # A replayed reference finds its extent's parked death by id (ADR-0220 D20: registering takes
  # the id off the queues). Planted, it walks every parked death, k²/2 looks for k overwrites.
  "inf_canary_extent_park_walk crate-test inf-store lib a_revival_finds_its_parked_death_without_a_walk a revival walked the parked deaths"
  # A blob's reference moves with its record's copy (ADR-0220 D16). Planted, compaction leaves it
  # at the old address, whose death frees an extent a live key names: the harness's own look at
  # each reclaimed extent, before its file goes. Four seeds, since one in eight or so moves no blob.
  "inf_canary_extent_ref_stays m4-recovery model-live --sweep 4 --seed 0x4"
  # A unit is free once its close ended (ADR-0261 D5). Planted, it is at the close's push.
  "inf_canary_extent_unit_free_at_close crate-test inf-log lib a_unit_ends_once_with_nothing_out_in_every_order a close was out"
  # A negative `f64` sorts below a smaller one (ADR-0074 D2). Planted, its key keeps its
  # magnitude's order, and every oracle that shares the encoder agrees with the tree.
  "inf_canary_f64_key_order m45-index-equiv equiv-tree: --sweep 96 --seed 0xD5EE0000"
  # A fetch reads one record (ADR-0237 D8.5): its reply's reader refuses a page whose frontier
  # or item is at another position than the record it named. Planted, such a page passes.
  "inf_canary_fetch_reply_off_record crate-test inf-fabric lib a_fetch_reply_is_one_record_at_its_position_under_a_closed_end right: Err(FetchOffRecord)"
  # ADR-0063 D3: a refused write is remembered while a file holds the bytes it needs. Planted, a file
  # above the head, which the budget holds in memory (ADR-0053 D1), counts as none: the refusal is
  # forgotten, the head rests, and the owner is told that nothing is left to give.
  "inf_canary_file_in_memory_called_nothing crate-test inf-store test:tiered_residency a_refused_write_has_the_head_pass_the_file_that_holds_its_bytes FORGOTTEN"
  # A frame that a client waits for is written at once, also where its plan says nothing of it
  # (ADR-0277 D3). Planted, the fill hold does not ask: for a sync that waits for the flush
  # that is out, and an `always` write waits for fill; for a writer the staging buffer had no
  # room for, and it does; for the closed window of the writers with extents, and they do.
  "inf_canary_fill_holds_a_due_frame crate-test inf-sim lib durable::fill_hold::a_frame_an_always_write_waits_for_is_not_held_for_fill awaited-frame-held"
  "inf_canary_fill_holds_a_full_buffer crate-test inf-sim lib durable::fill_hold::a_frame_a_writer_waits_to_drain_is_not_held_for_fill full-buffer-held"
  "inf_canary_fill_holds_a_refused_document crate-test inf-sim lib durable::fill_hold::a_frame_a_document_was_refused_for_is_not_held_for_fill refused-document-held"
  "inf_canary_fill_holds_an_extent_window crate-test inf-sim lib durable::fill_hold::a_frame_large_values_wait_for_is_not_held_for_fill extent-window-held"
  # A JSONPath filter's verdict is the predicate VM's, every test's work on the command's
  # meter, and no persisted program holds the filter op (ADR-0246 D1, D3). Planted: a second
  # evaluator judges `<` as `<=`; a test's fuel goes uncharged; a test runs uncapped; a
  # filter write logs a delta of its path with each filter read as `*`; replay admits `0x08`.
  "inf_canary_filter_delta crate-test inf-server lib a_filter_write_logs_its_full_image"
  "inf_canary_filter_delta crate-test infinityd test:json_filter filter_writes_read_back_as_written_after_a_restart"
  "inf_canary_filter_fuel_uncapped crate-test inf-server lib a_test_past_the_fuel_cap_refuses_the_command"
  "inf_canary_filter_fuel_uncapped crate-test infinityd test:json_filter the_fuel_cap_answers_alike_on_both_surfaces"
  "inf_canary_filter_op_persisted crate-test inf-doc test:path_filter a_persisted_filter_op_is_refused"
  "inf_canary_filter_op_persisted crate-test inf-store test:doc_durability replay_refuses_a_delta_whose_program_holds_a_filter"
  "inf_canary_filter_second_evaluator crate-test infinityd test:json_filter filter_verdicts_agree_on_three_surfaces"
  "inf_canary_filter_uncharged crate-test inf-server lib a_filter_row_answers_at_its_own_charge"
  # The first poll runs in its class's spare, in its slot, where every later poll and the drop
  # find it (ADR-0194 D1's note), and a wake it raises is kept. Planted, the cell moves to another
  # slot of its class at the task's next activation, and the future reads a second address.
  "inf_canary_first_poll_off_slot crate-test inf-runtime test:executor the_first_poll_runs_in_its_slot_and_keeps_its_wake first-poll-moved"
  # A first poll that unwinds hands the spare's handle to its task's header, so the executor's
  # drop drops its future in place, and the next first poll makes another slot its spare.
  # Planted, the spare keeps the handle and the header has none: nothing counts the task, and
  # the executor's drop never reaches its future.
  "inf_canary_first_poll_unwind_unowned crate-test inf-runtime test:executor a_first_poll_that_unwinds_holds_its_slot_until_the_drop first-poll-unwind-unowned"
  # Planted, a Pending first poll leaves its header Idle and unlinked, and the wake it raised is
  # lost.
  "inf_canary_first_poll_wake_dropped crate-test inf-runtime test:executor the_first_poll_runs_in_its_slot_and_keeps_its_wake first-poll-wake-lost"
  # A flushing publisher's own frames ride its publish's reply (ADR-0101 D4): the defer branch
  # comes before the flushing slot's answer. Planted, the answer comes first, and the own
  # message is dropped.
  "inf_canary_flushing_drops_own_frame crate-test inf-server lib own_frame_rides_reply_after_protocol_error own-frame-dropped"
  # An immediate close (`CLIENT KILL`, the output cap, `timeout`) of a flushing slot runs its
  # queue to its end, unanswered (ADR-0123 A2 rule 3). Planted, the close drops the queue: a
  # half-closed slot's and a marked slot's queued `SET` and `INCR` never run.
  "inf_canary_flushing_kill_drops_queue crate-test inf-server lib a_kill_of_a_half_closed_slot_runs_its_queue_unanswered flushing-kill-queue-unrun"
  "inf_canary_flushing_kill_drops_queue crate-test inf-server lib a_kill_of_a_marked_slot_runs_its_queue_unanswered flushing-kill-queue-unrun"
  # A flushing slot is written no message published after its mark (ADR-0196 D4). Planted, the
  # delivery writes into it, and a message follows the subscriber's +OK.
  "inf_canary_flushing_takes_delivery m0-capacity push-after-quit --close-leg quit-subscriber"
  # A command behind its connection's own in a tiered namespace goes while more than half of the
  # pair's credits are free (ADR-0255 D3). Planted, it goes while one is, and eighty pipelines
  # of SETRANGE, which only the owner can size, hold them all beside the victim.
  "inf_canary_follower_takes_all m4-extent-window peer-victim-held --window-leg peer-credits"
  # The gate's eviction of a written key marks both of its runs dead (ADR-0223 D4), since
  # its hook took both trees' entries. Planted, the holders' run alone: the building tree
  # keeps none of the key's entries after a SET of the same value.
  "inf_canary_forget_one_range crate-test inf-store test:index_maint_meter the_gate_s_eviction_of_a_written_key_forgets_both_runs the evicted key's entry stays"
  # A frame that may name an extent waits for its directory's names (ADR-0261 D4). Planted, for
  # the extent's own barrier alone.
  "inf_canary_frame_before_attach_syncs crate-test inf-sim/dst lib boot_order::attach::a_first_extents_answer_waits_for_its_directorys_names ANSWERED BEFORE ITS DIRECTORY'S NAMES"
  # A data directory on overlayfs is refused before any lock (ADR-0222 D6). Planted, it passes.
  "inf_canary_fs_check_skipped crate-test inf-server lib overlayfs_alone_is_refused_of_the_file_systems overlayfs is refused"
  # A full device refuses a write in place too: the next boot appends it (ADR-0063 D1's deviation).
  # Planted, it is let in, and its log grows with no checkpoint to end it.
  "inf_canary_full_device_lets_in_place crate-test inf-sim lib a_full_device_refuses_a_write_in_place_too LET IN ON A FULL DEVICE"
  # A tiered table with no byte left of its budget lets a write in place in, which takes none
  # (ADR-0063 D1). Planted, every write is asked ahead of its placement, and the newest keys are
  # refused for good.
  "inf_canary_full_refuses_in_place crate-test inf-sim lib a_full_budget_lets_a_write_in_place_in REFUSED IN PLACE"
  # The flush crosses a sealed-dead hole and the filed end with it. Planted, the filed end stays at
  # the last span, so a region that begins behind the hole is never cut for a refused write.
  "inf_canary_gap_left_unfiled crate-test inf-store test:tiered_disk_rooms a_region_that_begins_at_the_rings_top_is_cut_for_a_refused_write FULL FOR GOOD"
  # A segment's first frame that does not continue the prefix is a gap (ADR-0243 D6). Planted,
  # continuity ends with its segment, so a cut that takes a sealed segment's last frame and keeps
  # the next one's first serves the later write without the earlier.
  "inf_canary_gap_replayed crate-test inf-sim lib a_frame_lost_at_a_segments_end_ends_the_prefix NOT A PREFIX"
  # A fabric holder whose waiter drops waits, Orphaned, for its request's one completion, so no
  # completion finds a later occupant (ADR-0177 D4). Planted, it frees at the drop. The crate test
  # polls a wait to Waiting, drops it and counts the holders beside the key it kept. The scenario
  # reaches the row from the wire: a fan of reads answers at its first failed leg and drops the
  # rest, so a namespace KEYS whose first peer lacks the namespace drops the held peer's wait
  # with its request out; planted, the late reply finds the slot at its next generation, and the
  # report reads the stale completion.
  "inf_canary_gate_frees_on_drop crate-test inf-runtime lib an_orphaned_holder_frees_at_its_late_completion orphan-freed-at-drop"
  # An op's pair charge lies at its holder's index until its first outcome drains (ADR-0249 D7).
  # Planted, the holder a dropped wait frees is minted again over the charge that stands.
  "inf_canary_gate_frees_on_drop crate-test inf-server lib a_dropped_waits_index_is_not_minted_again_over_its_charge freed while its op's charge stands"
  "inf_canary_gate_frees_on_drop m0-capacity gate-stale --close-leg orphan"
  # The fabric gate's holders are resident from its build (ADR-0177 D8 with A1), billed by the
  # idle row. Planted, the gate is built over 2 H: the idle node's resident memory a cell rises
  # by H x s_h, 83,076 x 48 B at 4 cells, over the idle-resident tool's 256 KiB control a cell.
  # The bytes are that product at the stride the plane's layout test prints; a stride that
  # moves moves them with it.
  "inf_canary_gate_holders_doubled binary idle-resident IDLE-RESIDENT-OVER --plant-bytes-cell 3987648 --control-bytes-cell 262144 --plant-row fabric-gate-holders"
  # A fabric reserve takes one of its task's units, so a fan wider than 32 legs runs in windows
  # and the share's fans stay within the gate's holders (ADR-0177 D4). Planted, it grants
  # without a unit: a subscription's deltas, which take no receiver beside it (ADR-0249 D8),
  # hold a holder each until the last is sent, and the gate fills.
  "inf_canary_gate_units_unbounded m0-capacity gate-full --close-leg fan"
  # The gated task publishes an `always` verdict only once the owner's fsync watermark covers
  # its record (ADR-0177 D3). Planted, it publishes every filled front, so a remote `always`
  # write is acknowledged before it is durable and the power cut loses it. The lane seed's cut
  # meets no such ack; this named seed's does.
  "inf_canary_gated_ignores_watermark m2-durable DURABILITY --seed 0xd5ee007b"
  # The same plant on a peer's credits' worth of remote `always` writes while the owner's
  # fsync is held: no barrier completes, so at every seed the acks are read under the hold.
  "inf_canary_gated_ignores_watermark m0-capacity acked-under-hold --close-leg gated-hold"
  # The `gated` task is one task of its cell, made at plane start before the cell serves; its
  # class's one slot is full at assembly (ADR-0177 D2). Planted, plane start makes a second, and
  # the class refuses it there.
  "inf_canary_gated_pump_extra m0-smoke gated-tasks-full-at-assembly"
  # A verdict settled behind one of a later record takes that record's `seq` (ADR-0255 D6), so
  # its origin's deque stays in `seq` order. Planted, it keeps its own.
  "inf_canary_gated_seq_unordered crate-test inf-server lib a_verdict_settled_behind_a_later_record_waits_for_both gated-seq-unordered"
  # Its slot is taken there, after the apply's reads (ADR-0255 D6). Planted, it opens before them:
  # a DEL waits for a cold read in its lane, another connection's write opens a second.
  "inf_canary_gated_slot_before_read crate-test inf-sim lib a_cold_read_in_a_lane_holds_no_verdict_of_another second-open-slot"
  # GETDEL answers the value its delete ends. Planted, it answers the one its resolve copied,
  # which a write in place has replaced during the read of a shadow twin.
  "inf_canary_getdel_value_kept crate-test inf-server lib getdel_answers_the_value_its_delete_ends an acknowledged value was deleted unread"
  # ADR-0266 D1: a longer value adds live bytes, and is asked by the line of new keys. Planted, any
  # write of a held key is a rewrite.
  "inf_canary_growth_as_a_rewrite crate-test inf-store test:tiered_disk_rooms a_rewrite_out_of_the_region_goes_on_where_a_new_key_does_not a longer value adds bytes"
  # A lost index bracket closes its indexes at its guard's exit, before any other begin (ADR-0139
  # A1.1). Planted, the exit does not look, and the loss waits for the store's next begin.
  "inf_canary_guard_exit_misses crate-test inf-store test:index_prospect a_lost_bracket_closes_at_its_exit_and_reopens_when_its_rebuild_walks the guard's exit closed"
  # A subscriber counts as a receiver until the server reads its end of stream (ADR-0196 A1.2).
  # Planted, an end of stream does not end the count, so a half-closed one is counted.
  "inf_canary_half_closed_counted crate-test inf-server lib half_closed_subscriber_not_counted count-after-eof"
  # A submitting turn's entries made only to reap are no submits of the L3 ratio (ADR-0276 D1).
  # Planted, they count, and a turn of one submit reads 32 SQEs a submit for its 128.
  "inf_canary_harvest_counted crate-test inf-runtime test:reactor a_turns_harvests_are_no_submits one submit, and four entries that reaped"
  # A key's hash tag is found by words of eight bytes. Planted, a `{` in a word's last byte is
  # passed over, and the whole key is hashed.
  "inf_canary_hashtag_skips_a_word crate-test inf-foundation lib a_keys_slot_is_the_same_by_words_as_by_bytes a tag missed"
  # A finished task's slot is freed only when no waker names its header: it stays Retired
  # until that waker's drop (ADR-0177 D2). Planted, it is freed under a clone, and the stale
  # clone wakes the next task; the second row reaches the plant on a first poll Ready, the fast
  # arm, where the escaped clone must keep the finished task Retired.
  "inf_canary_header_reused_with_wakers crate-test inf-runtime test:waker_threads a_retired_slot_is_never_reused_while_a_waker_names_its_header no stale clone activates the new occupant"
  "inf_canary_header_reused_with_wakers crate-test inf-runtime test:executor escaped_waker_clone_on_fast_path_is_harmless the escaped clone keeps the finished task Retired"
  # An ordered map's suffix heap, against its model: a block is rounded up to a power of two; a
  # free takes any length at its address; a free takes a block that is free already; an acquire
  # leaves the list heads to the first draw after it; the trim mark counts spares under a live
  # last chunk; a block that merges with the one before it keeps its first tag; a free merges
  # with no neighbour; a draw takes its free block whole. Each test replays the operation of the
  # model's property, at the shipped sizes.
  "inf_canary_heap_blocks_power_of_two crate-test inf-store lib one_length_holds_its_blocks_alone B an entry past its suffix"
  "inf_canary_heap_free_ignores_length crate-test inf-store lib a_free_of_another_length_is_refused 32 B were freed as"
  "inf_canary_heap_free_unchecked crate-test inf-store lib a_second_free_is_refused a free block was freed again"
  "inf_canary_heap_heads_late crate-test inf-store lib an_owned_draw_makes_no_allocator_call an owned draw called the allocator"
  "inf_canary_heap_mark_counts_pinned crate-test inf-store lib a_spare_under_a_live_last_chunk_is_pinned a heap no step can trim is marked"
  "inf_canary_heap_merge_keeps_tag crate-test inf-store lib a_block_that_merged_backward_is_not_freed_again a merged block was freed again"
  "inf_canary_heap_merge_skipped crate-test inf-store lib freed_neighbours_are_one_block two freed neighbours serve a request of their sum"
  "inf_canary_heap_never_splits crate-test inf-store lib a_draw_is_its_requests_size a draw leaves the rest of the block it was cut from"
  # ADR-0053 D1: two more reasons the head follows the flush. Planted, the budget alone moves it: a
  # disk past its line keeps the dead bytes of every file the budget holds (ADR-0059 D1), and a long
  # write waits for good (ADR-0257 D4).
  "inf_canary_held_head_deaf_to_disk crate-test inf-store test:tiered_residency a_pressed_disk_takes_the_files_the_budget_would_hold the head stands on a pressed disk"
  "inf_canary_held_head_deaf_to_disk crate-test inf-sim lib a_head_far_behind_the_flush_meets_a_checkpoint_a_cut_and_a_pressed_disk the head's step on a pressed disk"
  "inf_canary_held_head_deaf_to_need crate-test inf-store test:tiered_residency a_long_write_finds_room_under_a_budget_that_is_not_full rests below"
  # ADR-0053 D1: what the budget holds behind the flush is on the disk, so a writer has its room
  # whatever the device does. Planted, the head waits for the flush round in flight, which on a
  # device that answers no barrier does not end.
  "inf_canary_held_head_waits_for_the_round crate-test inf-sim lib a_device_that_stands_still_refuses_no_write_for_what_the_budget_holds HELD-FROM-A-WAITING-WRITER"
  # The hold a boot mints is the description of the directory it locked, so its rings keep the
  # lock (ADR-0222 D1, D3). Planted, the hold is another open of the directory, with no lock on
  # it: the fourth ring of a killed node keeps nothing.
  "inf_canary_hold_other_description crate-test inf-server lib a_hold_alone_keeps_the_directory_locked_until_it_drops the hold alone keeps the directory locked"
  "inf_canary_hold_other_description crate-test infinityd test:owner_hold a_killed_nodes_directory_stays_locked_until_its_last_ring_is_gone the directory is free with"
  # The gate's hook that parks the bracket's builder cuts its share in the same call (ADR-0223
  # D17). Planted, the share leaves uncut, and a move asks the parked build's tree.
  "inf_canary_hook_park_keeps_share crate-test inf-store test:index_maint_meter a_hook_parked_build_leaves_the_bracket refused for a parked build's tree"
  # ADR-0216 D2, D4, D8, D20: the writer's index book, a plant a rule, each
  # judged by the property it breaks.
  # A delta that names a value other than its counter's next is accepted (ADR-0216 D4).
  "inf_canary_hook_skips_noted crate-test inf-store test:index_maint_meter the_gate_s_hook_reaches_a_noted_build the evicted key's entry stays in a noted build"
  # ADR-0063 D5: a refused write asks for bytes until they are back. Planted, a turn with nothing to
  # take forgets it beside emptied files: under 7/8 nobody then asks for the landing.
  "inf_canary_idle_forgets_refusal crate-test inf-store test:tiered_diskfull a_refused_write_is_remembered_until_the_emptied_files_are_gone FORGOTTEN"
  "inf_canary_idx_accepts_not_next crate-test inf-store test:index_book a_delta_names_the_counters_next_or_is_refused writer.next_only"
  # A declaration delta's verdict is answered before its META swap returns (ADR-0189 D2).
  "inf_canary_idx_answer_before_swap crate-test inf-server lib a_verdict_is_answered_over_a_durable_payload writer.ack_after_swap"
  "inf_canary_idx_answer_before_swap m45-ambient amb-landing: --sweep 16 --seed 0xD5EE0100"
  # A readiness delta over a Declared record is dropped (ADR-0216 D20).
  "inf_canary_idx_backfilling_only crate-test inf-store test:index_book readiness_is_applied_from_declared_and_from_backfilling writer.readiness_outcome"
  # A boot reads the index counters back from the records: a retired pair is issued again.
  "inf_canary_idx_boot_counters_from_book crate-test inf-store test:index_book a_boot_keeps_the_payloads_counters writer.pair_never_reused"
  # The same plant across a power cut: the CREATE after the boot takes a pair META named before.
  "inf_canary_idx_boot_counters_from_book m45-ddl-cut pair-reused: --sweep 96 --seed 0xD5EE0000"
  # A Create is admitted past 64 records, over a name in use, and on no live namespace (D2).
  "inf_canary_idx_cap_unchecked crate-test inf-store test:index_book the_book_holds_sixty_four_records writer.cap_holds"
  # A confirmed readiness delta counts stale (ADR-0216 D20).
  "inf_canary_idx_confirmed_counts_stale crate-test inf-server lib only_an_applied_delta_writes_and_only_a_dropped_one_is_stale writer.stale_counted"
  # A confirmed readiness delta writes META.
  "inf_canary_idx_confirmed_writes crate-test inf-server lib only_an_applied_delta_writes_and_only_a_dropped_one_is_stale writer.confirmed_writes_nothing"
  "inf_canary_idx_create_ignores_name crate-test inf-store test:index_book a_name_is_unique_in_its_namespace_and_free_at_retirement writer.name_unique"
  "inf_canary_idx_create_ignores_namespace crate-test inf-store test:index_book a_create_names_a_live_namespace writer.ns_live"
  # A payload carries the boot's counters, not the book's: no boot decodes it (D4).
  "inf_canary_idx_floors_not_covered crate-test inf-server lib a_payload_carries_the_books_counters writer.floors_cover"
  # The hint moves before its swap (D20).
  "inf_canary_idx_hint_before_swap crate-test inf-server lib the_hint_names_only_what_is_durable writer.hint_durable"
  # A namespace DROP leaves the hint at the ranks it moved (D20).
  "inf_canary_idx_hint_patched crate-test inf-server lib cell_0_goes_quiet_after_a_rank_shift cell 0 still sends on a quiet node"
  # A payload whose book names a namespace its section lacks is swapped: no boot decodes it (D11.4).
  "inf_canary_idx_payload_ns_unchecked crate-test inf-server lib a_payload_names_only_namespaces_it_holds writer.ns_live"
  # An expired record an index read meets is reaped after the read (ADR-0215 D5's gate);
  # planted, none is listed, so the record stays until the wheel reaches it.
  "inf_canary_idx_read_reaps_none crate-test inf-query test:leg an_expired_record_a_leg_meets_is_reaped_after_the_read the expired record met was reaped"
  # The same plant across four cells: a crossing leg that meets its cell's expired block reaps
  # none of it, so no cell's expire-on-read count moves in the crossing's step. The row names
  # that count, so the clause's other counts cannot catch it.
  "inf_canary_idx_read_reaps_none m45-ql-ttl crossings_reaped"
  # A readiness delta declares the pair it names, or acts past the generation it names (D20).
  "inf_canary_idx_readiness_creates crate-test inf-store test:index_book a_readiness_delta_ahead_of_its_create_is_dropped writer.readiness_inert"
  "inf_canary_idx_readiness_ignores_generation crate-test inf-store test:index_book a_readiness_delta_acts_on_the_exact_generation writer.readiness_outcome"
  # A Rebuild acts past the generation it names, or is refused from any state but Ready (D2).
  "inf_canary_idx_rebuild_ignores_old crate-test inf-store test:index_book a_rebuild_names_the_current_generation writer.rebuild_exact"
  "inf_canary_idx_rebuild_needs_ready crate-test inf-store test:index_book a_rebuild_is_accepted_from_every_state writer.verdict_table"
  # A refused delta moves the book.
  "inf_canary_idx_refusal_moves_state crate-test inf-store test:index_book a_refusal_moves_nothing writer.refusal_inert"
  # A refused declaration delta writes META (ADR-0216 D4: a refusal moves and writes nothing).
  "inf_canary_idx_refusal_writes crate-test inf-server lib a_refusal_moves_and_writes_nothing writer.refusal_inert"
  # A Retire acts by id, past the generation it names (D2).
  "inf_canary_idx_retire_by_id crate-test inf-store test:index_book a_retire_acts_on_the_exact_pair writer.retire_exact"
  # A legacy `Dropping` record is seeded (ADR-0216 D8).
  "inf_canary_idx_seed_keeps_dropping crate-test inf-store test:index_book a_legacy_dropping_record_is_never_seeded writer.dropping_not_seeded"
  # A boot does not derive the hint (D20).
  "inf_canary_idx_seed_skips_hint crate-test inf-server lib a_boot_derives_the_hint writer.hint_derived"
  # A payload keeps the boot's legacy `Dropping` records (D8).
  "inf_canary_idx_shape_keeps_dropping crate-test inf-server lib a_dropping_record_leaves_at_the_first_swap writer.dropping_removed"
  # An export's index section replaces the writer's book (ADR-0215 D3).
  "inf_canary_idx_snapshot_wins crate-test inf-server lib no_export_reaches_the_index_catalog writer.snapshot_inert"
  # The same plant under ADR-0216 D2's and D20's races, cut at every step and booted from the disk: each
  # race's barred record comes back.
  "inf_canary_idx_snapshot_wins crate-test inf-sim lib a_retired_index_stays_retired_through_every_cut writer.no_resurrect"
  "inf_canary_idx_snapshot_wins crate-test inf-sim lib an_index_never_declared_reaches_no_catalog_through_any_cut writer.no_phantom"
  "inf_canary_idx_snapshot_wins crate-test inf-sim lib a_rebuilt_index_keeps_no_old_generation_through_any_cut writer.no_resurrect"
  "inf_canary_idx_snapshot_wins crate-test inf-sim lib a_ready_index_rebuilt_keeps_no_old_generation_through_any_cut writer.no_resurrect"
  # The export re-seeds the dropped namespace's record: the writer stops before
  # the swap whose payload no boot decodes (ADR-0216 D11.4).
  "inf_canary_idx_snapshot_wins crate-test inf-sim lib a_dropped_namespace_keeps_no_index_through_any_cut the book names a namespace its payload lacks"
  # A dropped readiness delta counts nothing.
  "inf_canary_idx_stale_uncounted crate-test inf-server lib only_an_applied_delta_writes_and_only_a_dropped_one_is_stale writer.stale_counted"
  # A Create on a tiered namespace is accepted: no boot decodes its payload (D3, D11).
  "inf_canary_idx_tiered_accepted crate-test inf-store test:index_book a_create_on_a_tiered_namespace_is_refused the payload decodes at a boot"
  # A storm's write answers no error but those its row of the mix names. Planted, a `JSON.DEL` of
  # a path of an absent key is refused, where it answers none deleted.
  "inf_canary_json_del_absent_refused m45-index-equiv equiv-reply: --sweep 96 --seed 0xD5EE0000"
  # A kept builder leaves its bracket, by its own key's note at step 1 or the hook's park, with
  # its rows cut (ADR-0223 D17, D18). Planted, its rows stay.
  "inf_canary_kept_build_leaves_uncut crate-test inf-store test:index_maint_meter a_kept_builders_note_cuts_its_runs a kept builder left the bracket and holds a row"
  "inf_canary_kept_build_leaves_uncut crate-test inf-store test:index_maint_meter a_hook_parked_kept_builder_leaves_the_bracket a kept builder left the bracket and holds a row"
  # A kept builder's cap over one key is that key's own stop, noted (ADR-0223 D18). Planted, it
  # is the bracket's, and one key's DEL is refused.
  "inf_canary_kept_caps_one_key crate-test inf-store test:index_maint_meter a_kept_builders_own_key_stop_refuses_no_del the stop is its own key's"
  # A kept builder has no part in a removal (ADR-0223 D18). Planted, it takes a holder's at step 1,
  # and its own key's stop degrades the holder or refuses the DEL.
  "inf_canary_kept_holds_removals crate-test inf-store test:index_maint_meter a_kept_builders_own_key_stop_refuses_no_del or the holder degraded"
  # A kept builder's stop on a cap's sum over several keys is the bracket's and refuses (ADR-0223
  # D18). Planted, it is noted, and a DEL a holder refuses is admitted.
  "inf_canary_kept_noted_on_sums crate-test inf-store test:index_maint_meter a_kept_builders_sum_over_two_keys_refuses_their_del admitted where a holder refuses it"
  # A kept builder's rows are the held share's (ADR-0223 D18): a move stages them with the
  # holders'. Planted, its run is left out, and the target loses its entries.
  "inf_canary_kept_old_unheld crate-test inf-store test:index_maint_meter a_kept_builder_is_staged_with_the_holders a kept builder's entries missing at a"
  # The schedule property's RENAME under a kept builder (`move_carries`): planted, the
  # target lacks the builder's entry as the move commits, before any walk can add it.
  "inf_canary_kept_old_unheld crate-test inf-store test:index_maint_schedule a_schedule_keeps_every_index_state_judged a builder's entry missing at a"
  # Step 4 counts the kept that neither hold nor build (ADR-0223 D18). Planted, it counts none,
  # and a write a waiting served index cannot hold is admitted.
  "inf_canary_kept_uncounted crate-test inf-store test:index_maint_meter a_write_the_waiting_kept_cannot_hold_is_refused a served index parked by an accepted write"
  "inf_canary_kept_uncounted crate-test inf-store test:index_maint_meter step_4_counts_an_over_parked_kept_builder a write the Over-parked kept builder cannot hold was admitted"
  # A kept walking index is measured before the other kept (ADR-0223 D18). Planted, after them,
  # and it parks at a document the one it would strike shares.
  "inf_canary_kept_walker_last crate-test inf-store test:index_maint_meter a_kept_walker_is_measured_before_the_kept_it_strikes the kept walker parked"
  # A keyed wait dropped under its queue's hold keeps its slot until the hold is released
  # (ADR-0177 D4), so the hold reads that slot and no later occupant. Planted, the drop frees the
  # slot at once, and the gate holds one slot fewer than the model.
  "inf_canary_keyed_hold_frees_on_drop crate-test inf-runtime lib the_keyed_gate_holds_what_its_model_holds slots-held"
  # A dropped keyed wait takes its route and its stored waker in the same step (ADR-0177 D4).
  # Planted, the drop leaves both: the hold reads it waiting, the routes fill, and a gate of 8
  # answers full.
  "inf_canary_keyed_route_kept_on_drop crate-test inf-runtime lib a_dropped_keyed_wait_leaves_no_route route-kept-on-drop"
  # The kill sweep reads the clients' rows only while a mark is counted, so the count moves with
  # each mark. Planted, a kill is marked and not counted: no sweep looks, and the client that
  # `CLIENT KILL` answered 1 for lives on.
  "inf_canary_kill_mark_uncounted crate-test inf-server lib a_killed_client_is_closed_and_no_other kill-undone:"
  # ADR-0266 D2: a file that a landing gives up is on the disk until its unlink. Planted, the sums
  # have it gone at the landing, and a rewrite of the turns between is refused.
  "inf_canary_landing_ends_the_file crate-test inf-store lib no_room_of_the_rewrites_is_lost_between_a_landing_and_the_unlink READ TWICE"
  # The leg's reads are one more than the cell's lane tasks. Planted, a read
  # keeps its extent's file open past its command, so the sim disk reads more
  # files open for reading than commands in service.
  "inf_canary_lane_keeps_extent_open m4-extent-window extent-reads-over --window-leg peer"
  # A lane whose command waited for the device goes behind one that waits for a task (ADR-0255
  # D3). Planted, it keeps its task until it is empty, which sixteen pipelines never are.
  "inf_canary_lane_keeps_task crate-test inf-sim lib a_lane_gives_its_task_up_to_one_that_waits lane-kept-task"
  # A command that waits for staging room in a lane says nothing of its origin's pump. Planted, it says
  # that the pump runs, which had parked idle: nothing wakes it for the origin's next command.
  "inf_canary_lane_speaks_for_pump crate-test inf-sim lib a_wait_for_room_in_a_lane_leaves_its_origins_pump_alone pump-never-woken"
  # A command whose connection has a lane open joins it (ADR-0255 D1). Planted, the pump runs it:
  # a small write, a read and a count pass the blob write ahead of them.
  "inf_canary_lane_test_skipped crate-test inf-sim lib a_pipeline_around_a_blob_reads_as_on_one_cell pipeline-reordered"
  # A deadline's own millisecond still serves its record, at an index read and a point read
  # alike. Planted, the read's clock runs a millisecond ahead: a probe inside the deadline's
  # millisecond answers empty.
  "inf_canary_leg_expires_at_deadline m45-ql-ttl ql-point:"
  # A cell's leg frame is reserved at its bound when the plane is built and never grows: its
  # gauge reads the reserve before any leg and after the widest. Planted, the frame grows lazily.
  "inf_canary_leg_frame_unreserved crate-test inf-server lib the_leg_frame_retains_its_reserve_leg_after_leg a node that ran no leg"
  # A leg's page enters the merge only by its one constructor, which refuses a page out of T,
  # an item past its frontier, an open end with no frontier, and anything at or before the
  # position its leg was sought from (ADR-0141 D4). Planted, every page is admitted.
  "inf_canary_leg_page_unchecked crate-test inf-query test:merge_model a_leg_page_out_of_t_or_past_its_frontier_is_refused right: Err(OutOfOrder)"
  # A leg's match that does not fit while the leg holds an item is not consumed: the frontier
  # stays before it and the next page meets it (ADR-0141 D4). Planted, the frontier passes it.
  "inf_canary_leg_passes_unfit crate-test inf-query test:leg a_match_over_the_allowance_ends_the_leg_before_it F stays before the unfit match"
  # INF.QL paged under writes: an item whose version fails the residual is red at P1.
  "inf_canary_leg_residual_unjudged m45-ql-storm ql-serve:"
  # A leg passes an expired record under its entry as absent: TTL truth beats index staleness.
  # Planted, the expired record is served.
  "inf_canary_leg_serves_expired crate-test inf-query test:leg an_expired_record_is_passed_not_served the next millisecond it is absent"
  "inf_canary_leg_serves_expired crate-test inf-server lib a_peer_point_past_its_deadline_is_absent_at_the_read a document past its deadline: absent"
  "inf_canary_leg_serves_expired crate-test inf-server lib a_peer_point_judges_a_strings_deadline_before_its_type a string past its deadline: absent"
  "inf_canary_leg_serves_expired crate-test inf-server lib a_peer_stub_fetch_reads_its_own_member_at_the_reads_clock past its deadline at the read: absent"
  "inf_canary_leg_serves_expired crate-test inf-server lib an_own_cell_stub_fetch_reads_its_own_member_at_the_reads_clock own cell, past its deadline at the read"
  # The same plant across four cells: a crossing leg serves its cell's expired block at P1.
  "inf_canary_leg_serves_expired m45-ql-ttl ql-serve:"
  # A line not written stays in the count. Planted, a failed write counts as written.
  "inf_canary_line_lost_uncounted crate-test inf-runtime lib lines::tests::each_error_costs_one_line_and_counts_it LINE_LOST_UNCOUNTED:"
  # One thread writes standard error, and a line that cannot be written costs the node that line.
  # Planted, the thread that says a line writes it and ends where the write fails, as `eprintln!`
  # does: a stop ends undrained, and a cell whose checkpoint fails ends or waits.
  "inf_canary_line_on_caller crate-test infinityd test:stderr_lines a_stop_drains_whatever_its_standard_error BROKEN_STDERR_STOP:"
  "inf_canary_line_on_caller crate-test infinityd test:stderr_lines a_failed_checkpoint_line_costs_no_cell BROKEN_STDERR_CKPT:"
  # A thread stopped in its hand-over of a line holds no exit (ADR-0231 D3). Planted, the writer
  # sleeps in the channel, so every hand-over takes the channel's lock and holds it over its
  # wake: the node whose cell is stopped there never ends.
  "inf_canary_line_under_lock crate-test infinityd test:graceful_stop a_cell_held_in_its_hand_over_holds_no_exit HELD_HANDOVER_NO_EXIT:"
  # A wake that never comes costs no line: the writer's own sleep ends. Planted, a wake alone
  # ends it, and the bound's line is lost behind the one stopped wake.
  "inf_canary_line_wake_alone crate-test infinityd test:graceful_stop a_cell_held_in_its_hand_over_holds_no_exit HELD_HANDOVER_LINE_LOST:"
  # ADR-0248 D4, D5, D14: a listed name has a receiver on some cell, is listed once, and a page of
  # names is one bounded step that goes on by name; a page that fails is the reply's error.
  "inf_canary_live_counts_reserved crate-test inf-server lib a_reservation_is_not_listed live-window-listed: Pattern, frozen: true"
  # ADR-0247 A1: an entry restores onto a file longer than itself. Planted, it restores only onto
  # one of its own length, so the file a commit seals under load starts its life with no dead byte.
  "inf_canary_live_entry_equal_only crate-test inf-store test:tiered_recovery a_file_sealed_past_its_live_set_entry_restores_its_dead_bytes the entry's deaths and every byte past the entry"
  # The same plant in the DST: the byte oracle reads the published entry against the file, at a
  # seed that draws a longer one.
  "inf_canary_live_entry_equal_only m4-recovery LIVE-SET-LOST --seed 0x4"
  # ADR-0248 again: a page that fails, and a page of names.
  "inf_canary_live_failed_page_ends crate-test inf-server lib reply_outcome_live_leg_that_is_no_page_is_the_reply live-shortened"
  "inf_canary_live_merge_keeps_twins crate-test inf-server lib a_merge_lists_each_name_that_stands_once live-listed-twice"
  "inf_canary_live_merge_keeps_twins crate-test inf-server lib a_name_on_every_cell_is_listed_once live-listed-twice"
  "inf_canary_live_merge_keeps_twins m45-push-order channels.order --seed 3"
  "inf_canary_live_merge_keeps_twins m45-push-order numpat.bounds"
  "inf_canary_live_own_unlisted crate-test inf-server lib a_half_closed_asker_lists_itself live-own-missed"
  "inf_canary_live_own_unlisted crate-test inf-server lib a_walk_goes_on_by_name_past_a_change_of_its_set live-own-missed"
  "inf_canary_live_page_parks crate-test inf-server lib a_lists_own_pages_are_a_turn_apart live-page-parks"
  "inf_canary_live_page_whole crate-test inf-server lib a_page_visits_no_more_than_its_bounds live-page-unbounded"
  "inf_canary_live_page_yields crate-test inf-server lib a_lists_own_pages_are_a_turn_apart live-page-turns"
  "inf_canary_live_reads_index crate-test inf-server lib a_half_closed_subscriber_is_not_listed live-window-listed"
  "inf_canary_live_reads_index crate-test inf-server lib a_reservation_is_not_listed live-window-listed"
  "inf_canary_live_reads_index crate-test inf-server lib an_ended_name_is_not_listed_while_its_delta_waits live-window-listed"
  "inf_canary_live_reads_index crate-test inf-server lib channels_and_numpat_follow_numsub live-follows-numsub"
  "inf_canary_live_reads_index m45-push-order channels.bounds"
  "inf_canary_live_resume_inclusive crate-test inf-server lib every_page_of_names_is_listed_once live-listed-twice"
  # A replay's loaded tree is the tail's holder with no strict assert armed: cut after the
  # images, its tail may remove an entry it no longer holds (ADR-0223 D19). Planted, a loaded
  # tree is read as converged and the tail's removal asserts.
  "inf_canary_loaded_is_converged crate-test inf-store test:index_sidecar a_loaded_tree_takes_a_tail_it_already_holds a converged death removal finds its entry"
  # A loaded tree's stop in a replay discards every loaded tree (ADR-0223 D19). Planted, the
  # commit half's trip leaves them loaded, and they commit served.
  "inf_canary_loaded_stop_kept crate-test inf-store test:index_sidecar a_tail_trip_in_the_commit_half_discards_every_loaded_tree a loaded tree served after a stop in its tail"
  # So is a commit half whose diff walks an alias group past its bound, `Over`.
  "inf_canary_loaded_stop_kept crate-test inf-store test:index_sidecar a_tail_over_in_the_commit_half_discards_every_loaded_tree a loaded tree served after a stop in its tail"
  # A start and a writer take the wait their lock was given (ADR-0240 D2). Planted, each takes the
  # box-wide lock's: 300 s, which its test's own bound meets, and 120 s.
  "inf_canary_lock_waits_ignored crate-test infinityd test:node_lock a_foreign_exclusive_holder_times_a_start_out"
  "inf_canary_lock_waits_ignored crate-test infinityd test:node_lock the_writers_deadline_frees_what_it_took ASK_WAITED_THE_DEFAULT:"
  # The exact check of a document's record comes before the store has it (ADR-0221 D3 (b)).
  # Planted, one the buffer has no room for goes on: the store has it, the log does not.
  "inf_canary_log_doc_late_check_ignored crate-test inf-sim lib an_edit_100_bytes_under_the_buffers_size_recovers_behind_another_write write-not-recovered"
  # A document above the ring's estimate asks the space ahead of its exact check (ADR-0221
  # D3). Planted, it reads none and is staged past the exhaustion.
  "inf_canary_log_doc_skips_space crate-test inf-sim lib a_cell_out_of_log_space_refuses_every_writer_and_its_swap_reopens_it over the ring's estimate at the exhaustion answered +OK"
  "inf_canary_log_doc_skips_space crate-test inf-sim lib a_cell_out_of_log_space_refuses_the_writers_of_another_cell over the ring's estimate at the exhaustion answered +OK"
  # A write the fabric brings is judged as a local one (ADR-0221 D3). Planted, its refusal
  # for space is not heard, and the writes stage until one has no segment to wait for.
  "inf_canary_log_fabric_ignores_refusal crate-test inf-sim lib a_cell_out_of_log_space_refuses_the_writers_of_another_cell unanswered: SET"
  # The boot row skipped (ADR-0221 D3), the pool-wait class's ring as large as its segment.
  # A frame over three quarters of one meets the rotor waiting, and the rotation makes its
  # own next segment on the append path.
  "inf_canary_log_geometry_unchecked crate-test inf-sim lib a_frame_of_the_rings_most_strands_no_rotation POOL WAIT STRANDED A ROTATION"
  # A tiered write above an empty staging ring is refused (ADR-0221 D3). Planted,
  # `Oversized` answers `Full` to the tiered arms, so each of the four writers parks on a
  # release that never makes room.
  "inf_canary_log_oversized_parks crate-test inf-sim lib a_set_above_an_empty_ring_is_refused unanswered: SET of"
  "inf_canary_log_oversized_parks crate-test inf-sim lib a_shadow_write_above_an_empty_ring_is_refused unanswered: SET of"
  "inf_canary_log_oversized_parks crate-test inf-sim lib an_append_above_an_empty_ring_is_refused unanswered: APPEND of"
  "inf_canary_log_oversized_parks crate-test inf-sim lib an_mset_above_an_empty_ring_is_refused_before_its_first_pair unanswered: MSET of"
  # A boot removes the segments behind a loss from the last one back (ADR-0243 D6). Planted, it
  # starts at the first, so a cut keeps a log with one missing inside, which the scan refuses.
  "inf_canary_log_tail_cut_from_its_start crate-test inf-sim lib a_cut_inside_a_boot_over_a_hole_is_no_refusal BOOT REFUSED after a cut"
  # Past the exhaustion nothing is staged but a begin marker whose frame has a segment
  # (ADR-0221 D3). Planted, the tiered arms stage on.
  "inf_canary_log_writer_ignores_space crate-test inf-sim lib a_cell_out_of_log_space_refuses_every_writer_and_its_swap_reopens_it tiered SET at the exhaustion answered +OK"
  "inf_canary_log_writer_ignores_space crate-test inf-sim lib a_cell_out_of_log_space_refuses_the_writers_of_another_cell tiered SET at the exhaustion answered +OK"
  # A lost bracket stops the index its admit noted with its participating set (ADR-0223 D13).
  # Planted, the note is forgotten, and the pruned build walks on and converges over the loss.
  "inf_canary_loss_forgets_note crate-test inf-store test:index_maint_meter a_lost_bracket_s_noted_build_walks_again_and_parks_at_its_document the pruned building index converged over an unseen loss"
  # ADR-0058 A1.4: a file with nothing known dead may be half dead. Planted, the picker says that
  # nothing is left beside one it never counted: the refused write is forgotten and the alarm rises.
  "inf_canary_low_called_nothing crate-test inf-store lib a_table_under_pressure_waits_for_a_file_not_yet_counted NOTHING"
  # One meter a document state across its indexes (ADR-0223 D15). Planted, one meter an
  # evaluation, so 64 indexes each under B admit a state past it together.
  "inf_canary_maint_meter_per_eval crate-test inf-store test:index_maint_meter a_key_past_the_ceiling_is_refused_and_nothing_degrades the write past the meter or a cap is refused"
  # MAINTAIN takes a compaction or shadow read only by spending a slot of its class's room, and
  # counts a namespace the room cannot serve (ADR-0177 D2), which no simulated run reaches: every
  # life's census reads the count 0. Planted, the room reads short at every pass, and the
  # namespaces with shadow reads owed are paced.
  "inf_canary_maint_room_short m4-tiered maint-paced"
  # A write takes its document's old row out of a converged tree (ADR-0139 D2). Planted, the
  # bracket keeps every second one: a served tree holds rows of no document.
  "inf_canary_maint_skips_delete m45-ddl-cut tree-truth: --sweep 96 --seed 0xD5EE0000"
  "inf_canary_maint_skips_delete m45-index-equiv equiv-tree: --sweep 96 --seed 0xD5EE0000"
  "inf_canary_maint_skips_delete m45-ambient amb-cause: --sweep 96 --seed 0xD5EE0000"
  # The list ends at the durable watermark's segment (ADR-0221 D5). Planted, it runs through
  # the active one, whose name a cut can take.
  "inf_canary_manifest_lists_active crate-test inf-sim lib a_manifest_lists_the_durable_log the boot refused the list"
  "inf_canary_manifest_lists_active crate-test inf-sim lib a_manifest_lists_the_durable_log ckpt-list-owed"
  "inf_canary_manifest_lists_active crate-test inf-sim lib a_list_is_durable_where_it_is_staged ckpt-staged-owed"
  # The list reaches the image's end (ADR-0221 D5). Planted, it ends at the begin's segment.
  "inf_canary_manifest_lists_begin crate-test inf-sim lib a_manifest_lists_the_durable_log the list ends at"
  "inf_canary_manifest_lists_begin m2-durable ckpt-list-short --seed 0xD5EE0001"
  # The plane's mark ends the parser at once (QUIT's rule). Planted, it is a side flag beside a
  # live parser, and a SET reaped after a QUIT, while its +OK is unsent, runs.
  "inf_canary_mark_applied_late crate-test inf-server lib a_set_after_quit_does_not_run post-quit-ran"
  # A mark's park takes a struck bit (ADR-0223 A2 rule 1, D18). Planted, the strike outlives it,
  # and the walk's end counts a bit the mark took.
  "inf_canary_mark_counts_strike crate-test inf-store test:index_maint_meter a_mark_takes_a_struck_bit_and_the_walk_counts_none 1 for a bit a mark cleared"
  # The mark of a slot whose receive is disarmed pushes one RecvArm (ADR-0196 A1.3). Planted, it
  # pushes none.
  "inf_canary_mark_keeps_disarmed crate-test inf-server lib mark_rearms_a_disarmed_receive no-rearm-at-mark"
  # A mark replaces a loss's cause alone; any other first cause stands. Planted, a mark replaces any.
  "inf_canary_mark_overwrites_cause crate-test inf-store test:index_maint_meter a_mark_replaces_a_loss_alone read as"
  # A stop mark parks a walking copy at its read (ADR-0223 A2 rule 1). Planted, the walk goes on.
  "inf_canary_mark_spares_walking crate-test inf-store test:index_maint_meter a_mark_parks_a_walk_before_its_next_slice a slice walked after its copy's park by a mark"
  # A subscriber marked by `QUIT` whose stream is open still counts as a receiver, as Redis's
  # does (ADR-0196 D4, A1.2). Planted, the open stream reads as uncounted.
  "inf_canary_marked_slot_uncounted crate-test inf-server lib half_closed_subscriber_not_counted count-after-eof"
  # A holder's stop at step 1 on a pre-image is a refusal, nothing changed; only its spent
  # removal meter sweeps (ADR-0223 D15). Planted, a match cap's stop sweeps too: step 1's sweep
  # asserts that only a lowered removal start stops a holder, and a release build would apply
  # the rewrite, which the test's own assertion refuses.
  "inf_canary_match_cap_sweeps crate-test inf-store test:index_maint_meter a_pre_image_past_a_lowered_match_cap_is_refused a holder's removal stopped"
  # ADR-0058 A1.4: a chunk that will not read back is asked for eight times. Planted, for ever: the
  # cell reads a broken device without end, and a table under pressure waits for its count.
  "inf_canary_measure_asks_for_ever crate-test inf-store lib eight_bad_reads_of_a_chunk_pass_its_file_over_until_a_landing the next file has its turn"
  "inf_canary_measure_asks_for_ever crate-test inf-server lib a_chunk_that_never_reads_back_ends_its_files_measure FOR EVER"
  # ADR-0058 A1.4: a record that dies ahead of the scan is found dead by it. Planted, its death is
  # counted at once too, twice in all.
  "inf_canary_measure_counts_above crate-test inf-store lib records_that_die_under_a_measure_are_counted_once at step"
  "inf_canary_measure_counts_above m4-recovery MEASURE-DISAGREED"
  # ADR-0058 A1.4: a full queue says nothing about the file. Planted, it is a bad read, and a busy
  # cell passes over a file that reads well.
  "inf_canary_measure_counts_refused crate-test inf-server lib a_queue_kept_full_passes_no_file_over REFUSED"
  # ADR-0058 A1.4: the measure stands while a walk is out. Planted, it ends under one, and counts the
  # bytes of a settle that the walk's end counts again.
  "inf_canary_measure_ends_under_walk crate-test inf-store lib a_walk_stands_the_measure_still UNDER A WALK"
  "inf_canary_measure_ends_under_walk m4-recovery LIVE-SET-OVER-COUNT --seed 0xf"
  # ADR-0058 A1.4: a record that dies behind the scan was counted live by it. Planted, its death is
  # forgotten, and the scan ends beside a slot count it does not agree with.
  "inf_canary_measure_forgets_below crate-test inf-store lib records_that_die_under_a_measure_are_counted_once at step"
  "inf_canary_measure_forgets_below m4-recovery MEASURE-DISAGREED"
  # ADR-0058 A1.4: the first file read is the one with the greatest share of its records taken.
  # Planted, the one with the most bytes known dead: eight a record, however long they were.
  "inf_canary_measure_order_by_floor crate-test inf-store lib the_file_with_the_greatest_share_taken_is_measured_first ORDER"
  # ADR-0058 A1.4: the measure has every other turn. Planted, none while compaction has work: under
  # steady overwrites the files below half dead are never counted.
  "inf_canary_measure_waits_for_idle crate-test inf-store lib the_measure_has_every_other_turn_and_none_beside_a_refused_write WAITS"
  # A node of several cells has one memory board, with a data directory or without (ADR-0122).
  # Planted, it comes with the durable control alone, and `INFO memory` answers for a cell.
  "inf_canary_memory_board_durable_only crate-test infinityd test:memory_scope a_memory_only_node_answers_for_every_cell_on_every_connection memory-only: memory_scope of"
  # W's own cell resumes within W's entry, passing its alias group's records up to W.pk by full
  # primary key (ADR-0141 D2, D4). Planted, it seeks after the entry and the group's later
  # records are lost.
  "inf_canary_merge_own_cell_after crate-test inf-query test:leg ws_own_cell_resumes_within_its_group_after_its_record later record is read"
  # The model's legs honour the seek they are sent; planted, the own cell's After loses a group's
  # later records and the pages are not the naive answer.
  "inf_canary_merge_own_cell_after crate-test inf-query test:merge_model pages_concatenated_are_the_naive_answer the pages are the answer"
  # The merge emits nothing past the safe bound, the least frontier of the legs that ended on a
  # budget (ADR-0141 D4). Planted, every buffered item is under it, and the pages lose and repeat.
  "inf_canary_merge_past_safe_bound crate-test inf-query test:merge_model pages_concatenated_are_the_naive_answer the pages are the answer"
  # The same plant across four cells under writes: an untouched document emitted twice.
  "inf_canary_merge_past_safe_bound m45-ql-storm ql-untouched:"
  # And over typed ranges past one page, after a power cut's rebuild too.
  "inf_canary_merge_past_safe_bound m45-index-equiv equiv-probe: --sweep 96 --seed 0xD5EE0000"
  # A merge whose progress invariant breaks answers its typed `Stuck`, the statement's
  # error, never `Done`. Planted, the stuck arms close the page `Done`.
  "inf_canary_merge_stuck_closes_done crate-test inf-query test:merge_model a_step_before_the_stubs_answer_is_stuck assertion"
  # COPY's mini-bracket holds the cell's guard around its own begin and commit (ADR-0139 A1.1).
  # Planted, it begins with no guard, and the begin site's check finds it.
  "inf_canary_mini_skips_guard crate-test inf-store test:index_prospect a_copy_inside_an_open_bracket_is_refused_and_one_outside_is_admitted holds the cell's guard"
  # A cancel that missed its operation is asked again. Planted, the operation is left to itself and
  # holds its descriptor's socket.
  "inf_canary_missed_cancel_dropped crate-test inf-runtime/uring lib a_cancel_that_missed_is_asked_again unnamed-operation"
  # ADR-0257 D1: a move asks the bound of the settings in force. Planted, it asks this life's ring:
  # a record longer than the lowered window waits for room no flush makes, and is read each turn.
  "inf_canary_move_asks_the_ring crate-test inf-store lib a_move_asks_half_the_ring_of_the_budget_in_force a read moves none either"
  # A `RENAME` under a first build counts the moved state on the namespace's B (ADR-0227 D15's
  # move, rule 1). Planted, the count meets the ceiling: the build converges over a document it
  # and the holder hold past B, and the count's work bound sees the charges past B.
  "inf_canary_move_at_ceiling crate-test inf-store test:index_maint_meter a_move_counts_at_the_namespace_b a move's count charged"
  # The count takes the holders before the kept that wait (rule 1). Planted, in plain ordinal
  # order: a kept index of a lower ordinal spends the holder's share, the holder's stop ends the
  # count, and the build converges over a document it and the holder cannot hold.
  "inf_canary_move_count_ordinal crate-test inf-store test:index_maint_meter a_move_counts_the_holders_before_the_kept a kept index spent the holder's share"
  # No count where n × b is at most T or where the bracket's builder is kept (rules 1, 5).
  # Planted, the count is owed over any bracket.
  "inf_canary_move_counts_under_t crate-test inf-store test:index_maint_meter a_move_under_t_or_a_kept_build_counts_nothing a move counted under T"
  # A waiting kept index's stop is left out of the count (rule 4). Planted, it ends the count,
  # and the build converges over a document no served index holds beside it.
  "inf_canary_move_kept_stop_ends crate-test inf-store test:index_maint_meter a_move_the_build_cannot_hold_beside_any_kept_parks_it the build converged over a document no served index holds beside it"
  # A held role's stop notes nothing (rule 3). Planted, it notes the build, which parks for a
  # document the held cannot hold.
  "inf_canary_move_notes_past_held crate-test inf-store test:index_maint_meter a_kept_stop_in_a_move_leaves_the_build_walking the build parked for a document the held cannot hold"
  "inf_canary_move_notes_past_held crate-test inf-store test:index_maint_meter a_holder_past_b_ends_the_move_count the build parked for a document the held cannot hold"
  # ADR-0257 D4: a refused move waits without reading. Planted, it reads its record at each turn.
  "inf_canary_move_reads_then_asks crate-test inf-store test:tiered_room_need a_move_refused_room_reads_nothing_until_the_head_is_there it read its record again before it had room"
  # A held role's stop refuses nothing (rule 3). Planted, it refuses the `RENAME`.
  "inf_canary_move_refuses_held crate-test inf-store test:index_maint_meter a_kept_stop_in_a_move_leaves_the_build_walking the move refused"
  "inf_canary_move_refuses_held crate-test inf-store test:index_maint_meter a_holder_past_b_ends_the_move_count the move refused"
  # A skip puts the sums back where they stood (rule 4). Planted, the skipped index's partial
  # entries stay on the sums and note the build at the entry cap.
  "inf_canary_move_skip_keeps_sums crate-test inf-store test:index_maint_meter a_skipped_kept_index_spends_nothing_and_keeps_its_bit a skipped index's partial entries noted the build"
  # A skip goes on from where the count stood (rule 4). Planted, the count begins again without
  # the skipped index: the holders are paid again, past the count's work bound on one row and
  # past one walk an index on the other.
  "inf_canary_move_skip_recounts crate-test inf-store test:index_maint_meter a_skipped_kept_index_spends_nothing_and_keeps_its_bit a move's count charged"
  "inf_canary_move_skip_recounts crate-test inf-store test:index_maint_meter two_skips_spend_within_their_line the count began again"
  # A skip puts the meter back where it stood (rule 4). Planted, the meter stays spent, and the
  # build is noted for a document it holds beside the rest.
  "inf_canary_move_skip_spends crate-test inf-store test:index_maint_meter a_skipped_kept_index_spends_nothing_and_keeps_its_bit the build parked for a document it holds beside the rest"
  "inf_canary_move_skip_spends crate-test inf-store test:index_maint_meter two_skips_spend_within_their_line the build parked for a document it holds beside the rest"
  # A skip takes no bit (rule 4). Planted, it clears the skipped index's *kept*, and a write the
  # holders and it cannot hold is admitted.
  "inf_canary_move_skip_strikes crate-test inf-store test:index_maint_meter a_skipped_kept_index_spends_nothing_and_keeps_its_bit a write the skipped index cannot hold admitted"
  # No unlogged copy lands at the tail under a checkpoint's walk (ADR-0260 D8): the walk leaves
  # out what lies above its cut, and no log holds the copy. Planted, the right to move one is
  # given out under a walk: the boot loses the keys of a chunk that came back there, and a cold
  # read promotes; the recovery simulator loses a key at the boot.
  "inf_canary_move_under_turn crate-test inf-sim lib a_compaction_read_that_spans_a_walks_begin_moves_nothing_under_it a record moved under the walk"
  "inf_canary_move_under_turn crate-test inf-store test:tiered_compaction a_chunk_back_under_a_walk_moves_nothing_and_its_scan_goes_on_after keys the boot of the walk's checkpoint lost"
  "inf_canary_move_under_turn crate-test inf-store test:tiered_promotion promotion_skips_under_walk_pin_and_retries the walk pin vetoed the second touch"
  "inf_canary_move_under_turn m4-recovery never-none --seed 0x1"
  # A `RENAME` under a first build counts the moved state for it (rule 1). Planted, the count
  # returns at once: the build converges over the moved document, and a served index parks at
  # its own walk; the schedule's judge sees the build converge where its count was owed.
  "inf_canary_move_unmeasured crate-test inf-store test:index_maint_meter a_move_under_a_build_keeps_the_served_index parked a served index"
  "inf_canary_move_unmeasured crate-test inf-store test:index_maint_schedule a_schedule_keeps_every_index_state_judged a builder converged over a moved document it was not counted for"
  # A write that moved a record states no marker of the place it left, which a
  # checkpoint names: a replayed DEL leaves that name, and the key reads it.
  "inf_canary_moved_drops_marker crate-test inf-sim lib a_key_moved_off_the_place_a_checkpoint_names_is_not_read_there_again a moved key reads its old value"
  # An MSET is judged whole before its first pair (ADR-0255 D2). Planted, each pair is judged as it
  # is written: the lane applies again a pair another connection overwrote.
  "inf_canary_mset_judged_at_pair crate-test inf-sim lib an_mset_leaves_its_pump_before_its_first_pair mset-pair-twice"
  # The multishot accept starts at 6.15 (ADR-0179 A1.1): earlier kernels lose the socket of an
  # accept that ends at a full completion queue. Planted, it starts at 5.19.
  "inf_canary_multishot_accept_early crate-test inf-runtime/uring lib the_multishot_accept_starts_at_six_fifteen multishot accept below 6.15"
  # A named reservation dropped unpublished advances its slot's generation (ADR-0194 D1 with
  # A2), so the handle it named names no later occupant. Planted, the drop keeps the
  # generation, and the next named reservation of the slot names the same handle.
  "inf_canary_named_drop_keeps_generation crate-test inf-foundation lib a_dropped_named_reservation_names_no_later_occupant id-reused"
  # ADR-0257 D4: a need above the tail is left by nobody. Planted, it is left, and seals the hot
  # tail behind each small write, a file each.
  "inf_canary_need_above_tail crate-test inf-store test:tiered_room_need a_need_above_the_tail_is_left_by_nobody a file is sealed for it"
  # ADR-0257 D4: a need stands until the head is there. Planted, the region's seal ends it, and
  # nobody is left to seal the file it stands on: a move that asks no more waits for good.
  "inf_canary_need_ends_at_seal crate-test inf-store test:tiered_room_need a_move_refused_room_reads_nothing_until_the_head_is_there the move waits for a head that nothing moves"
  # ADR-0266 D2: what died in the region stands on the disk until it is given back. Planted, new keys
  # are asked by the net sum alone, and pass the line where rewrites stop.
  "inf_canary_net_alone crate-test inf-store test:tiered_disk_rooms new_keys_beside_the_regions_dead_bytes_stop_at_the_rewrites_line THE DISK'S OWN LINE"
  # The net's own invariant: no chunk of an fd is posted after its end of stream. Its close
  # legs' shared reap posts a closed client's last chunk and its EOF in one reap, data first;
  # planted, the EOF goes first and the chunk after it.
  "inf_canary_net_data_after_eof crate-test inf-sim lib a_shared_reap_posts_the_chunk_before_the_end_of_stream net-data-after-eof"
  # ADR-0236 A2.1: a tiered table that a landing gives something back begins a checkpoint, with the
  # interval off and nobody asking. Planted, none does: writes are refused for good beside dead bytes.
  "inf_canary_no_disk_pressure_cause crate-test inf-server lib disk_pressure_begins_a_checkpoint_with_the_interval_off NO CAUSE"
  "inf_canary_no_disk_pressure_cause crate-test infinityd test:disk_budget a_refused_write_is_let_in_by_itself_wherever_the_dead_bytes_lie FULL FOR GOOD"
  # ADR-0257 D4: the active file is sealed where a need stands on its last record. Planted, it is
  # not: the region's seal alone frees nobody, and legal settings stall a namespace for good.
  "inf_canary_no_file_seal crate-test inf-store test:tiered_room_need a_need_nobody_waits_on_ends_by_itself the head is at the need"
  "inf_canary_no_file_seal crate-test infinityd test:long_records a_namespace_whose_values_fill_its_budget_takes_every_write STALLED"
  # The bracket's end parks the index its admit noted where a key changed (ADR-0223 D17).
  # Planted, the note never reaches the commit half; the document then shrinks to one the
  # walk holds, so no walk parks it in the note's place, and the build converges.
  "inf_canary_note_forgotten crate-test inf-store test:index_maint_meter a_published_write_parks_the_index_its_admit_noted the build converged: its stop was not parked"
  # The note at step 1 empties every key's building run before it cuts `old` back (ADR-0223
  # D17); the close of step 1 asserts no run names a row past it. Planted, the runs are kept.
  "inf_canary_note_keeps_ranges crate-test inf-store test:index_maint_meter a_note_on_the_second_key_empties_the_first_run range past"
  # A note at step 1 parks the build only at the bracket's end, where a key changed
  # (ADR-0223 D17). Planted, it parks at once, for a command that changes nothing.
  "inf_canary_note_parks_at_open crate-test inf-store test:index_maint_meter a_command_that_changes_nothing_leaves_its_noted_build the build parked by a command that changed nothing"
  # A noted index is in no commit-half evaluation of its bracket (ADR-0223 D17). Planted, an
  # unpublished key's evaluation measures it and parks it.
  "inf_canary_noted_reevaluated crate-test inf-store test:index_maint_meter a_command_that_changes_nothing_leaves_its_noted_build the build parked by a command that changed nothing"
  # A cell makes one ns-apply pump per peer at plane start, the class's `N - 1` slots full at
  # assembly (ADR-0177 D2). Planted, plane start makes one more, and the class refuses it there.
  "inf_canary_ns_apply_pump_extra m0-smoke ns-apply-tasks-full-at-assembly"
  # A namespace DROP keeps its index records in the writer's book (ADR-0216 D2).
  "inf_canary_ns_index_record_kept crate-test inf-store test:index_book a_dropped_namespaces_records_leave_with_it writer.ns_live"
  # A namespace's path entry limit is 1 to 2²² wherever it is set (ADR-0244 D1). Planted, the
  # one range check passes any non-zero u32, at the parse and at the catalog's decode.
  "inf_canary_ns_limit_above_b crate-test inf-store lib a_v5_limit_out_of_range_is_refused_typed is refused at decode"
  "inf_canary_ns_limit_above_b crate-test inf-server lib inf_ns_create_holds_a_path_entry_limit_in_range is refused at the parse"
  # The catalog's decode builds a v5 limit through the one range check (ADR-0244 D5). Planted,
  # it reads the field and keeps none, and the restarted node serves the namespace at 2²².
  "inf_canary_ns_limit_decode_drops crate-test inf-server test:node_e2e a_limit_cut_after_its_swap_is_served_on_every_cell_after_restart the restarted node serves the limit it decoded"
  "inf_canary_ns_limit_decode_drops crate-test infinityd test:json_path_budget a_namespace_limit_and_a_write_at_it_survive_a_restart the restarted node serves the limit it decoded"
  # Every JSON.* command meters at its namespace's path entry limit (ADR-0244 D1). Planted,
  # execute_json starts at the ceiling, and a command at V - 1 answers.
  "inf_canary_ns_limit_ignored crate-test inf-server lib a_namespace_limit_bounds_every_json_command_at_its_own_charge a refusal iff at V - 1"
  "inf_canary_ns_limit_ignored crate-test infinityd test:json_path_budget a_namespace_limit_bounds_each_json_command_at_its_charge_first_rows refused iff at V - 1"
  # The CREATE leg carries the namespace's limit to every peer (ADR-0244 D3). Planted, it
  # sends none, and the peers build the namespace at 2²².
  "inf_canary_ns_limit_leg_dropped crate-test inf-server test:node_e2e the_create_leg_carries_the_limit_to_every_cell the leg carried the limit to the peers"
  "inf_canary_ns_limit_leg_dropped crate-test infinityd test:json_path_budget the_create_leg_carries_the_limit_to_every_cell the leg carried the limit to the peers"
  # Every INF.QL leg over a namespace meters at its path entry limit (ADR-0244 D1, OD-3).
  # Planted, the five leg starts keep the ceiling, and each leg at V - 1 answers.
  "inf_canary_ns_limit_ql_ignored crate-test inf-server lib every_ql_leg_meters_at_its_namespaces_limit no limit binds the leg"
  "inf_canary_ns_limit_ql_ignored crate-test infinityd test:ql_page ql_page_namespace_limit at V - 1 answers the leg's spent line"
  # INF.NS SET refuses the path entry limit in one scan before its arms (ADR-0244 D4).
  # Planted, the scan is skipped and each arm answers its own line.
  "inf_canary_ns_limit_settable crate-test inf-server lib inf_ns_set_refuses_the_path_entry_limit_on_every_mode the create-only line"
  # Maintenance measures an insert half at the namespace's limit (ADR-0244 D1, ADR-0227
  # D15). Planted, MaintLimits::of keeps the ceiling, and a rewrite past v is admitted.
  "inf_canary_ns_limit_unmaintained crate-test inf-store test:index_maint_ns_limit a_rewrite_past_the_namespace_limit_is_refused_and_its_del_admitted a rewrite past v is refused"
  "inf_canary_ns_limit_unmaintained crate-test inf-store test:index_maint_ns_limit a_build_over_a_document_past_the_namespace_limit_parks the build converged over a document past v"
  # ADR-0248 D4: a list's number is its members whose slot no `PUBLISH` counts. Planted: the end
  # of stream leaves it (too low), a commit joins every member counted (too low), and a removal
  # takes an uncounted member out as a counted one (too high). Each is read at the wire too, where
  # the debug recompute is compiled out: NUMSUB counts a half-closed subscriber, a late one, or
  # answers no count at all. The simulator's hook reads the first and the last between iterations.
  "inf_canary_numsub_close_stays_counted crate-test inf-server lib every_end_of_a_subscription_keeps_its_lists_number numsub-drift"
  "inf_canary_numsub_close_stays_counted crate-test inf-server lib a_half_closed_subscriber_is_not_counted numsub-closed"
  "inf_canary_numsub_close_stays_counted crate-test inf-server lib a_mass_close_leaves_the_one_that_stands numsub-mass"
  "inf_canary_numsub_close_stays_counted m45-push-order numsub.drift"
  "inf_canary_numsub_commit_ignores_slot crate-test inf-server lib every_end_of_a_subscription_keeps_its_lists_number numsub-drift"
  "inf_canary_numsub_commit_ignores_slot crate-test inf-server lib a_half_closed_subscriber_is_not_counted numsub-closed: subscribed late: true"
  # A reservation is no subscriber (ADR-0248 D4). Planted, its name's reserved set is counted.
  "inf_canary_numsub_counts_reserved crate-test inf-server lib a_reservation_is_not_counted numsub-reservation-counted"
  # A leg that did not answer its counts is the reply's error. Planted, it is counted 0.
  "inf_canary_numsub_failed_leg_is_zero crate-test inf-server lib a_cell_without_an_answer_is_the_replys_error failed-leg-counted"
  "inf_canary_numsub_failed_leg_is_zero crate-test inf-server lib reply_outcome_numsub_leg_that_is_not_its_counts_is_the_reply failed-leg-counted"
  # The flush's end and a kill's close end a count too. Planted, each leaves its lists' numbers.
  "inf_canary_numsub_flush_end_stays_counted crate-test inf-server lib every_end_of_a_subscription_keeps_its_lists_number numsub-drift: QuitsAndStays"
  "inf_canary_numsub_flush_end_stays_counted m45-push-order numsub.drift"
  "inf_canary_numsub_kill_stays_counted crate-test inf-server lib every_end_of_a_subscription_keeps_its_lists_number numsub-drift: IsKilled"
  "inf_canary_numsub_kill_stays_counted m45-push-order numsub.drift"
  "inf_canary_numsub_leave_ignores_side crate-test inf-server lib every_end_of_a_subscription_keeps_its_lists_number numsub-drift"
  "inf_canary_numsub_leave_ignores_side crate-test inf-server lib a_mass_close_leaves_the_one_that_stands numsub-mass"
  "inf_canary_numsub_leave_ignores_side m45-push-order numsub.drift"
  # A leg holds 64 names, and 64 KiB of them past its first. Planted, it takes their bytes whole, or
  # a whole command's names, and five rounds are fewer.
  "inf_canary_numsub_leg_any_bytes crate-test inf-server lib a_count_reads_a_leg_of_names_at_most numsub-step-bytes"
  "inf_canary_numsub_leg_any_bytes crate-test inf-server lib names_past_a_legs_limits_are_asked_in_rounds numsub-leg-unbounded"
  "inf_canary_numsub_leg_whole_command crate-test inf-server lib a_count_reads_a_leg_of_names_at_most numsub-step-lookups"
  "inf_canary_numsub_leg_whole_command crate-test inf-server lib names_past_a_legs_limits_are_asked_in_rounds numsub-leg-unbounded"
  # A lone cell's poll counts 64 names, and it asks itself every round. Planted: its rounds are one
  # poll's, and it asks its first alone.
  "inf_canary_numsub_lone_one_poll crate-test inf-server lib a_poll_takes_a_run_of_names numsub-lone-poll"
  "inf_canary_numsub_lone_one_round crate-test inf-server lib a_lone_cell_answers_every_round numsub-lone-round"
  # A half-closed asker's own subscription counts for it, as its own `PUBLISH` counts it. Planted,
  # it does not, or in a name it does not hold: one another connection holds, or any.
  "inf_canary_numsub_own_any_list crate-test inf-server lib a_half_closed_asker_counts_itself numsub-own-any"
  "inf_canary_numsub_own_any_name crate-test inf-server lib a_half_closed_asker_counts_itself numsub-own-any"
  "inf_canary_numsub_own_uncounted crate-test inf-server lib a_half_closed_asker_counts_itself numsub-own-missed"
  # Every cell answers its own count. Planted: the owner's per-cell flags are the answer, and
  # the first peer is not asked.
  "inf_canary_numsub_owner_flags crate-test inf-server lib a_half_closed_subscriber_is_not_counted numsub-closed"
  "inf_canary_numsub_owner_flags crate-test inf-server lib a_reservation_is_not_counted numsub-reservation-counted"
  "inf_canary_numsub_owner_flags crate-test inf-server lib a_second_subscriber_is_counted_while_its_cells_delta_waits numsub-second-missed"
  "inf_canary_numsub_owner_flags crate-test inf-server lib an_unsubscribed_name_is_not_counted_while_its_delta_waits numsub-ended-counted"
  "inf_canary_numsub_owner_flags crate-test inf-server lib every_cell_is_asked_for_its_count numsub-cells"
  "inf_canary_numsub_owner_flags m45-push-order numsub.bounds"
  "inf_canary_numsub_skips_a_cell crate-test inf-server lib every_cell_is_asked_for_its_count numsub-cells"
  "inf_canary_numsub_skips_a_cell m45-push-order numsub.bounds"
  # A poll of a command's sort places 64 names, and 64 KiB of them past its first. Planted, its run
  # takes no bytes, or the whole sort is one poll's.
  "inf_canary_numsub_sort_any_bytes crate-test inf-server lib a_poll_places_a_run_of_bytes numsub-sort-bytes"
  "inf_canary_numsub_sort_one_poll crate-test inf-server lib a_poll_takes_a_run_of_names numsub-sort-poll"
  # A fall looks each of its connection's names up once and scans no list. Planted: each lookup is
  # made 64 times, and each also scans its list for the connection.
  "inf_canary_numsub_uncount_repeats crate-test inf-server lib a_fall_looks_each_name_up_once numsub-fall-lookups"
  "inf_canary_numsub_uncount_scans crate-test inf-server lib a_fall_scans_no_list numsub-fall-scans"
  # A fall passes over the names its connection's open window holds reserved, which no list holds
  # for it yet. Planted, it takes them too: the fall's own assert reads it in a debug build, and the
  # simulator's hook in a release one.
  "inf_canary_numsub_uncount_takes_reserved crate-test inf-server lib every_end_of_a_subscription_keeps_its_lists_number a held name's list holds its connection"
  "inf_canary_numsub_uncount_takes_reserved m45-push-order numsub.drift"
  # A leg's count is the one its list keeps. Planted, the leg walks its names' members' slots.
  "inf_canary_numsub_walks_slots crate-test inf-server lib a_count_reads_a_leg_of_names_at_most numsub-step-members"
  "inf_canary_numsub_walks_slots crate-test inf-server lib a_leg_reads_no_member_of_its_lists numsub-leg-walks"
  # Each cell of a durable node recovers over a ring that holds the data directory (ADR-0222
  # D3). Planted, the node's third ring registers nothing and is still given a pin.
  "inf_canary_one_cell_unpinned crate-test infinityd test:owner_hold every_ring_of_a_node_holds_its_data_directory every ring of the node holds its directory"
  # ADR-0266 D2: each line remembers its own refused write. Planted, one number holds the longest of
  # both, asked of the adds' line.
  "inf_canary_one_refusal_memory crate-test inf-store lib each_line_remembers_its_own_refused_write ONE MEMORY"
  # ADR-0236 A2.1: dead bytes in the open file, or in one left for its origins, are owed the landing
  # that brings them within reach. Planted, a file alone is, so a budget under the ring is full for good.
  "inf_canary_open_file_unasked crate-test inf-store lib the_open_files_dead_bytes_are_owed_a_landing_once_nothing_else_is_left OPEN FILE"
  "inf_canary_open_file_unasked crate-test inf-store lib a_file_left_for_its_origins_is_owed_the_landing_that_drops_them ORIGINS"
  "inf_canary_open_file_unasked m4-diskfull RELIEF-ORACLE"
  # The node keeps the soft open-file limit it was started with.
  "inf_canary_open_limit_unraised crate-test infinityd test:open_files a_node_takes_the_hard_limit_and_starts_over_more_files_than_the_soft_one a start under a soft limit of 256"
  # A whole frame above a root's failed frame whose `durable` is past it states it durable:
  # rot, and the open refuses (ADR-0225 D4). Planted, the read takes a begun head alone.
  "inf_canary_open_scan_begun_only crate-test inf-log test:root_open a_place_above_a_failed_frame_states_it_durable_or_is_passed ROT WAS CUT"
  # An open restores one image, and a fold whose live sections name two refuses it
  # (ADR-0225 D5). Planted, the newest of the two is restored.
  "inf_canary_open_takes_newest_image crate-test inf-log test:root_fold a_fold_of_two_images_refuses_the_open_s_restore THE NEWEST OF TWO IMAGES WAS RESTORED"
  # A bracket's per-index loops walk the set's ordinals alone, so one indexed write costs the
  # indexes it names. Planted, the walk visits every slot up to the set's highest ordinal.
  "inf_canary_ordinals_every_slot crate-test inf-store lib the_ordinals_walk_visits_exactly_the_sets_bits_in_ascending_order visits exactly the ordinals of its set"
  # The same product. Planted, the origin's half checks the unavailable namespace before the
  # loading node: a loading node with an unavailable default answers -LOADING on the client lanes.
  "inf_canary_origin_guard_order crate-test inf-server lib the_guard_halves_answer_as_the_old_lanes P2 differs outside KNOWN:"
  # ADR-0139 A1, D4's overwrite row: a document overwritten by a value that is not a document,
  # with no bracket covering its key, leaves its entries through its hook. Planted, the overwrite
  # runs no hook and the old entries stay in the trees.
  "inf_canary_over_spares_noted crate-test inf-store test:index_maint_meter the_gate_s_hook_reaches_a_noted_build the hook's Over spared the noted build"
  "inf_canary_overwrite_not_a_death crate-test inf-store test:index_maint_meter a_string_over_a_noted_document_parks_the_build the build converged over a string's old entries"
  "inf_canary_overwrite_runs_no_hook crate-test inf-store test:index_prospect an_overwrite_or_a_death_with_no_bracket_runs_the_old_documents_hook after the overwrite and the death"
  # The owner pump is one task of its cell, made at plane start before the cell serves; its
  # class's one slot is full at assembly (ADR-0177 D2). Planted, plane start makes a second, and
  # the class refuses it there.
  "inf_canary_owner_pub_pump_extra m0-smoke owner-pub-tasks-full-at-assembly"
  # A boot owns a data directory only when its last owner's rings hold it no more (ADR-0222
  # D1, D2). Planted, a directory they still hold is owned at the first try, so a frame, its head
  # or the next segment's zeros land behind the scan.
  "inf_canary_owner_wait_skipped crate-test infinityd test:late_write a_frame_still_in_flight_at_the_boot_never_undoes_an_acknowledged_delta life 2's acknowledged delta"
  "inf_canary_owner_wait_skipped crate-test infinityd test:late_write a_frames_head_still_in_flight_at_the_boot_never_overwrites_acknowledged_values life 2's acknowledged values"
  "inf_canary_owner_wait_skipped crate-test infinityd test:late_write a_next_segments_zeros_still_in_flight_at_the_boot_never_erase_acknowledged_values life 2's acknowledged values"
  "inf_canary_owner_wait_skipped crate-test infinityd test:late_write a_tier_round_still_in_flight_at_the_boot_lands_in_a_file_the_boot_removes boot 2 waited for the dead ring"
  # A boot's wait for a data directory's last owner is refused at its bound (ADR-0222 D2).
  # Planted, it has none.
  "inf_canary_owner_wait_unbounded crate-test infinityd bin a_lock_held_past_the_bound_is_refused_and_changes_nothing no refusal at the bound"
  # A read's alias walk past a limit refuses LimitReached and nothing rebuilds (ADR-0215 D5).
  # Planted, the walk takes the stale entry's lost path, and the read answers the window.
  "inf_canary_page_alias_over_rebuilds crate-test inf-store test:index_read an_alias_walk_past_a_limit_refuses_and_closes_nothing the first read logs"
  # The step writer holds a leg's allowance: an item past it is refused before it writes
  # (ADR-0142 A1.3). Planted, the allowance is not charged and the item is written.
  "inf_canary_page_allowance_uncharged crate-test inf-fabric lib an_item_past_the_allowance_is_refused_before_it_writes one byte past the allowance"
  # The step writer measures an inline item's body against its stated length as it is
  # written, so it emits no reply the reader refuses. Planted, the body is taken at its word.
  "inf_canary_page_body_unchecked crate-test inf-fabric lib a_body_off_its_stated_length_is_refused_and_cut_back a body of"
  # The read gate refuses a copy that does not serve before its tree is read (ADR-0215 D5).
  # Planted, the gate reads no state, and a walking copy serves.
  "inf_canary_page_closed_serves crate-test inf-store test:index_read a_copy_that_does_not_serve_is_refused_before_its_tree_is_read a walking copy refuses"
  # A leg's reply is written in steps into one frame, its head right-aligned in its gap
  # (ADR-0237 D6.2). Planted, the head at the gap's start, the spare bytes before the items.
  "inf_canary_page_head_left_aligned crate-test inf-fabric lib page_replies_round_trip_at_their_measured_length the step writer's reply is the whole form's bytes"
  # An open leg names its frontier (ADR-0141 D4): the decoder refuses one that does not.
  # Planted, the shape rule admits it, and the next page has no place to resume.
  "inf_canary_page_open_without_frontier crate-test inf-fabric lib page_replies_refuse_a_shape_no_leg_sends an open end names its frontier"
  # ADR-0141 D3 step 4: a leg checks its range's upper edge before its scan quota. Planted, the
  # quota first: a quota spent at the range's last entry ends the page `Budget`.
  "inf_canary_page_quota_before_edge crate-test inf-query test:count_paging a_quota_spent_at_the_ranges_last_entry_ends_exhausted the range's end, not the quota's"
  # An entry of an alias group is its holder's alone: each member's document is evaluated
  # (ADR-0139 D2 rule 5). Planted, the first hash match is taken, whatever it holds.
  "inf_canary_page_resolver_first_match crate-test inf-store test:index_read two_aliases_of_two_values_resolve_each_to_its_own_holder each entry its holder's"
  # A page resumes at a pair or strictly after it (ADR-0141 D4: a cell above the resume
  # bound's cell seeks at it). Planted, the seek at a pair is the seek after it, and the
  # pair itself is passed.
  "inf_canary_page_seek_after_only crate-test inf-query test:count_paging a_seek_at_a_pair_meets_it_and_after_passes_it At at (7, 5)"
  # A read that meets an entry with no member refuses and closes the index (ADR-0215 D5).
  # Planted, the empty group is stepped over and the page is served.
  "inf_canary_page_stale_stepped_over crate-test inf-store test:index_read an_entry_with_no_member_refuses_and_closes_the_index the stale entry refuses the read"
  # A stub is its page's one item (ADR-0141 D4): the step writer refuses one beside an item.
  # Planted, the stub follows the item.
  "inf_canary_page_stub_crowded crate-test inf-fabric lib a_stub_stands_alone_in_its_page a stub after an item"
  # ADR-0229 D7 (K16): a fan leg draws on the general bytes and waits there.
  "inf_canary_pair_fan_leg_general crate-test inf-server lib a_fan_leg_never_waits_on_general_bytes the leg waited on bytes"
  # In DST (ADR-0229 F11): two cells publish maximum messages to each other's channels and the
  # key is lowered while they are parked; a leg on the general bytes finds the pair full of the
  # INF.PUBs and is refused, which the reserve's count, summed over the cells, reads.
  "inf_canary_pair_fan_leg_general m45-request-bytes fan.reserve"
  # ADR-0229 D7 (K19): a fresh frame that fits passes an older waiter.
  "inf_canary_pair_fifo_bypassed crate-test inf-server lib a_frame_that_does_not_fit_waits_and_no_later_frame_passes_it passed an older waiter"
  # In DST (ADR-0229 F10), the grant schedule with the owner held: a 1 B SET fits the room two
  # maximum frames leave, stages past the waiting third, and its reply is read first.
  "inf_canary_pair_fifo_bypassed m45-request-bytes pair.grant"
  # In DST (ADR-0229 F1): a general op stages whatever the room, its bytes charged. The flood's
  # maximum frames, 10 to 12 an origin toward one owner, stage at once, past 3 x Fmax.
  "inf_canary_pair_fit_ignored m45-request-bytes pair.bound"
  # ADR-0229 D7 (K18): `Fmax` is the configured frame bound alone, below
  # two program frames under a lowered key.
  "inf_canary_pair_fmax_configured crate-test inf-server lib a_lowered_key_keeps_two_program_frames_a_pair a program frame passes Fmax"
  # In DST (ADR-0229 F9), the rename schedule under 1mb with the owner held: the second put
  # waits behind the first, one maximum value on the pair.
  "inf_canary_pair_fmax_configured m45-request-bytes pair.floor"
  # ADR-0229 D7 (K9): a data op stages with no charge to its pair's bytes.
  "inf_canary_pair_uncharged crate-test inf-server lib a_staged_op_holds_its_frame_until_its_reply_drains the pair charge is the frame"
  # ADR-0229 D7: a pair whose charge settles wakes its FIFO's head. Planted, it wakes none: the
  # flood's head waits for ever, its connection never read again, and the flood's parse wait
  # reads F4's quiescence.
  "inf_canary_pair_wake_dropped m45-request-bytes quiescence.flood-parse"
  # ADR-0229 D7: a cell does not park over an owed resume pass. Planted, a loop that never spins does.
  "inf_canary_park_veto_dropped m0-capacity resume-owed-park --close-leg queue-flood-spin0"
  # ADR-0229 D7: a stalled cell parks, the pass owed. Planted, the veto spins it for the sleep.
  "inf_canary_park_veto_while_stalled crate-test inf-server lib a_pass_owed_under_a_stall_runs_at_its_end stall-spun"
  # ADR-0229 D7: the same on a node, its sleep run by the pump that resumes the reader.
  "inf_canary_park_veto_while_stalled m0-capacity stall-spun --close-leg queue-stall"
  # The parked-bytes gauge sums the bytes behind the entries in the per-origin deques: a pop
  # subtracts its entry's (ADR-0177 D6). Planted, a pop subtracts nothing, so the peer that
  # parked the small-credit leg's applies reads its gauge above 0 once every reply is in.
  "inf_canary_parked_bytes_kept m0-capacity parked-bytes-kept --close-leg small-credit"
  # A per-origin deque holds its origin's credits, so the general window an origin fills is
  # never refused (ADR-0177 D6). Planted, a deque of parked ops holds two fewer, and the
  # window's last is refused.
  "inf_canary_parked_cap_short m0-capacity parked-refused --close-leg small-credit"
  # A per-origin deque holds its origin's credits' worth of ops, so none is refused (ADR-0177
  # D6). Planted, every such deque holds one, and the first to overfill is the verdicts': an
  # effect past it would have no reply, so the cell stops.
  "inf_canary_parked_deque_of_one m2-durable gated-verdict-unheld"
  # A parked build gives up its turn. Planted, a parked one holds its store's turn.
  "inf_canary_parked_keeps_the_turn crate-test inf-store test:index_maint_meter a_parked_build_gives_up_its_turn the next build never began behind a parked one"
  # The durable driver reads the refusals at each life's end (ADR-0177 D6). Planted, a deque of
  # parked ops holds one and a verdict's keeps its credits, so an origin's second op is refused.
  "inf_canary_parked_op_deque_of_one m4-tier-budget PARKED --tier-leg one-1mb"
  # A command queued for a connection's parked pump wakes it by id: the pump parks only after it
  # reads its queue empty with nothing pending (ADR-0177 D2). Planted, PARSE queues the command
  # and wakes nothing, so a deferred command's client waits for a reply no task makes.
  "inf_canary_parked_pump_not_woken m0-adversarial STALL --cells 4"
  # A loss found during a walk raises the veto, which parks the walk, so no walk a loss
  # interrupted ever ends (ADR-0139 A1.1). Planted, the walk keeps going and its end reopens.
  "inf_canary_parked_reopens crate-test inf-store test:index_prospect a_loss_during_a_first_walk_restarts_the_cells_walk_which_reopens_it the veto parked the walk"
  # A reply PARSE writes itself (-LOADING, a protocol error) leaves after every reply the
  # connection owed before it: the route queues it behind them. Planted, it is written into out
  # whatever the route, ahead of the owed replies: the plane test and the DST leg.
  "inf_canary_parse_reply_around_queue crate-test inf-server lib protocol_error_answers_after_deferred reply-order"
  "inf_canary_parse_reply_around_queue m0-capacity reply-order --close-leg protocol-order"
  # The in-place lane measures on the ceiling: a state admitted under a higher B is patched
  # (ADR-0223 D15). Planted, it meets the lowered B, declines, and the general lane refuses.
  "inf_canary_patch_at_namespace crate-test inf-store test:index_maint_meter a_patch_in_place_is_measured_on_the_ceiling refused under a lowered B"
  # A building index's stop in the in-place lane is noted, never declined (ADR-0223 D15).
  # Planted, it declines to the lowered B, which refuses a patch the holders admit.
  "inf_canary_patch_stop_declines crate-test inf-store test:index_maint_meter a_building_index_stop_in_place_is_noted a patch refused for a never-kept build"
  # ADR-0239 I3: an entry is its text. Planted, the walk matches on the hash alone.
  "inf_canary_path_cache_hash_is_identity crate-test inf-doc lib a_shared_path_hash_is_two_entries answered another program"
  # ADR-0239 D2.3: a plane refuses a node whose path cache was keyed under another secret.
  # Planted, the compare is skipped and the mismatched node builds its plane.
  "inf_canary_path_cache_pair_unchecked crate-test inf-server lib the_path_cache_key_is_the_node_secret_derived built its plane"
  # ADR-0239 D2.1: the path cache hashes under its own key. Planted, it hashes under the fixed
  # secret's derivation, and the chosen paths share one chain.
  "inf_canary_path_cache_public_hash crate-test inf-doc lib chosen_paths_spread_under_a_drawn_secret longest chain"
  # The path names the directory a boot has locked, or the boot is refused (ADR-0222 D1).
  # Planted, the first check passes whatever it names.
  "inf_canary_path_check_skipped crate-test infinityd test:owner_hold a_directory_replaced_in_the_wait_is_refused_and_neither_is_touched nothing of it was read"
  # ADR-0217 D6: the entry meter spends nothing. Each charge row of the walk
  # reads another count, and each refused wire row answers or meets its hang
  # bound: its witness is the row's name, which both messages carry.
  "inf_canary_path_meter_off crate-test inf-doc test:path_meter a_walk_spends_what_the_reference_walker_charges entries charged"
  "inf_canary_path_meter_off crate-test inf-doc test:path_meter nested_descends_over_a_deep_chain_spend_the_walkers_count entries charged"
  "inf_canary_path_meter_off crate-test inf-doc test:path_meter a_refused_walk_spends_exactly_the_charges_before_its_refusal on the tape: answered"
  "inf_canary_path_meter_off crate-test inf-doc test:path_meter an_index_at_the_ceiling_answers_and_one_past_it_is_refused entries charged"
  "inf_canary_path_meter_off crate-test inf-doc test:path_meter a_slice_past_the_end_is_charged_the_array_at_each_arrival entries charged"
  "inf_canary_path_meter_off crate-test inf-doc test:path_meter a_key_search_is_charged_its_compares_by_the_block entries charged"
  "inf_canary_path_meter_off crate-test inf-doc test:path_meter an_array_selection_is_charged_the_entries_it_passes entries charged"
  "inf_canary_path_meter_off crate-test inf-doc test:path_meter a_limit_lowers_the_ceiling_and_never_raises_it a limit of zero"
  "inf_canary_path_meter_off crate-test inf-doc test:path_meter a_view_read_spends_what_the_model_comes_to the tape's"
  "inf_canary_path_meter_off crate-test infinityd test:json_path_budget nested_descends_over_a_deep_chain_are_refused nested-descends"
  "inf_canary_path_meter_off crate-test infinityd test:json_path_budget nested_unions_over_a_deep_nest_are_refused nested-unions"
  "inf_canary_path_meter_off crate-test infinityd test:json_path_budget a_wide_key_search_reached_many_times_is_refused key-search"
  "inf_canary_path_meter_off crate-test infinityd test:json_path_budget a_negative_index_reached_many_times_is_refused negative-index"
  "inf_canary_path_meter_off crate-test infinityd test:json_path_budget an_empty_slice_tail_reached_many_times_is_refused slice-tail"
  "inf_canary_path_meter_off crate-test infinityd test:json_path_budget the_paths_of_one_get_spend_one_meter get-paths"
  "inf_canary_path_meter_off crate-test infinityd test:json_path_budget the_keys_of_one_mget_on_a_cell_spend_one_meter mget-keys"
  "inf_canary_path_meter_off crate-test infinityd test:json_path_budget a_refused_write_changes_nothing refused-write"
  "inf_canary_path_meter_off crate-test infinityd test:json_path_budget an_array_length_reached_many_times_is_refused array-length"
  "inf_canary_path_meter_off crate-test infinityd test:json_path_budget an_array_scan_reached_many_times_is_refused array-scan"
  "inf_canary_path_meter_off crate-test infinityd test:json_path_budget an_object_length_reached_many_times_is_refused object-length"
  "inf_canary_path_meter_off crate-test infinityd test:json_path_budget an_equal_length_compare_reached_many_times_is_refused equal-length-compare"
  "inf_canary_path_meter_off crate-test inf-doc lib a_string_compare_is_charged_the_bytes_it_may_read entries charged"
  "inf_canary_path_meter_off crate-test inf-doc lib a_container_read_is_charged_the_entries_it_passes entries charged"
  "inf_canary_path_meter_off crate-test inf-doc lib a_spent_meter_refuses_every_read_that_loops a spent meter refuses"
  "inf_canary_path_meter_off crate-test inf-doc lib a_bounded_serialization_is_charged_the_bytes_it_writes entries charged"
  "inf_canary_path_meter_off crate-test inf-doc lib a_sink_is_lent_the_text_once_and_charged_its_length entries charged"
  "inf_canary_path_meter_off crate-test inf-doc lib a_located_read_is_charged_as_its_twin entries charged"
  "inf_canary_path_meter_off crate-test inf-doc lib a_range_names_its_entrys_bytes_on_the_tape_alone entries charged"
  "inf_canary_path_meter_off crate-test inf-doc lib a_merge_of_many_keys_is_charged_its_entries_probes_and_bytes entries charged"
  "inf_canary_path_meter_off crate-test inf-doc lib a_linear_merge_writes_the_searched_merges_bytes entries charged"
  "inf_canary_path_meter_off crate-test inf-doc lib a_merge_is_refused_at_the_charge_that_spends_the_meter entries charged"
  "inf_canary_path_meter_off crate-test inf-doc test:apply_meter a_splice_is_charged_the_length_and_its_element entries charged"
  "inf_canary_path_meter_off crate-test inf-doc test:apply_meter a_pop_and_a_trim_are_charged_the_elements_they_pass entries charged"
  "inf_canary_path_meter_off crate-test inf-doc test:apply_meter a_member_set_is_charged_its_search entries charged"
  "inf_canary_path_meter_off crate-test inf-doc test:apply_meter a_string_append_is_charged_its_copy_and_a_scalar_nothing entries charged"
  "inf_canary_path_meter_off crate-test inf-doc test:apply_meter a_merge_is_charged_its_sites_and_its_index_once entries charged"
  "inf_canary_path_meter_off crate-test inf-doc test:apply_plan_alloc a_merge_that_changes_nothing_is_charged_at_every_site past the ceiling"
  "inf_canary_path_meter_off crate-test inf-query lib two_paths_of_one_predicate_spend_one_meter two paths, one meter"
  "inf_canary_path_meter_off crate-test inf-query lib a_path_or_a_compare_that_spends_the_meter_refuses_with_fuel_left entries charged"
  "inf_canary_path_meter_off crate-test inf-query lib a_compare_reached_many_times_spends_the_meter an equal string at many arrivals"
  "inf_canary_path_meter_off crate-test inf-query lib fuel_and_the_meter_end_an_evaluation_apart entries charged"
  # ADR-0217 D5: a read keeps each match's value one place late, its first
  # twice and its last dropped. Its count and its spend hold, so only the
  # identities against the located walk's can see it.
  "inf_canary_path_read_shift crate-test inf-doc lib a_read_keeps_the_places_the_located_walk_does a read's identities are"
  "inf_canary_path_read_shift crate-test inf-doc lib a_read_is_the_located_walk_less_its_paths a read's identities are"
  # A cell asks the path again, its ring pinned, before its first read (ADR-0222 D1): the device
  # probe lies after the first check. Planted, the second passes whatever the path names.
  "inf_canary_path_recheck_skipped crate-test infinityd test:owner_hold a_directory_replaced_in_the_device_probe_is_refused_before_its_log_is_read the path is asked again"
  # A receive that stops for want of a buffer is on its driver's list, which alone starts it
  # again. Planted, it stops and is on none: its client would hang, and the debug build's scan of
  # the arms finds it at the next submit.
  "inf_canary_paused_arm_unlinked crate-test inf-runtime/uring test:driver_conformance paused_receives_resume_in_the_order_they_paused paused-arm-unlinked:"
  "inf_canary_paused_arm_unlinked crate-test inf-runtime/uring test:driver_conformance pool_exhaustion_pauses_and_resumes_recv paused-arm-unlinked:"
  # ADR-0063 D3: a retired file holds its bytes until its unlink is done. Planted, the picker counts
  # none of them, and takes one more file past the budget beside each job that is out.
  "inf_canary_pick_forgets_unlinks crate-test inf-server lib a_file_whose_unlink_is_out_holds_the_copy_past_the_budget UNLINK OUT"
  "inf_canary_pick_forgets_unlinks crate-test inf-store lib one_file_a_landing_is_taken_past_the_budget UNLINK"
  # ADR-0063 D3: a file is copied where the budget holds its live bytes. Planted, the first candidate
  # is taken whatever its copy adds, file after file while no checkpoint lands.
  "inf_canary_pick_ignores_budget crate-test inf-store lib a_file_is_taken_where_the_budget_holds_its_live_bytes UNFIT"
  "inf_canary_pick_ignores_budget crate-test infinityd test:disk_budget compaction_keeps_a_namespace_that_refuses_writes_within_its_budget OVER THE BUDGET"
  "inf_canary_pick_ignores_budget m4-diskfull CAP-ORACLE"
  # ADR-0063 D3: where nothing fits and nothing waits for a landing, one file is taken past the
  # budget. Planted, none is, and the table stands still whatever lands.
  "inf_canary_pick_never_past_fit crate-test inf-store lib one_file_a_landing_is_taken_past_the_budget STANDSTILL"
  # ADR-0063 D3: beside a file that a landing gives back, emptied or left for a record's origins, no
  # file is taken past the budget. Planted, one is, so each scan adds a file's live bytes.
  "inf_canary_pick_past_fit_beside_emptied crate-test inf-store lib one_file_a_landing_is_taken_past_the_budget BESIDE"
  "inf_canary_pick_past_fit_beside_emptied crate-test inf-store lib a_file_left_for_its_origins_waits_as_an_emptied_one_does BESIDE"
  # A tick works out each store's turn once a slice, so one pick a slice (ADR-0223 D16).
  # Planted, the pick runs once a job a slice, and the picks of 64 stores' ticks are not the ticks.
  "inf_canary_pick_per_job crate-test inf-store test:index_maint_meter a_tick_of_64_stores_picks_once_a_slice the pick's count is the ticks"
  # ADR-0093 D6: a ticket's cold record stays where it is, so its file is not emptied. Planted, that
  # file is taken past the budget, and its copy gives nothing back at the landing.
  "inf_canary_pick_takes_ticket_file crate-test inf-store lib a_file_under_a_ticket_is_not_taken_past_the_budget TICKET"
  # ADR-0257 D4: the picker finds a sealed file by its id. Planted, it scans the catalog once a
  # file: 50 million compares an idle turn at 10,000 files, paid by every namespace of the cell.
  "inf_canary_picker_scans_the_catalog crate-test inf-store lib the_picker_searches_the_catalog_of_ten_thousand_files compares in a turn over 10000 files"
  # A ring holds the one open description that is locked (ADR-0222 D3). Planted, it registers
  # another open of the same directory, whose lock is free.
  "inf_canary_pin_other_descriptor crate-test inf-runtime/uring test:owner_hold the_lock_outlives_the_holds_descriptor_in_the_ring_and_ends_with_it the ring alone holds the directory"
  # A plain `SET` is staged from its arguments. Planted, one with options is too, and its deadline
  # is not in the record: the guard reads the key's image and stops at the first.
  "inf_canary_plain_set_drops_options crate-test inf-sim lib every_write_of_the_registry_recovers_what_it_left a plain write's record is not its key's image"
  # ADR-0217 D9: a site inside an earlier planned edit's range is planned no
  # edit. Planted, no range holds a site, so the order of the edits finds one
  # inside another, and a contained merge builds its bytes into the sum.
  "inf_canary_plan_contained_edits crate-test inf-doc test:json_apply contained_sites_keep_their_verdicts_and_the_outer_edits_document an edit lies inside an earlier planned one"
  "inf_canary_plan_contained_edits crate-test inf-doc test:json_apply contained_array_sites_answer_from_the_pre_image an edit lies inside an earlier planned one"
  "inf_canary_plan_contained_edits crate-test inf-doc test:apply_plan_alloc a_merge_builds_no_site_inside_an_earlier_edit one kept merge fits the cap"
  # ADR-0217 D9: such a site answers what it answers alone. Planted, its answer
  # is dropped with its edit: the documents hold, the replies do not.
  "inf_canary_plan_contained_skipped crate-test inf-doc test:json_apply contained_sites_keep_their_verdicts_and_the_outer_edits_document right: 6"
  "inf_canary_plan_contained_skipped crate-test inf-doc test:json_apply contained_array_sites_answer_from_the_pre_image right: [Some("
  # An ordered map's node pool, against its model and the allocator's own
  # account: the debug check of a second release is gone; a release
  # allocates; a chunk no id entered is left out of the bytes. Each test
  # replays the operation of the model's property, at the shipped sizes.
  "inf_canary_pool_double_release crate-test inf-store lib a_second_release_of_an_id_is_caught a free id was released again"
  # The flat table of a pool's chunks: a refused growth keeps a chunk it took.
  "inf_canary_pool_refusal_keeps_chunk crate-test inf-store lib a_growth_refused_at_any_call_changes_nothing the chunks the table holds"
  "inf_canary_pool_refusal_keeps_chunk crate-test inf-store lib a_refused_acquire_returns_every_chunk_and_its_table chunks after Acquire"
  "inf_canary_pool_refusal_keeps_chunk crate-test inf-store lib a_refused_try_returns_what_the_call_took chunks after Acquire"
  "inf_canary_pool_release_allocs crate-test inf-store lib a_release_makes_no_allocator_call a release called the allocator"
  "inf_canary_pool_spare_uncounted crate-test inf-store lib a_spare_chunk_is_counted memory after Acquire"
  # A start keeps the port it picks, so the next one picks another (`support/node.rs`). Planted, the
  # cursor stays and two starts one lease releases pick one port.
  "inf_canary_port_pick_not_kept crate-test infinityd test:node_lock two_starts_one_lease_releases_pick_two_ports ONE_PORT_TWICE:"
  # ADR-0156 D3: a control post sends the worker's wake after its message.
  # Planted, it sends none, and a waiting worker sleeps with the message
  # queued.
  "inf_canary_post_rings_no_wake loom inf-foundation loom_the_worker_never_waits_with_a_job_published_or_a_message_queued LOST_WAKE:"
  # ADR-0236 A2.1: an idle cell asks its tables too. Planted, they are read only in a turn that ran a
  # command: a client that is refused and then silent finds its budget full however long it waits.
  "inf_canary_pressure_check_needs_traffic crate-test infinityd test:disk_budget a_silent_clients_dead_bytes_are_given_back NOBODY ASKED"
  # ADR-0236 A2.1: each table of the cell is asked. Planted, the first one's answer is the cell's.
  "inf_canary_pressure_reads_one_table crate-test inf-server lib a_landing_owed_to_any_table_is_the_cells ONE TABLE"
  # ADR-0236 A2.2: two attempts keep the pause of their row. Planted, the next begins once one is owed.
  "inf_canary_pressure_unpaced crate-test inf-server lib two_attempts_keep_the_pause_of_their_row EARLY"
  # A gate run's exit and its label follow its generator probe (ADR-0240 A1). Planted, a probe
  # that is no plateau does not fail the run, a change under 5 % reads GENERATOR-LIMITED, or
  # no run ever reads PLATEAU, which is red at the test's hang bound.
  "inf_canary_probe_exit_ignored crate-test inf-bench test:gate_exit m2_only_always_probes_and_enforces_measured_dispositions WRONG_EXIT:"
  "inf_canary_probe_label_wrong crate-test inf-bench test:gate_exit m2_only_always_probes_and_enforces_measured_dispositions WRONG_LABEL:"
  "inf_canary_probe_never_plateau crate-test inf-bench test:gate_exit m2_only_always_probes_and_enforces_measured_dispositions runs read PLATEAU:"
  # An owner runs a statement's legs, an index's or a namespace's change, a node setting and a checkpoint's
  # request as it reads them, so each waits at its origin for its connection's own commands in a durable
  # namespace (ADR-0278 D1). Planted, none waits: it passes the write, or the read, that its owner's pump holds.
  "inf_canary_program_passes_its_own crate-test inf-sim lib a_config_set_waits_for_its_connections_parked_write program-passed-its-own"
  "inf_canary_program_passes_its_own crate-test inf-sim lib a_drop_waits_for_its_connections_blob_write program-passed-its-own"
  "inf_canary_program_passes_its_own crate-test inf-sim lib a_point_statement_shows_its_connections_parked_write program-passed-its-own"
  "inf_canary_program_passes_its_own crate-test inf-sim lib a_statement_shows_no_older_value_than_the_read_before_it older-than-the-read"
  "inf_canary_program_passes_its_own crate-test inf-sim lib every_other_program_waits_for_its_connections_parked_write program-passed-its-own"
  # Every admit's refusal is counted once on the live lane, none in a replay (ADR-0227 D8, D19).
  # Planted, the add sits on the replay's arm: the live refusals read 0, the replay's 1.
  "inf_canary_prospect_refused_on_replay crate-test inf-store test:index_prospect every_admit_refusal_is_counted_once unequal to the refused admits"
  # A document write's post-image is evaluated at its admit, and over a cap it is refused there
  # (ADR-0223 D5, I10). Planted, `prospect` stages nothing, the post-image is left to the
  # commit-half, and the write is admitted.
  "inf_canary_prospect_skip crate-test inf-store test:index_prospect a_post_image_over_the_cap_is_refused_at_its_admit refused at its admit"
  # The prune reads two unequal index steps as disjoint only within one sign, and never at a
  # removal's last step, which moves the elements after it (ADR-0223 D6). Planted, any two
  # unequal index steps prune: a write at [-1] keeps an index on [5] of six stale, and a removal
  # at [3] one on [5].
  "inf_canary_prune_index_sign crate-test inf-server lib a_pruned_index_equals_a_rebuild_over_the_planes_verbs pruned index ≠ a rebuild after"
  "inf_canary_prune_index_sign crate-test inf-store test:index_maint_meter a_pruned_index_equals_a_rebuild_over_generated_writes pruned index ≠ a rebuild"
  "inf_canary_prune_index_sign crate-test inf-store test:index_maint_meter a_removal_maintains_the_elements_it_shifts behind a write at"
  "inf_canary_prune_index_sign crate-test inf-store test:index_maint_meter a_write_at_a_negative_index_maintains_the_element_it_names behind a write at"
  # T is min(B / 2, the entry cap, the key-bytes cap / 8) (ADR-0223 D15). Planted, four times
  # that, and the caps row's pruned index goes uncounted: its append is admitted.
  "inf_canary_prune_threshold_loose crate-test inf-store test:index_maint_meter disjoint_appends_past_the_entry_cap_together_are_refused the write past the meter or a cap is refused"
  # A pruned index is counted past T (ADR-0223 D15). Planted, no count is owed, and two
  # disjoint appends past the entry cap together are admitted: the key's DEL floods.
  "inf_canary_prune_uncounted crate-test inf-store test:index_maint_meter disjoint_appends_past_the_entry_cap_together_are_refused the write past the meter or a cap is refused"
  "inf_canary_prune_uncounted crate-test inf-store test:index_maint_meter a_key_the_indexes_measured_together_is_deleted the pruned updates' DEL"
  # An apply pump waits for no extent (ADR-0255 D2). Planted, it awaits a blob write's unit itself,
  # and the victim's commands wait behind it.
  "inf_canary_pump_awaits_lane m4-extent-window peer-victim-held --window-leg peer"
  # The same plant under the sweep's allowance: an `everysec` write late by an extent on its
  # pump is no staging park's (docs/sweep-allowances.tsv), so it is red. The seed is one of the
  # base's 46 late in 10,000, with two late writes.
  "inf_canary_pump_awaits_lane m2-mode-transition DEFERRAL --allow APPLY-STAGING-PARK --seed 0x7a4e1ffe"
  # A read that leaves its pump reads its cold record again in its lane, and is one touch
  # (ADR-0085 D2, ADR-0255 D2). Planted, both reads offer the record, so one GET promotes it.
  "inf_canary_pump_offers_blob crate-test inf-sim lib a_blob_read_from_a_peer_is_one_touch touched-twice"
  # A pump that waits for staging room (ADR-0083 D1) says so, which is where the transition
  # sweep reads a late write's cause. Planted, it stands there and says that it runs.
  "inf_canary_pump_room_unsaid crate-test inf-sim lib a_pump_that_waits_for_staging_room_says_so pump-room-unsaid"
  # A subscribe-family command's place in the pipeline (ADR-0248 D1), on the rig's frozen cells and
  # on two cells' sockets: the bytes of the subscriber's wire and the publisher's counts. Planted,
  # `effective_at_dispatch` is every effective point the decision replaced, and each other plant one
  # step of the order taken early, late or not at all; `sim_never_stalls` and `skips_uncounted` take
  # an engagement away, which the scenario's clause for it reports. Three of the plants do not
  # turn every seed red, so their rows sweep, the lane's seed first, and a new draw of the driver
  # cannot lose their reds: of 256 seeds from 0xC0FFEE `unsub_at_dispatch` turns 98 red,
  # `confirm_before_ack` 117 and `hold_behind_pending` 201. A sweep is at least twice the seeds that
  # bring the chance of no red below 1e-3 at that rate (30, 24 and 10); re-measure whenever the
  # driver's traffic changes. A sweep prints a seed's first violation, and a publish that a
  # confirmation sent ahead of its deltas loses is `order.no_hold`'s before its reach is judged.
  "inf_canary_push_await_without_delta crate-test inf-server lib a_subscription_that_sends_no_delta_is_answered wire.complete: every command is answered"
  "inf_canary_push_await_without_delta m45-push-order wire.complete"
  "inf_canary_push_confirm_before_ack crate-test inf-server lib a_publish_run_after_a_confirmation_reaches_the_subscriber order.reach_after_confirm: a publish run after the confirmation"
  "inf_canary_push_confirm_before_ack m45-push-order order.no_hold --sweep 24"
  "inf_canary_push_confirm_queued crate-test inf-server lib a_fan_behind_the_deltas_ack_channel_resp2 the confirmation alone"
  "inf_canary_push_confirm_queued m45-push-order order.confirm_first"
  "inf_canary_push_effective_at_dispatch crate-test inf-server lib subscribe_behind_a_frozen_get_cross_cell_resp2 nothing precedes the GET's reply"
  "inf_canary_push_effective_at_dispatch crate-test inf-server lib unsubscribe_amid_a_publisher_channel_resp2 no push ordered after the unsubscribe precedes it"
  "inf_canary_push_effective_at_dispatch crate-test inf-server test:node_e2e pipelined_subscribe_behind_a_publish_takes_no_own_frame of 4 legs differ from Redis"
  "inf_canary_push_effective_at_dispatch m45-push-order order.after_earlier"
  "inf_canary_push_flushing_confirm_dropped crate-test inf-server lib a_half_closed_peer_is_written_the_confirmation_it_waits_for the half-closed peer's confirmation"
  "inf_canary_push_flushing_confirm_dropped crate-test inf-server lib a_peer_half_closed_inside_its_window_is_written_the_confirmation the half-closed peer's confirmation"
  "inf_canary_push_hold_behind_pending crate-test inf-server lib a_push_to_a_confirmed_subscription_precedes_a_later_frozen_get order.no_hold: written at once"
  "inf_canary_push_hold_behind_pending m45-push-order order.no_hold --sweep 16"
  "inf_canary_push_leave_always_empties crate-test inf-server lib a_transition_is_judged_over_the_list_and_the_reserved_set while B's reservation stands"
  "inf_canary_push_leave_always_empties m45-push-order order.reach_after_confirm"
  "inf_canary_push_no_barrier crate-test inf-server lib replies_and_confirmations_leave_in_command_order wire.reply_order: no confirmation precedes"
  "inf_canary_push_no_barrier m45-push-order wire.reply_order"
  "inf_canary_push_self_direct crate-test inf-server lib a_subscriber_reads_its_own_publish_after_the_count order.self_after_reply: the own frame follows its count"
  "inf_canary_push_self_direct m45-push-order order.self_after_reply"
  "inf_canary_push_sim_never_stalls m45-push-order deltas-stalled"
  "inf_canary_push_skips_uncounted m45-push-order reserved-skips"
  "inf_canary_push_unsub_at_dispatch crate-test inf-server lib unsubscribe_amid_a_publisher_channel_resp2 no push ordered after the unsubscribe precedes it"
  "inf_canary_push_unsub_at_dispatch m45-push-order order.unsub_point --sweep 32"
  "inf_canary_push_unsub_drops_cell crate-test inf-server lib an_unsubscribe_leaves_the_connections_other_name_reached order.reach_after_confirm: a publish run after the confirmation"
  "inf_canary_push_unsub_drops_cell m45-push-order order.reach_after_confirm"
  # The coordinator's own fetch read whole is written in the step that read it, and its
  # type, the types that carry it and the read's answer before it is billed are clippy.toml's
  # `await-holding-invalid-types` entries (ADR-0241 I2). Planted, each is held across an
  # await: clippy names each entry.
  "inf_canary_ql_await_holding_listed clippy inf-server inf_server::plane::query::Body"
  "inf_canary_ql_await_holding_listed clippy inf-server inf_server::plane::query::Fetched"
  "inf_canary_ql_await_holding_listed clippy inf-server inf_server::plane::query::Merged"
  "inf_canary_ql_await_holding_listed clippy inf-server inf_server::plane::query::Page"
  "inf_canary_ql_await_holding_listed clippy inf-server inf_server::plane::query::WholeRead"
  "inf_canary_ql_await_holding_listed clippy inf-server inf_server::plane::query::query_leg::HereRead"
  # MAINTAIN publishes the statement cache's hits, misses, evictions and invalidations with the
  # cell's other `query_*` counters. Planted, it copies the cache's gauge and not its counts.
  "inf_canary_ql_cache_counts_unpublished crate-test infinityd test:ql_page ql_counters query_cache_misses moves by its own count"
  # L5: every cell domain `used_memory` sums from the node's state is a cell-sum row of the
  # attribution domains. Planted, the statement cache's row is dropped from that list.
  "inf_canary_ql_cache_domain_unlisted crate-test inf-server lib every_node_memory_domain_is_a_cell_sum_attribution_domain query_statement_cache_bytes: no cell-sum domain row"
  # ADR-0238 D5.3: a compile's validity reads the keyspace's catalog epoch, namespace DDL
  # folded in. Planted, the view's epoch is the index registry's alone, and a statement over a
  # namespace with no index, dropped and created again, is served its stale compile.
  "inf_canary_ql_cache_epoch_index_only crate-test inf-server lib a_namespace_recreated_without_an_index_recompiles no index: a stale compile served"
  # ADR-0238 D5.1: a cell's statement cache keys under the node's secret. Planted, the cell
  # builds it with the fixed test secret, and its key is not the node's derivation.
  "inf_canary_ql_cache_fixed_hasher crate-test inf-server lib the_statement_cache_hashes_with_the_node_secret is not the node secret"
  # ADR-0238 D5.5: MAINTAIN sets the cell's statement-cache gauge from its bytes. Planted, it
  # leaves the gauge at 0.
  "inf_canary_ql_cache_gauge_unset crate-test inf-server lib the_statement_cache_gauge_reads_its_bytes the gauge is not the cache"
  # ADR-0238 I3: an entry is its text. Planted, the walk matches on the hash alone.
  "inf_canary_ql_cache_hash_is_identity crate-test inf-query lib a_shared_hash_is_two_entries answered another program"
  # ADR-0238 D5.2: the cap is checked before the lookup. Planted, it is left to the compile
  # after the lookup, and a resident statement over a lowered cap is served.
  "inf_canary_ql_cache_hit_before_cap crate-test inf-query lib a_resident_statement_over_a_lowered_cap_is_refused was served"
  "inf_canary_ql_cache_hit_before_cap crate-test inf-query lib a_text_past_the_ceiling_is_refused_before_the_lookup was looked up"
  # ADR-0238 D5.1: the statement cache hashes under its own key. Planted, it hashes under the
  # fixed secret's derivation, and the chosen statements share one chain.
  "inf_canary_ql_cache_public_hash crate-test inf-query lib chosen_statements_spread_under_a_drawn_secret longest chain"
  # Each base-form `INF.QL` call that reaches its handler's exit is counted in the arm that
  # answers it, a page or its line's class. Planted, a page broken after its stream opened
  # answers its line and counts nothing.
  "inf_canary_ql_count_skips_abandoned crate-test inf-server lib query_counters_partition_every_answer query_rejections_internal by its own count"
  # A count page's body is `[count, scanned]`. Planted, the two are swapped.
  "inf_canary_ql_count_swapped crate-test inf-server lib a_count_page_is_the_cursor_then_its_count_then_what_it_scanned assertion"
  "inf_canary_ql_count_swapped crate-test infinityd test:ql_page ql_page_count page 0"
  # A cursor binds its index's id and generation (ADR-0241 D4.1). Planted, the decoder compares
  # neither, so the old cursor of a rebuilt or re-created index pages once the index serves again.
  "inf_canary_ql_cursor_binding_ignored m45-ql-ddl ql-cursor-moved:"
  # And over a power cut: a cursor whose index was built again before it pages the new one.
  "inf_canary_ql_cursor_binding_ignored m45-index-equiv cut-cursor: --sweep 96 --seed 0xD5EE0000"
  # An index cursor stands on a (key, document) pair (ADR-0241 D4.1). Planted, its key alone is
  # read back, and the documents under it are repeated or lost: after a power cut, and in the arm
  # that cuts nothing.
  "inf_canary_ql_cursor_key_alone m45-index-equiv cut-cursor: --sweep 96 --seed 0xD5EE0000"
  "inf_canary_ql_cursor_key_alone m45-index-equiv kept-cursor: --sweep 96 --seed 0xD5EE0000"
  # The DDL rounds with no DDL sent: no old cursor meets a moved index. The line names its
  # count, since a green life prints the clause's name in the scenario's.
  "inf_canary_ql_dst_vacuous m45-ql-ddl rounds_moved"
  # The storm with every statement abandoned after its first page: no storm statement drains
  # across pages. The row names that count, not the clause, which the same plant's
  # `merges_late` line prints too.
  "inf_canary_ql_dst_vacuous m45-ql-storm multi_page_drained"
  # The same plant leaves the fetch race chunked, so a merge spans reaps and applies a
  # step after the one it was sent before: the race's one open link, read per life.
  "inf_canary_ql_dst_vacuous m45-ql-storm merges_late"
  # The TTL life with no deadline set: no crossing leg meets an expired record, so no wave's
  # crossing reaps.
  "inf_canary_ql_dst_vacuous m45-ql-ttl crossings_reaped"
  # A stub's fetch serves its own member, found by its full key (ADR-0237 D8.2). Planted, the
  # entry's first member is served, so an alias holding the entry stands for a gone pk.
  "inf_canary_ql_fetch_any_member crate-test inf-server lib a_peer_stub_fetch_reads_its_own_member_at_the_reads_clock gone while an alias holds its entry"
  "inf_canary_ql_fetch_any_member crate-test inf-server lib an_own_cell_stub_fetch_reads_its_own_member_at_the_reads_clock own cell, gone while an alias holds its entry"
  # A page holds receivers of one chunk at every suspension; a document read whole on its
  # coordinator's cell is written in that step (ADR-0241 D2.4). Planted, the page yields once
  # holding the read, and a Pending reads it on the gauge.
  "inf_canary_ql_fetch_here_across_yield crate-test inf-server lib a_statement_holds_one_chunk_a_receiver_at_every_suspension B held at a Pending, past 655,360 B"
  "inf_canary_ql_fetch_here_across_yield crate-test inf-server lib a_scan_stub_changed_between_its_leg_and_its_fetch_is_its_record_now B held at a Pending, past 131,072 B"
  # A stub's fetch's inline answer, a peer's or read here, is the page's pair (ADR-0237 D8.4).
  # Planted, it is read as no record, so a stub shrunk under one leg since its leg is dropped.
  "inf_canary_ql_fetch_inline_dropped crate-test inf-server lib a_stub_fetch_from_a_peer_holds_its_inline_item_or_answers_its_refusal read as nothing"
  "inf_canary_ql_fetch_inline_dropped crate-test inf-server lib an_own_cell_stub_fetch_judges_its_member_at_the_read_and_holds_it own cell, a match: its pair"
  # A fetched stub's reply takes its leg's receiver, so a page holds D2.3's count (ADR-0241
  # D2.3). Planted, the fetch takes a new receiver: past the count at one cell and at 32.
  "inf_canary_ql_fetch_new_receiver crate-test inf-server lib a_fetched_stub_takes_its_legs_receiver past the page's receivers, D2.3's count"
  # A stub's fetch the index gate refuses answers the refusal's class (ADR-0237 D8.4).
  # Planted, it answers an absent record, consumed, and the page goes on without it.
  "inf_canary_ql_fetch_refused_absent crate-test inf-server lib a_peer_stub_fetch_reads_its_own_member_at_the_reads_clock the gate's refusal"
  "inf_canary_ql_fetch_refused_absent crate-test inf-server lib a_stub_fetch_from_a_peer_holds_its_inline_item_or_answers_its_refusal a refused fetch answered a record"
  "inf_canary_ql_fetch_refused_absent crate-test inf-server lib an_own_cell_stub_fetch_reads_its_own_member_at_the_reads_clock own cell, the gate's refusal"
  # A fetch judges its record by the legs' one residual at the read on its owner (ADR-0237
  # D8.3). Planted, the stub's fetch skips it, and a version rewritten to fail it is served.
  "inf_canary_ql_fetch_unjudged crate-test inf-server lib a_peer_stub_fetch_reads_its_member_and_judges_it_at_the_read rewritten to fail"
  "inf_canary_ql_fetch_unjudged crate-test inf-server lib an_own_cell_stub_fetch_judges_its_member_at_the_read_and_holds_it own cell, rewritten to fail the residual"
  # On the wire: a fair coin a step merges a turned `t` into a stub's document between its
  # leg and its fetch, so one fetch in two reads a version the statement rejects.
  "inf_canary_ql_fetch_unjudged m45-ql-storm ql-serve:"
  # A first round whose send meets `NoUnit` with a leg in flight settles the
  # oldest leg and sends again (ADR-0177 D4): planted, it answers the send's line.
  "inf_canary_ql_first_round_no_unit_refuses crate-test inf-server lib a_first_round_under_one_unit_settles_its_oldest_leg_and_sends_again the page under one unit"
  # One document's fuel is capped at (QL_SCAN_QUOTA − 2) × the scale (ADR-0245 D7.4), the
  # wire's reading of the cap. Planted, the cap is the value before a residual was charged.
  "inf_canary_ql_fuel_cap_built crate-test infinityd test:ql_page ql_page_fuel a residual past the cap is served"
  # A leg whose residual runs out of fuel is counted on its cell where its error's line is
  # chosen. Planted, the line is answered and nothing counted.
  "inf_canary_ql_fuel_uncounted crate-test infinityd test:ql_page ql_counters query_fuel_exhaustions moves by its own count"
  # The coordinator places a leg's position in T by its pk: a pk of another
  # cell is the leg's internal error, never a pair (ADR-0141 D2).
  "inf_canary_ql_gather_foreign_pk crate-test inf-server lib a_pk_of_another_cell_is_the_legs_internal_error a foreign pk was taken"
  # A statement holds its legs' replies as receivers of one chunk each, a leg
  # a cell and one a refill round, and a document read whole on its coordinator's
  # cell within its own bound (ADR-0241 D2.3, D2.4): planted, each keeps twice its
  # capacity, past its bound and the cell's high-water past the receivers'.
  "inf_canary_ql_gather_held_doubled crate-test inf-server lib a_whole_read_in_a_buffer_past_its_bound_is_held_within_it past 16,779,798 B"
  "inf_canary_ql_gather_held_doubled crate-test infinityd test:ql_page ql_page_refill past its receivers"
  # A reply a peer leg or a send answered whole moves as itself, its outcome kept
  # (ADR-0190 D1): planted, it is pasted into a fresh reply whose outcome reads Success.
  "inf_canary_ql_kept_reply_pasted crate-test inf-server lib every_failure_answers_its_line_with_outcome_error answered as an error"
  "inf_canary_ql_kept_reply_pasted crate-test inf-server lib a_peer_legs_error_reaches_the_pump_as_an_error the relayed line is an error"
  # A resumed leg refused stale under a live binding: a line where none is allowed.
  "inf_canary_ql_live_binding_refused m45-ql-storm ql-line:"
  # A statement rejection's class is its kind's: the missing index is its own class, apart
  # from the catalog's. Planted, it is counted as a resolution.
  "inf_canary_ql_no_access_path_as_resolution crate-test inf-server lib query_counters_partition_every_answer query_rejections_no_access_path by its own count"
  # A statement's last page carries the null cursor, never SCAN's "0".
  "inf_canary_ql_page_end_zero crate-test infinityd test:ql_page ql_page_rows a page is a two-element array"
  "inf_canary_ql_page_end_zero crate-test infinityd test:ql_page ql_page_none assertion"
  "inf_canary_ql_page_end_zero crate-test infinityd test:ql_page ql_page_limit assertion"
  # A `$key` point's leg goes to its key's owner wherever the connection landed (ADR-0237
  # D8.7). Planted, the point runs on the coordinator, and a key another cell owns reads absent.
  "inf_canary_ql_point_runs_here crate-test infinityd test:ql_page ql_page_point the point's pair"
  # A leg's counter opens with its program's reading spent (ADR-0245 A1.2), on a scan leg and
  # an index leg. Planted, it opens with nothing spent and a program is read for free.
  "inf_canary_ql_reading_uncharged crate-test inf-query test:leg a_leg_charges_its_programs_reading_on_a_scan_leg a leg read its program for no unit"
  "inf_canary_ql_reading_uncharged crate-test inf-query test:leg a_leg_charges_its_programs_reading_on_an_index_leg a leg read its program for no unit"
  # `judge` charges a record's residual steps to its leg's work (ADR-0245 D7.1, D7.2), on a
  # scan leg and an index leg. Planted, nothing is charged and a leg reads its quota of records.
  "inf_canary_ql_residual_uncharged crate-test inf-query test:leg a_leg_charges_its_residual_on_a_scan_leg a scan leg consumed past its quota"
  "inf_canary_ql_residual_uncharged crate-test inf-query test:leg a_leg_charges_its_residual_on_an_index_leg an index leg consumed past its quota"
  # At the wire (the storm's `price` leg, ADR-0241 D6 with A2.1): planted, a leg judges its
  # cell's records uncharged in one loop iteration, and the scanned cell's p99.9 passes 2 ms.
  "inf_canary_ql_residual_uncharged binary scan-storm scan-storm-red --leg price"
  # A refused round answers its highest rank, the first in cell order of
  # it: planted, the first failure is kept whatever its rank.
  "inf_canary_ql_round_rank_first crate-test inf-server lib a_refused_round_answers_its_highest_rank_first_in_cell_order ranks 0, 1"
  # A page holds a leg a cell and min(2, 32 − cells) refill rounds: one count its gather,
  # merge and test read (ADR-0241 D2.3). Planted, it keeps a receiver for a fetched stub.
  "inf_canary_ql_rounds_reserve_fetch crate-test inf-server lib a_pages_receivers_are_a_leg_a_cell_and_its_rounds cells 1: D2.3's rounds and receivers"
  # A scan page's stub is fetched at (b"", pk) on its owner as a point (ADR-0237 A2, D8.2's
  # Scan row). Planted, the peer refuses the row as it refused every Scan fetch before.
  "inf_canary_ql_scan_fetch_refused crate-test inf-server lib a_scan_pages_stub_is_fetched_as_a_point_on_its_owner the row is served"
  # Consent is syntax (ADR-0238 D1): a statement with no key condition is the documented
  # rejection, never a scan. Planted, the compiler's no-access-path arm compiles a scan with
  # every conjunct residual: the golden's rejection line, and the wire's, answer a page.
  "inf_canary_ql_scan_inferred crate-test inf-query test:partiql_suite partiql_suite_matches_golden golden mismatch"
  "inf_canary_ql_scan_inferred crate-test infinityd test:ql_page ql_page_scan_consent is refused without consent"
  # A `.SCAN` token is void in every run but its own (ADR-0231 D5): a boot's stamps start again,
  # so the table it rebuilds repeats the old one's. Planted, the run is not compared, and a
  # token kept over a power cut pages the new table.
  "inf_canary_ql_scan_run_ignored m45-index-equiv cut-scan: --sweep 96 --seed 0xD5EE0000"
  # Only an index served by every cell answers a page. Planted, the compiler and each leg's two
  # gates take an index in any state: a boot's walk serves what it has not walked.
  "inf_canary_ql_serves_unready m45-index-equiv equiv-unready: --sweep 96 --seed 0xD5EE0000"
  "inf_canary_ql_serves_unready m45-ambient ql-untouched: --sweep 96 --seed 0xD5EE0000"
  # ADR-0238 D5.2: the compiler and the statement cache share one size gate, its ceiling held
  # whatever cap a caller passes. Planted, the caller's cap alone, and a text past the ceiling
  # compiles under no lowered cap.
  "inf_canary_ql_statement_cap_unceiled crate-test inf-query lib a_text_past_the_ceiling_is_refused_before_the_lookup was admitted"
  # A record a leg cannot pay is left whole for the next leg (ADR-0245 D7.3, D7.4): a leg at
  # its start is handed the cap; an unpaid record is not consumed, not counted, and is charged
  # its hand-off and its meter. Each plant breaks one of them.
  "inf_canary_ql_unpaid_at_start crate-test inf-query test:leg a_record_a_leg_cannot_pay_is_judged_by_the_next a leg sent 17 answers its own position"
  "inf_canary_ql_unpaid_consumed crate-test inf-query test:leg a_record_a_leg_cannot_pay_is_judged_by_the_next a match lost"
  "inf_canary_ql_unpaid_counted crate-test inf-query test:leg a_record_a_leg_cannot_pay_is_judged_by_the_next the summed ScannedCount"
  "inf_canary_ql_unpaid_meter_uncharged crate-test inf-query test:leg an_unpaid_records_meter_is_charged_with_its_handoff an unpaid record's meter uncharged"
  # A boot's cells flip an index to `Ready` one after another, and a leg on one not there yet
  # refuses as not ready (ADR-0216 D7). Planted, it refuses as moved, and a statement of an index
  # that did not move is told to be issued again: one resumed under its cursor, and a fresh one.
  "inf_canary_ql_unready_as_moved m45-index-equiv cut-cursor: --sweep 96 --seed 0xD5EE0000"
  "inf_canary_ql_unready_as_moved m45-index-equiv equiv-window: --sweep 96 --seed 0xD5EE0000"
  # In DST (ADR-0229 F1): the queue's byte mark is never read, so only the count stops the reader,
  # and one client's 64 KiB SETs queue past the mark and one frame.
  "inf_canary_queue_bytes_unmarked m45-request-bytes queue.bound"
  # ADR-0229 D7: the same on the wire, its pump held by a checkpoint while the burst arrives.
  "inf_canary_queue_bytes_unmarked crate-test infinityd test:queue_burst a_burst_behind_a_checkpoint_queues_the_mark_and_one_frame queue-bound"
  # ADR-0229 D7 (K29): a command the pump holds leaves its queue's charge.
  "inf_canary_queue_held_uncharged crate-test inf-server lib a_held_command_stays_charged_until_its_release the held command left"
  # A queued index is in no plan: a write measures the holders and the one building index
  # alone (ADR-0223 table 2). Planted, a queued index is measured as a holder.
  "inf_canary_queued_is_live crate-test inf-store test:index_maint_meter a_queued_index_is_measured_by_no_write queued index 2 measured / holds entries"
  # ADR-0240 A1.5: a quiet node's drain ends within the shipped stop deadline, on injected time
  # and at the binary. Planted, a cell drains 11 s after its stop is asked for.
  "inf_canary_quiet_drain_slow crate-test inf-sim/dst test:tier_turn a_quiet_drain_ends_within_the_shipped_stop_deadline STOP-DEFAULT"
  "inf_canary_quiet_drain_slow crate-test infinityd test:graceful_stop a_quiet_stop_at_the_shipped_default_exits_zero QUIET_STOP:"
  "inf_canary_quiet_drain_slow m2-clean-stop STOP-DEFAULT"
  # A QUIT the pump runs empties the queue behind it. Planted, the queue is kept, and the SETs
  # behind the QUIT run.
  "inf_canary_quit_keeps_queue m0-capacity post-quit-ran --close-leg deferred-quit"
  # A SET that asks nothing leaves its pump for its cold record's read (ADR-0278 D9). Planted, it reads on
  # the pump, and a warm write of another connection waits behind it.
  "inf_canary_read_lane_never crate-test inf-sim lib a_cold_write_holds_no_other_connection read-held-the-pump"
  # A write leaves for its read while a task is free for its lane (ADR-0278 D9). Planted, it leaves with
  # sixteen lanes open, and waits in line for extents it does not need.
  "inf_canary_read_lane_waits_in_line crate-test inf-sim lib extents_hold_no_cold_write extent-held-a-cold-write"
  # No more lanes read than the cold queue has in flight (ADR-0278 D9). Planted, eight fill a queue of one
  # and its four, and a client's write is refused.
  "inf_canary_read_lanes_past_the_queue crate-test inf-sim lib a_read_queue_of_one_refuses_no_cold_write cold-queue-filled"
  # A read lists at most IDX_READ_REAPS_MAX expired records to reap after it, a scan leg's and
  # an index read's (ADR-0241 D7). Planted, the cap is no cap at both listing sites.
  "inf_canary_read_reaps_uncapped crate-test inf-store lib a_scan_leg_reaps_at_most_its_cap_of_expired_records the list's reaps"
  "inf_canary_read_reaps_uncapped crate-test inf-query test:leg an_index_read_reaps_at_most_its_cap_of_expired_records the list's reaps"
  # ADR-0229 D7: the reader's admit test runs before each frame. Planted, it runs once a buffer.
  "inf_canary_reader_admits_per_buffer m45-request-bytes queue.bound"
  # ADR-0123 A2 rule 2: a closed slot's reader keeps the bytes read before its end. Planted,
  # `Closed` drops them.
  "inf_canary_reader_dropped_at_closed m0-capacity pre-eof-unrun --close-leg half-close-stopped"
  # ADR-0229 D7: a pop at both low waters resumes a stopped reader. Planted, its client waits.
  "inf_canary_reader_never_resumes m45-request-bytes quiescence.mark"
  # ADR-0229 D7: a reader resumes at both low waters. Planted, at the count's alone.
  "inf_canary_reader_resumes_above_low crate-test inf-server lib a_reader_resumes_at_both_low_waters_alone resume-low"
  # A first read of a value may read an extent, so it asks for a follower's half (ADR-0255 D3).
  # Planted, it asks for one credit, and 1,100 of them hold every one beside the victim.
  "inf_canary_reads_take_all crate-test inf-sim lib a_command_is_answered_beside_more_reads_than_credits victim-held"
  # Extents keep half of the lanes' tasks (ADR-0278 D9). Planted, reads take all sixteen, and a blob write
  # waits for a cold read.
  "inf_canary_reads_take_every_task crate-test inf-sim lib reads_hold_no_blob_write read-held-an-extent"
  # A reap weighs every entry its hook offers a tree, found or not (ADR-0223 A1 rule 1).
  # Planted, only an entry the tree held weighs, and a tick reaps past its budget.
  "inf_canary_reap_entry_found_only crate-test inf-store test:index_maint_meter a_reap_weighs_the_entries_it_offers 45 expired such reaped in one tick"
  # A slice reads its walking index's state after each unit, so a walk its own reap's hook
  # parked never wraps (ADR-0223 A1 rule 3). Planted, the read is skipped, the slice wraps
  # and the tick ends a walk whose token is dead.
  "inf_canary_reaped_walk_ends crate-test inf-store test:index_maint_meter a_walk_its_reap_parked_is_never_published a walk ends while its token lives"
  # The end of stream ends the receive (ADR-0196 A1.3). Planted, the end-of-stream arm re-arms
  # the half-closed slot, and the net refuses an arm after its EOF.
  "inf_canary_rearm_after_eof m0-capacity recv-armed-after-eof --close-leg half-close"
  # ADR-0229 D7: a receive is armed once the kept bytes ran out. Planted, over a stash.
  "inf_canary_rearm_on_resume crate-test inf-server lib a_pipeline_past_the_count_stops_there_and_resumes_in_order a receive armed over a stash"
  # ADR-0229 D7: the same on a node, over a tail near its pool's bytes: the kept bytes are lost.
  "inf_canary_rearm_on_resume m0-capacity STALL --close-leg queue-small-pool"
  # No leaf under a parent but the rightmost is left below its minimum (ADR-0139 D5); the
  # tree's `validate` reads the floor. Planted, a leaf a removal left short is not rebalanced.
  "inf_canary_rebalance_skipped crate-test inf-store lib no_leaf_but_the_rightmost_is_left_below_its_minimum Occupancy"
  # A REBUILD leaves the kept bit (ADR-0223 D18). Planted, it takes it, and step 4 no longer
  # counts the rebuilt index.
  "inf_canary_rebuild_forgets_kept crate-test inf-store test:index_maint_meter a_write_the_waiting_kept_cannot_hold_is_refused parked by an accepted write, after a"
  # A closed index's rebuild truncates its tree, so the walk begun after the loss leaves the
  # model (ADR-0139 A1.1). Planted, the rebuild keeps the tree the loss left stale, and the
  # next walk's begin, the one way into `Building`, asserts its queued tree empty first.
  "inf_canary_rebuild_keeps_tree crate-test inf-store test:index_prospect a_lost_bracket_closes_at_its_exit_and_reopens_when_its_rebuild_walks a queued tree is empty"
  # ADR-0156 D3: a dropped namespace's receipt waits for every job's result. Planted, the
  # terminal step ignores the jobs out: with the worker held, the cell test's MAINTAIN
  # publishes the receipt with jobs out, and the simulator's successor CREATE is accepted while
  # the dropped namespace's tier files are still on the disk.
  "inf_canary_receipt_jobs_out_ignored crate-test inf-server lib a_drained_namespaces_receipt_waits_for_its_jobs_out RECEIPT_WITH_JOBS_OUT:"
  "inf_canary_receipt_jobs_out_ignored m4-ns-lifetimes HELD-WORKER"
  # A write and a delete ask, after a wait, whether the record they chose still stands. Planted,
  # the recheck takes the first cold slot of the key's fingerprint for it: a key behind a
  # neighbour of its hash is never deleted, only answered `BUSY`.
  "inf_canary_recheck_first_candidate m4-tiered NEIGHBOUR"
  "inf_canary_recheck_first_candidate crate-test inf-server lib a_cold_key_behind_its_neighbour_is_deleted a cold key took its neighbour for itself"
  # What dies in a boot leaves no row in a loaded index, and what stands lacks none (ADR-0250
  # D9): a death unnoted in the images, the tail or by the wheel, the walk or a half of it left
  # out, a bound unread, a stopped store's trees committed.
  "inf_canary_reconcile_before_the_tail crate-test crash-matrix test:sidecar the_walk_reads_the_documents_after_the_logs_last_record"
  "inf_canary_reconcile_bound_ignored crate-test inf-store test:index_reconcile a_bound_crossed_commits_no_tree_of_its_store"
  "inf_canary_reconcile_charges_ignored crate-test inf-store test:index_reconcile a_document_s_evaluation_counts_among_the_charges"
  "inf_canary_reconcile_death_unnoted crate-test inf-store test:index_reconcile each_named_history_boots_to_the_documents_rows SC2"
  "inf_canary_reconcile_death_unnoted m45-index-equiv cut-cursor: --sweep 96 --seed 0xD5EE0000"
  "inf_canary_reconcile_first_member crate-test inf-store test:index_reconcile a_dead_document_leaves_its_live_aliases_their_rows SC3"
  "inf_canary_reconcile_nothing_put_back crate-test inf-store test:index_reconcile a_dead_document_leaves_its_live_aliases_their_rows SC3"
  "inf_canary_reconcile_nothing_put_back m45-index-equiv cut-cursor: --sweep 96 --seed 0xD5EE0000"
  "inf_canary_reconcile_one_index crate-test inf-store test:index_reconcile a_dead_document_leaves_its_live_aliases_their_rows SC3"
  "inf_canary_reconcile_slice_skips_a_row crate-test inf-store test:index_reconcile each_named_history_boots_to_the_documents_rows SC2"
  "inf_canary_reconcile_stop_commits crate-test inf-store test:index_reconcile a_bound_crossed_commits_no_tree_of_its_store"
  "inf_canary_reconcile_tail_unnoted crate-test inf-store test:index_reconcile each_named_history_boots_to_the_documents_rows SC2"
  "inf_canary_reconcile_tail_unnoted m45-index-equiv cut-cursor: --sweep 96 --seed 0xD5EE0000"
  "inf_canary_reconcile_walk_skipped crate-test crash-matrix test:sidecar a_deadline_past_at_the_boot_serves_no_row"
  "inf_canary_reconcile_walk_skipped crate-test inf-store test:index_reconcile each_named_history_boots_to_the_documents_rows SC2"
  "inf_canary_reconcile_walk_skipped m45-index-equiv cut-cursor: --sweep 96 --seed 0xD5EE0000"
  "inf_canary_reconcile_wheel_unnoted crate-test inf-store test:index_reconcile each_named_history_boots_to_the_documents_rows SC2"
  "inf_canary_reconcile_wheel_unnoted m45-index-equiv cut-cursor: --sweep 96 --seed 0xD5EE0000"
  # ADR-0257 D1: a record one byte past half its ring is long. Planted, the bound takes it, and
  # nothing after it would stop it.
  "inf_canary_record_bound_one_over crate-test inf-store test:tiered_ring_bounds the_longest_placeable_record_fits_the_ring_and_the_window bound.placeable(longest + 1).is_none()"
  # A resumed log walk passes no record unapplied. Planted, it passes a record it never applied,
  # so no room waits on it and no refusal fires: the model sees the record's key absent.
  "inf_canary_recover_skip_unapplied crate-test inf-server test:recover_replay_steps every_budget_recovers_the_state_of_the_unparked_boot BUDGET INDEPENDENCE at"
  # ADR-0202 D3: a listing may return a removed name beside a fresh one in one batch. Planted,
  # the dropped namespace's sweep steps over the name after a `Gone`, and that name stays.
  "inf_canary_recover_sweep_gone_steps_over crate-test inf-server test:recover_replay_steps the_sweep_removes_a_fresh_name_beside_a_repeat_in_one_batch MIXED: DROPPED"
  # ADR-0247 D4.2: nothing is recovered unsealed. Planted (`RecoverUnsealed`), a named file
  # with no footer is taken at the section's length.
  "inf_canary_recover_unsealed crate-test inf-store lib a_unit_that_names_an_unsealed_file_refuses_the_open_and_repairs_nothing NO REFUSAL"
  # ADR-0058 A1.1: a recovered file is dead where no slot names it. Planted, where its bytes say so:
  # an image that counts one byte too many takes a file away from under a live record.
  "inf_canary_recovered_dead_by_bytes crate-test inf-store lib an_image_that_counts_too_much_frees_no_file_that_a_slot_names FREED"
  # A receive that is armed is one receive (ADR-0179 D3). Planted, it is armed over the live one,
  # which nothing then names.
  "inf_canary_recv_armed_twice crate-test inf-runtime/uring test:driver_conformance a_receive_armed_twice_is_one_receive unnamed-operation"
  # ADR-0247 D4.4: each ref lies below the origin. Planted, one above it is passed over in silence.
  "inf_canary_ref_past_origin crate-test inf-store lib a_ref_at_or_above_the_origin_refuses_the_boot DANGLING REF"
  # ADR-0236 A2.1: a table that is all live is owed nothing. Planted, its refused writes begin one
  # checkpoint after another, each an image of the cell that gives nothing back.
  "inf_canary_refusal_begins crate-test inf-store lib a_table_all_live_is_owed_no_landing_whatever_it_refuses FOR NOTHING"
  "inf_canary_refusal_begins crate-test infinityd test:disk_budget a_namespace_all_live_begins_no_checkpoint_for_what_it_refuses FOR NOTHING"
  # ADR-0063 D3: a write that is only remembered as refused has a file copied from an eighth of it dead
  # on. Planted, any dead byte has a whole file copied, and the copies push the hot keys below the
  # mutable region: each write to one then needs bytes.
  "inf_canary_refusal_takes_thin_files crate-test inf-store test:tiered_room_need a_remembered_refusal_copies_no_file_of_which_less_than_an_eighth_is_dead A FILE FOR A FEW BYTES"
  "inf_canary_refusal_takes_thin_files crate-test inf-sim lib a_refused_write_beside_a_few_dead_bytes_leaves_the_hot_keys_in_place a file was copied for a few dead bytes"
  # ADR-0266 D2: the mutable region's dead bytes stand against no new key. Planted, they count as
  # bytes to come, and a client that takes its last batch back stays refused.
  "inf_canary_region_dead_counted crate-test inf-store test:tiered_disk_rooms a_budget_below_the_region_is_whole_again_once_its_keys_are_deleted FULL FOR GOOD"
  # ADR-0266 D6: where no file has a byte to give, a refused write has the region cut. Planted, it
  # waits for a client's next write, which is refused for it.
  "inf_canary_region_never_cut crate-test inf-store test:tiered_room_need a_refused_write_is_let_in_once_the_dead_bytes_of_the_region_are_given_back FULL FOR GOOD"
  "inf_canary_region_never_cut m4-diskfull REGION-ORACLE"
  # A ring the kernel refuses the hold of is no driver (ADR-0222 D3). Planted, the refusal is
  # dropped and the driver is given a pin.
  "inf_canary_registration_ignored crate-test inf-runtime/uring test:owner_hold a_ring_the_kernel_refuses_the_hold_of_is_no_driver a refused registration is no driver"
  # The registries drop a connection when its queue is empty, so a queued SUBSCRIBE's 0→1
  # precedes the close's 1→0 in one task. Planted, the removal runs at Closed, before the drain,
  # and the owner keeps counting the closed client.
  "inf_canary_registry_dropped_at_closed m0-capacity sub-count-after-close --close-leg subscribe-reset"
  # ADR-0053 D1: the head follows the flush once the window is within a slice of the budget. Planted, it
  # follows every flush, and a table far under its budget reads the disk for what it had in memory.
  "inf_canary_release_at_flush crate-test inf-store test:tiered_residency a_flushed_record_stays_in_memory_while_the_budget_holds_it the head left records the budget holds"
  "inf_canary_release_at_flush crate-test inf-server test:node_e2e a_record_the_budget_holds_is_read_from_memory a write read a record the budget holds from the disk"
  # A clean stop gives the hold back over no file write or sync (ADR-0222 D4). Planted, the
  # driver does not see the write the kernel still has.
  "inf_canary_release_early crate-test inf-runtime/uring test:owner_hold a_loop_released_over_a_file_write_keeps_the_directory_until_its_ring_ends the kernel still has a write of this ring"
  # A clean stop gives the hold back, so the next boot waits for nothing (ADR-0222 D4). Planted,
  # the hold is left to the ring's teardown.
  "inf_canary_release_missing crate-test inf-runtime/uring test:owner_hold a_released_loop_gives_the_directory_back_at_once a loop released over no file write gives the directory back"
  # A slab's release drops its occupant where it lies, after the counts and the free chain are
  # written (ADR-0194 D1's second note). Planted, it moves the occupant out as a take does and
  # drops it off its slot, at another address than the one the slab lent.
  "inf_canary_release_moves_occupant crate-test inf-foundation lib release_drops_the_occupant_where_it_lies release-moved"
  # A loan's whole pages go back to the kernel and no byte beside it moves (the connection queue's
  # reserve, ADR-0229 D7). Planted, the call is not made; or the range is rounded outward, over
  # the neighbours' bytes in its first and last page.
  "inf_canary_release_pages_none crate-test inf-alloc lib whole_pages_go_back_and_no_neighbours_byte_moves pages-kept:"
  "inf_canary_release_pages_outward crate-test inf-alloc lib whole_pages_go_back_and_no_neighbours_byte_moves neighbour-moved:"
  # ADR-0053 D1: the head follows slice by slice, and the cell does not park between two. Planted, an
  # idle cell on a pressed disk lets go of a slice a park, ten a second.
  "inf_canary_release_waits_out_a_park crate-test inf-sim lib a_head_far_behind_the_flush_meets_a_checkpoint_a_cut_and_a_pressed_disk HEAD-WAITS-OUT-A-PARK"
  # ADR-0266 D6: a write that all the dead bytes, given back, would not let in asks for nothing.
  # Planted, it is remembered, and has file after file copied.
  "inf_canary_remembers_what_nothing_lets_in crate-test inf-store lib a_write_that_no_dead_byte_would_let_in_is_not_remembered REMEMBERED"
  # ADR-0217 D7: replay's meter counts and refuses nothing. Planted, it starts
  # as a command's and refuses past the ceiling, and a delta the log holds
  # fails at boot.
  "inf_canary_removal_meter_refuses crate-test inf-store test:index_maint_meter a_spent_removal_meter_sweeps_and_the_write_applies a removal meter's spend refused the write"
  # A tail's states meet the ceiling, never the namespace's B (ADR-0223 D19). Planted, at B, and
  # a state admitted under a higher B discards every loaded tree.
  "inf_canary_replay_at_namespace crate-test inf-store test:index_sidecar a_tail_state_past_a_lowered_b_keeps_the_loaded_trees a loaded tree discarded by a lowered B"
  # A document replayed with a deadline logs an image at its first path write (ADR-0043 A1.2).
  # Planted, it logs a delta of a later life than its dated image, the shape only an earlier
  # build's log holds, and the boot after says it met one.
  "inf_canary_replay_dated_not_due crate-test inf-store test:replay_version a_replayed_store_is_the_live_one a delta of a later life than its dated image"
  "inf_canary_replay_dated_not_due m3-document REPLAY-FINDINGS --sweep 4"
  # Replay's ExpireAt is the second half of its image and moves no version (ADR-0043 A1.1).
  # Planted, it counts one: the next delta names the image's version and is dropped as stale.
  "inf_canary_replay_deadline_counts crate-test inf-store test:replay_version a_patch_after_a_dated_documents_checkpoint_is_there_after_a_restart the acknowledged patch"
  "inf_canary_replay_deadline_counts m3-document EQUIVALENCE --sweep 4"
  # ADR-0058 A1.2: the floor is added to the dead bytes the checkpoint's entry holds, and not kept
  # beside them: a death that both the entry and a replayed marker tell is counted twice.
  "inf_canary_replay_floor_adds crate-test inf-store test:tiered_replay a_death_the_entry_and_a_marker_both_tell_counts_once_on_the_shortest_records over-counts"
  # ADR-0058 A1.2: a file that replay took records from counts nothing dead, so no pressure finds it
  # after a crash: its bytes leave the disk at no landing, and its table refuses beside them.
  "inf_canary_replay_floor_left_out crate-test inf-store test:tiered_replay a_file_counts_the_shortest_record_for_each_slot_that_replay_took UNSEEN"
  "inf_canary_replay_floor_left_out crate-test inf-store test:tiered_compaction under_pressure_a_table_takes_back_the_files_a_crash_left_half_dead UNSEEN"
  # A log life is its frames' epoch (ADR-0043 A1.2). Planted, replay takes a frame's place in
  # its life for the life, and reads this build's own patches as a later life's.
  "inf_canary_replay_life_is_the_frame m3-document REPLAY-FINDINGS --sweep 4"
  # A dated document an earlier build patched without its first patch is told by the lives of its
  # deltas, whether or not the witness agrees (ADR-0043 A1.3 b). Planted, the witness judges it,
  # and 7 with 548 twice is read as this build's own.
  "inf_canary_replay_merge_by_witness crate-test inf-store test:replay_version a_log_an_earlier_build_carried_over_a_restart_reads_in_its_order the log holds"
  # That reading asks for a delta of a later life (ADR-0043 A1.3). Planted, two patches of one
  # life are read as an earlier build's.
  "inf_canary_replay_merge_in_one_life crate-test inf-store test:replay_version a_log_an_earlier_build_carried_over_a_restart_reads_in_its_order the log holds"
  "inf_canary_replay_meter_refuses crate-test inf-store test:doc_durability a_delta_whose_walk_passes_the_ceiling_replays TooManyEntries"
  # Replay reads no path entry limit (ADR-0217 D7, ADR-0244 D1). Planted, replay starts at
  # the store's limit, and a delta whose walk passed it is refused at boot.
  "inf_canary_replay_reads_limit crate-test inf-store test:doc_durability a_delta_replays_into_a_store_below_its_walk the delta replays into a store at v = 1"
  # A replay cannot refuse a record: its refusal stops every tree it measures (ADR-0223 D19).
  # Planted, the loaded trees stay live over the record they did not take.
  "inf_canary_replay_refusal_keeps_live crate-test inf-store test:index_sidecar one_refused_tail_record_discards_every_loaded_tree a loaded tree kept after a refused record"
  # Replay maintains each record it applies (ADR-0072 D4): over a tree loaded from a sidecar
  # nothing else supplies the tail's rows. Planted, it maintains none: a cursor kept over the
  # cut pages the stale tree, a fresh statement does, and the check after finds it so.
  "inf_canary_replay_skips_maintenance m45-index-equiv cut-cursor: --sweep 96 --seed 0xD5EE0000"
  "inf_canary_replay_skips_maintenance m45-index-equiv equiv-window: --sweep 96 --seed 0xD5EE0000"
  "inf_canary_replay_skips_maintenance m45-index-equiv equiv-tree: --sweep 96 --seed 0xD5EE0000"
  # A connection's reply account is 32 receivers (ADR-0229 D8). Planted, it is eight, which paces a
  # pipeline within the bound.
  "inf_canary_reply_account_short crate-test inf-server lib a_client_that_does_not_read_is_held_at_its_account the account filled"
  # The hold table's answer while its cell holds no read hold is one load and one branch: it
  # never reads the listing (ADR-0229 D9). Planted, the branch is gone and every free or rewrite
  # probes the listing; the store-tier test sees a listing it must not read. Its cost is read
  # on the shipped node apart, on a quiet box.
  "inf_canary_reply_answer_probes_always crate-test inf-store lib an_answer_with_no_hold_in_the_cell_reads_no_listing"
  # ADR-0229 A2, in m45-reply-retained (the port fed by the armed effect log): step_arm's
  # drain removed, its Asked lands in the serve's or a command's batch, the step-kind table.
  "inf_canary_reply_ask_merged m45-reply-retained carries.Asked"
  # A connection keeps its bit while a stream of it owes a step. Planted, its turn clears it.
  "inf_canary_reply_bit_cleared_early crate-test inf-server lib a_connection_with_a_second_step_takes_a_second_turn second-step-forgotten"
  # A Cancel leaves on the progress lane, whatever data credits are out (ADR-0249 D3, F12). Planted,
  # it waits for one, so a stop with every credit out keeps the stream's slot.
  "inf_canary_reply_cancel_on_data crate-test inf-server lib a_cancel_leaves_with_every_data_credit_out cancel-waits-on-data"
  # The retained cap's order is the cell's, over every store (ADR-0229 D9; ADR-0224 D1).
  # Planted, a victim in another store is left for that store's next step, and the step ends
  # with the account over its cap.
  "inf_canary_reply_cap_other_store_later crate-test inf-store lib a_victim_in_another_store_is_freed_in_the_step_that_passes_the_cap at most its cap"
  # In m45-reply-retained: database 1's held version is the victim of database 0's DEL.
  "inf_canary_reply_cap_other_store_later m45-reply-retained retained.bound"
  # Planted, the cap reads the lent store's versions alone: a Queued version in another store
  # waits while the step revokes its own Held one.
  "inf_canary_reply_cap_own_store_only crate-test inf-store lib the_cap_frees_the_oldest_queued_version_in_another_store_first the Queued version freed"
  # In m45-reply-retained: database 0's own Held version revoked before database 1's older one.
  "inf_canary_reply_cap_own_store_only m45-reply-retained retained.order"
  # The cap frees the oldest Queued version before it revokes a Held one (ADR-0229 D9).
  # Planted, it skips the queue and revokes a Held version while a Queued one waits.
  "inf_canary_reply_cap_skips_queued crate-test inf-store lib the_cap_frees_the_oldest_queued_version_in_another_store_first the Queued version freed"
  # In m45-reply-retained: a reader's cancel leaves a Queued version when a DEL passes the cap.
  "inf_canary_reply_cap_skips_queued m45-reply-retained retained.order"
  # The assembly holds the widest command's receivers to the account's bound (ADR-0249 D8).
  # Planted, the bound is one short: from 30 cells an index page's want is the whole of it.
  "inf_canary_reply_capacity_short_one crate-test inf-server lib the_widest_command_fits_an_empty_account_at_every_cell_count account-short: 30 cells are refused"
  # A version is charged at least the least charge (ADR-0229 D9), so a retiring step frees at
  # most its charge over it in versions. Planted, a version is charged its bytes, and one step
  # keeps more versions than the cap over the least charge, and frees past its bound.
  "inf_canary_reply_charge_below_floor crate-test inf-store lib a_retiring_step_frees_at_most_its_charge_over_the_least_charge over the least charge"
  # In m45-reply-retained: bodies under the least charge fill a 256 KiB cap, then a larger one retires.
  "inf_canary_reply_charge_below_floor m45-reply-retained retained.step_frees"
  # A slot that cannot send reserves nothing, so its queue runs to its end (ADR-0229 D10). Planted,
  # it keeps its charges, and the run-out waits on them for good.
  "inf_canary_reply_charge_kept_on_drop crate-test inf-server lib a_close_runs_a_held_queue_to_its_end reply-close"
  # `Closed` wakes a pump that holds a command (ADR-0229 D10). Planted, it does not, and the slot
  # keeps its queue for good.
  "inf_canary_reply_close_leaves_held crate-test inf-server lib a_close_runs_a_held_queue_to_its_end reply-close"
  # A close owes the Cancel of each of its streams with no step out, its reply's turn come or not.
  # Planted, it tells no cursor, and a stream behind a head that waits keeps its producer's slot.
  "inf_canary_reply_close_wants_nothing crate-test inf-server lib a_close_cancels_every_stream_before_its_turn cancel-waits-its-turn"
  # A subscribe-family command whose confirmations its account holds takes their receivers at once
  # and writes them as one reply (ADR-0249 D2). Planted, its windows are a receiver wide, and a
  # message comes between two of its confirmations.
  "inf_canary_reply_confirm_in_windows crate-test inf-server lib no_message_stands_between_confirmations_the_account_holds confirm-split"
  # A confirmation is a reply, whatever a subscriber reads beside it (ADR-0249 D8). Planted, it is
  # written as a message is, so its bytes stand in the messages' column and a client that ends and
  # begins subscriptions without reading is never held.
  "inf_canary_reply_confirm_is_push m45-reply-account reply.columns"
  # A stream's chunk copied into the output takes its receiver's charge with it (ADR-0229 D8).
  # Planted, the receiver stays beside the copy, and a full account passes its bound by a chunk.
  "inf_canary_reply_copy_keeps_receiver crate-test inf-server lib a_copied_chunk_is_charged_once was charged twice"
  # A credit returned beside a step that waits owes the pass. Planted, it owes none.
  "inf_canary_reply_credit_owes_no_pass crate-test inf-server lib a_peers_routes_stop_at_its_credits_and_its_connections_step_in_turn credit-owes-its-pass"
  # The cursor (ADR-0249 D3): a search from where the last turn stopped. Planted, from the first
  # slot, so a connection whose answers return in time keeps every other from its step.
  "inf_canary_reply_cursor_restarts crate-test inf-server lib a_peers_routes_stop_at_its_credits_and_its_connections_step_in_turn step-out-of-turn"
  "inf_canary_reply_cursor_restarts crate-test inf-server lib no_connection_takes_a_second_turn_past_one_that_waits one-turn-a-lap"
  # A stream lost behind its first chunk ends what its connection reads: its frame's length would
  # count in whatever followed (ADR-0249 D4). Planted, the replies behind it are written there.
  "inf_canary_reply_cut_stream_followed crate-test inf-server lib nothing_follows_a_stream_cut_after_its_first_chunk cut-stream-followed"
  "inf_canary_reply_cut_stream_followed m45-reply-account reply.cut-followed"
  "inf_canary_reply_cut_stream_followed crate-test infinityd test:close_bytes a_document_flushed_under_its_reader_ends_at_its_cut cut-stream-followed"
  # A multi-key DEL applies the cap rule after each key, so the step passes the retained cap by
  # at most the one version it is retiring (ADR-0229 D9). Planted, the rule runs once after the
  # last key, and the account's high water passes the cap by every key's version.
  "inf_canary_reply_del_cap_once crate-test inf-store lib a_multi_key_del_applies_the_cap_rule_after_each_key more than the one version"
  # In m45-reply-retained (K39): one DEL of six held 256 KiB documents over a 1 MiB cap;
  # planted, the high water passes the cap and one charge.
  "inf_canary_reply_del_cap_once m45-reply-retained retained.bound"
  # `timeout` judges a connection whose head waits on its client's read (ADR-0229 D10): a reply
  # of another cell past what the client's socket holds, a send of it in flight. Planted, that
  # wait reads as the server's, and the client that reads nothing is still open at its deadline.
  "inf_canary_reply_destination_exempt m0-admission unread-kept"
  # The same for a pump that holds a command: the client's own bytes are in its way.
  "inf_canary_reply_destination_exempt m45-reply-account timeout.kept"
  # A revocation visits no holder: a writer's step returns no hold (ADR-0229 D9). Planted, it
  # returns the revoked version's holds in the writer's step.
  "inf_canary_reply_eager_revoke crate-test inf-store lib a_victim_in_another_store_is_freed_in_the_step_that_passes_the_cap returns no hold"
  # In m45-reply-retained: K39's DEL revokes held versions in a writer's step.
  "inf_canary_reply_eager_revoke m45-reply-retained retained.writer_returns_none"
  # No byte of a streamed frame enters `out` at its open: the bulk header leads the first chunk,
  # so a stream lost before it answers one whole error (ADR-0229 D4). Planted, the header is
  # written at the open, and a lost stream's client reads a header and then the refusal.
  "inf_canary_reply_early_bulk_header crate-test inf-server lib a_stream_lost_before_its_first_byte_answers_one_whole_tryagain one whole refusal"
  # ADR-0229 A2: the held payload's Retired left out of the effect log; in m45-reply-retained
  # the store's charge reads above the port's books.
  "inf_canary_reply_effect_log_drops m45-reply-retained cell_counts"
  # A stream's open asks own bytes for what its emitter keeps, the least charge for a nested
  # document, before any step (ADR-0229 D9, I23). Planted, the open asks nothing for the
  # emitter, so the stream of a document two containers deep is charged nothing.
  "inf_canary_reply_emitter_uncharged crate-test inf-server lib a_nested_documents_stream_is_charged_its_emitter_at_the_open charged the least charge at its open"
  # I23's assert: no step's end finds the stream's heap past what its open asked. Planted, the
  # open asked nothing for the emitter, and the first step's end reads its frames.
  "inf_canary_reply_emitter_uncharged crate-test inf-server lib a_remote_json_get_streams_to_a_slow_reader_byte_for_byte passed the own bytes its open asked"
  # The only block, emptied, is a reply's again whatever it held, so it stays only where it fits
  # beside the promised receivers (ADR-0249 D8). Planted, it stays beside a full column.
  "inf_canary_reply_emptied_block_kept crate-test inf-server lib an_emptied_block_is_freed_beside_a_full_column emptied-block-kept"
  # An op whose reply may be a stream takes an entry of its connection before its send (ADR-0229
  # D5). Planted, it leaves with none, and its stream is open where no budget counts it.
  "inf_canary_reply_entry_untaken crate-test inf-server lib a_pipeline_opens_a_stream_for_each_of_its_receivers budget-gauge"
  "inf_canary_reply_entry_untaken m45-reply-account reply.unbudgeted"
  # A vacuity plant: m45-reply-retained's eviction phase skipped, so the engagement set's
  # eviction pairs are reached by no step and the run is VACUOUS on the first of them.
  "inf_canary_reply_eviction_phase_skipped m45-reply-retained unengaged-held-eviction"
  # A slot retires with its stream budget whole (ADR-0229 D5). Planted, a closing slot's pump
  # leaves its streams behind it, and the slot is vacated with an entry out.
  "inf_canary_reply_exit_before_cancel crate-test inf-server lib a_close_mid_stream_cancels_its_stream a slot retires with its stream budget whole"
  # A flush's holders learn at their own pull, a live version's by the store's instance (ADR-0229
  # A1.3). Planted, the pull reads the entry's state alone, and a flushed live version's holder
  # reads on in the new arena.
  "inf_canary_reply_flush_keeps_holds crate-test inf-store lib a_flushed_source_is_lost_at_its_holders_pull flushed live source"
  # In m45-reply-retained: a flat document's read, owning no bytes, pulls after FLUSHDB.
  "inf_canary_reply_flush_keeps_holds m45-reply-retained retained.no_stale_read"
  # A fan whose legs fold into one reply takes what fits beside the one it holds (ADR-0249 D8).
  # Planted, it takes a receiver a leg whatever fits, past the account's bound.
  "inf_canary_reply_fold_takes_all crate-test inf-server lib a_fan_takes_what_fits fold-takes-all"
  # A stream's generation is never reused while its counter can rise (ADR-0229 D4 as A1 reads
  # it). Planted, only the cell's first open raises the counter, so a reused slot mints its last
  # occupant's word again and a spent step names the new stream.
  "inf_canary_reply_generation_reused_early crate-test inf-server lib a_spent_identity_never_names_its_slots_next_occupant a spent word answers Stale"
  # Only `JSON.GET`'s whole form opens a stream (ADR-0229 D2, I31). Planted, the open ignores the
  # form, so a remote `JSON.GET k $`, or one of several paths, streams the whole document where its
  # owner answers the array or the object.
  "inf_canary_reply_get_form_unread crate-test inf-server lib a_remote_json_get_of_a_path_is_the_local_reply a path's reply is the local reply"
  "inf_canary_reply_get_form_unread crate-test inf-server lib a_remote_json_get_of_several_paths_is_the_local_reply a path's reply is the local reply"
  # The head is the oldest dispatched command, so a held one behind it reads nothing (ADR-0229 D10).
  # Planted, a held command reads as the client's while the head waits on its owner.
  "inf_canary_reply_held_is_destination crate-test inf-server lib a_held_command_beside_a_full_window_stops_no_emit head-wait"
  # A gather held for its receivers gives back the one it was popped with (ADR-0249 D8). Planted, it
  # keeps it: at 33 cells it waits for all 33 behind its own.
  "inf_canary_reply_held_keeps_one crate-test inf-server lib a_widened_grant_is_whole_or_gone a held command kept"
  "inf_canary_reply_held_keeps_one m45-reply-account quiescence. --cells 33"
  # A held command puts its pump to sleep only over an empty window. Planted, it sleeps beside the
  # replies it owes, with no byte in the output whose send would wake it.
  "inf_canary_reply_held_sleeps_in_window crate-test inf-server lib a_held_command_beside_a_full_window_stops_no_emit reply-stalled"
  # The open at the counter's end stops before its capacity test (I29). Planted, the capacity test
  # runs first, so an owner record is in use at the stop.
  "inf_canary_reply_ident_exhaustion_after_effects crate-test inf-server lib the_open_at_the_counters_end_stops_before_its_capacity_test in use at the stop"
  # A stream's identity is its cell's counter over its slot, never wrapping (ADR-0229 D4 as A1
  # reads it). Planted, the counter wraps to 1 at its end, so the open
  # there mints a spent word again where the plain cell stops.
  "inf_canary_reply_ident_generation_wraps crate-test inf-server lib a_spent_identity_never_names_its_slots_next_occupant never mints"
  # A step's index is read against S before it indexes (I30). Planted, it indexes unchecked, so a
  # step of index S panics where the plain table answers `Stale`.
  "inf_canary_reply_ident_index_unchecked crate-test inf-server lib a_step_of_index_s_or_past_answers_stale answers Stale"
  # An open refused at the count cap spends no identity (I34). Planted, the counter rises before
  # the capacity test.
  "inf_canary_reply_ident_refused_spends crate-test inf-server lib an_open_refused_at_the_count_cap_moves_no_counter spends no identity"
  # A stream that waits its turn is kept at its producer while its client takes its sends (ADR-0249
  # D9, K45 to K47). Planted, a silent client's are kept too: an open is refused past its silence.
  "inf_canary_reply_keep_silent crate-test inf-server lib a_silent_clients_stream_gives_way_to_an_open silent-kept"
  "inf_canary_reply_keep_silent m45-reply-keep stream.silent_reader_ends"
  # Planted, a Keep stamps its stream and none of the entries it holds: an open's bytes take the
  # version a live client waits for.
  "inf_canary_reply_keep_skips_entries crate-test inf-store lib a_kept_stream_is_stalled_at_no_clause a kept stream keeps its version"
  "inf_canary_reply_keep_skips_entries m45-reply-keep stream.live_reader_kept"
  # Planted, no Keep is sent: an open ends a live client's stream.
  "inf_canary_reply_keep_unsent crate-test inf-server lib an_open_at_a_full_cell_closes_no_client_that_reads a client that reads was closed"
  "inf_canary_reply_keep_unsent m45-reply-keep stream.live_reader_kept"
  # A gather's receivers are all taken before its first leg runs (ADR-0249 D8). Planted, a leg's is
  # taken at its answer: gathers of one pipeline each hold a part of what the head needs.
  "inf_canary_reply_leg_by_measured_length m45-reply-account quiescence."
  "inf_canary_reply_leg_by_measured_length m45-reply-account quiescence. --cells 33"
  # A held read's hold names its value's body, the version its stream reads (ADR-0229 D9).
  # Planted, it names a document's record, the body is freed inline under the read and taken
  # by the next document: in m45-reply-retained the reader's reply is not the document it read.
  "inf_canary_reply_live_body_shell m45-reply-retained reply.held_read"
  # A stream's receiver is reserved to one chunk before its first Next, so no chunk's arrival
  # allocates (ADR-0229 D4, D8). Planted, the open reserves nothing and the first chunk grows it.
  "inf_canary_reply_next_before_reservation crate-test inf-server lib the_receiver_is_one_chunk_reserved_at_the_open_and_freed_at_the_return the receiver is counted from the open"
  # A reply's byte moves only as its block grows, at most twice (ADR-0229 D8). Planted, the output is
  # one buffer grown a chunk at a time and cut back at each send, and a burst moves each byte 648 times.
  "inf_canary_reply_one_buffer crate-test inf-wire lib a_pipeline_moves_a_byte_at_most_twice moved past twice"
  # The request's pair bytes return with its first outcome, a stream's too (ADR-0229 D4). Planted,
  # an open stream holds them to the node's end.
  "inf_canary_reply_opening_credit_kept crate-test inf-server lib a_pipeline_opens_a_stream_for_each_of_its_receivers opening-credit"
  "inf_canary_reply_opening_credit_kept m45-reply-account reply.pair-kept"
  # A stream's own bytes revoked by a writer's cap rule leave their entry in that step (ADR-0229
  # D9 rule 3). Planted, the entry stays until the stream's next step, so stalled streams' revoked
  # own bytes overflow the table.
  "inf_canary_reply_own_bytes_entry_kept crate-test inf-store lib revoked_own_bytes_leave_no_entry the revoked own bytes' entry is free"
  # A publisher's own frames wait for its publish's count, and each meets the output limit as it is
  # held (ADR-0249 D10). Planted, none does until a sweep, and what waits behind a reply its client
  # does not read passes the limit.
  "inf_canary_reply_own_frames_unjudged crate-test inf-server lib a_publishers_waiting_frames_close_it_at_its_limit own-unjudged"
  "inf_canary_reply_own_frames_unjudged m45-reply-account reply.past-the-limit"
  # Each of a publish's own frames, one a pattern, meets the limit. Planted, the last alone does.
  "inf_canary_reply_own_judged_whole crate-test inf-server lib a_publisher_of_eight_patterns_is_owed_its_limit_and_one_frame own-judged-whole"
  "inf_canary_reply_own_judged_whole m45-reply-account reply.past-the-limit"
  # A pass leaves its flag clear whatever steps wait for a credit. Planted, it stands.
  "inf_canary_reply_pass_keeps_flag crate-test inf-server lib a_pass_is_owed_by_a_step_and_by_a_credit_beside_one pass-owed-over-a-spent-credit"
  "inf_canary_reply_pass_keeps_flag crate-test inf-server lib a_keep_is_staged_by_the_iteration_that_wants_it_and_the_cell_parks_after an iteration ended owing the pass"
  # A block half sent is held whole, so it is charged whole (ADR-0229 D8). Planted, the test reads
  # the unsent bytes, and a reservation takes room a sent prefix still holds.
  "inf_canary_reply_prefix_uncharged crate-test inf-server lib a_half_sent_block_is_charged_whole room was given twice"
  # In the simulator, a client that reads in draws leaves half-sent blocks behind.
  "inf_canary_reply_prefix_uncharged m45-reply-account reply.bound"
  # A pump that holds a command for room sleeps through no wake while a stream of its waits for its
  # turn (ADR-0249 D8). Planted, it sleeps until that turn, the room its output freed unread.
  "inf_canary_reply_pump_parks_at_cursor crate-test inf-server lib a_held_command_runs_while_a_stream_of_its_connection_waits_its_turn held-sleeps-at-cursor"
  # A push to a client whose kill is marked is dropped (ADR-0249 D10): what a subscriber is owed ends
  # at its limit and the message that passed it. Planted, it is held until the sweep closes the client,
  # behind an output limit's kill and behind `CLIENT KILL`.
  "inf_canary_reply_push_after_kill crate-test inf-server lib a_publish_behind_an_output_limits_kill_is_not_held pushed-after-kill"
  "inf_canary_reply_push_after_kill crate-test inf-server lib a_publish_behind_a_client_kill_is_not_written pushed-after-kill"
  # A message asks the allocator for its bytes in a block and no more (ADR-0249 D8). Planted, each
  # has a box of its own.
  "inf_canary_reply_push_allocates crate-test inf-server test:reply_account_alloc a_message_requests_nothing_past_its_block message-allocated"
  # In a block a message entered, the replies hold their own bytes and the messages the rest
  # (ADR-0249 D8). Planted, its whole capacity is the replies'.
  "inf_canary_reply_push_block_whole crate-test inf-wire lib blocks_read_as_their_model columns-walked"
  "inf_canary_reply_push_block_whole m45-reply-account reply.columns"
  # A `pubsub` class with neither limit is judged by the engine's own, 32 MiB (ADR-0249 D10).
  # Planted, it is not judged, and a subscriber that reads nothing is owed whatever is published.
  "inf_canary_reply_push_bytes_max_unread crate-test inf-server lib a_silent_subscriber_with_no_limit_is_closed_at_the_engines push-bytes-max-unread"
  "inf_canary_reply_push_bytes_max_unread crate-test inf-server lib a_subscriber_class_with_no_limit_has_the_engines push-bytes-max-unread"
  # A frame is never split (ADR-0229 D2, D8): a push that reaches a subscriber while its streamed
  # reply's frame is open in `out` follows the frame. Planted, it is written into `out` at once,
  # inside the frame.
  "inf_canary_reply_push_splits_frame crate-test inf-server lib a_push_mid_stream_follows_the_frame the frame is whole"
  # A command waits behind its own connection's replies alone, never behind a message (ADR-0249
  # D8). Planted, the test of its room reads both columns, and a subscriber that reads on under a
  # feed as fast is never answered.
  "inf_canary_reply_push_takes_room m45-reply-account reply.held-by-messages"
  "inf_canary_reply_push_takes_room crate-test inf-server lib a_message_takes_no_receivers_room stand in a command's way"
  "inf_canary_reply_push_takes_room crate-test inf-server lib a_subscriber_is_answered_whatever_its_messages_hold subscriber-held"
  "inf_canary_reply_push_takes_room crate-test inf-server lib a_subscriber_ends_its_messages_and_waits_for_its_replies_alone subscriber-held"
  "inf_canary_reply_push_takes_room crate-test inf-server lib a_subscribers_queued_commands_wait_for_its_replies_alone subscriber-held"
  # A push is charged from its append, behind an open frame too (ADR-0229 D8 item 4). Planted, the
  # frames that wait are held uncharged.
  "inf_canary_reply_push_uncharged crate-test inf-server lib a_frame_that_waits_is_charged is uncharged"
  # In the simulator, the walk over the messages behind an open frame passes the gauge.
  "inf_canary_reply_push_uncharged m45-reply-account reply.columns"
  # And whatever is queued behind that head exempts nothing (ADR-0229 D10). Planted, a queued
  # command does, and the client with a `PING` behind the reply it does not read is kept.
  "inf_canary_reply_queue_exempts m0-admission unread-queue-kept"
  # The same for a pump that holds a command, the rest of its pipeline queued behind it.
  "inf_canary_reply_queue_exempts m45-reply-account timeout.kept"
  # An op leaves only with a receiver of its connection's reply account (ADR-0229 D8). Planted, none
  # is reserved at PARSE, and a client that does not read fills its output past the bound.
  "inf_canary_reply_receiver_unreserved crate-test inf-server lib a_client_that_does_not_read_is_held_at_its_account reply-bound"
  # The same at the pump: a stream of remote and local replies is promised nothing.
  "inf_canary_reply_receiver_unreserved crate-test inf-server lib a_held_command_beside_a_full_window_stops_no_emit reply-bound"
  # The same in the simulator, three pipelines of keys on every cell.
  "inf_canary_reply_receiver_unreserved m45-reply-account reply.bound"
  # A reference is charged at least what its hold occupies (ADR-0229 D9 rule 1, I3): a const
  # assertion in plain builds, off in this plant's, beside its runtime twin. Planted, the charge is
  # halved and the twin reads it under the census's resident stride.
  "inf_canary_reply_reference_below_stride crate-test inf-store lib a_reference_is_charged_its_resident_stride charged at least its resident stride"
  # A clause's stretch of refusals ends where it admits what it refused (ADR-0249 D9). Planted, an
  # admission ends none, so refusals with a served open between them read as one.
  "inf_canary_reply_refusal_stretch_kept crate-test inf-store lib an_admission_ends_a_clauses_stretch_of_refusals ended the first"
  "inf_canary_reply_refusal_stretch_kept crate-test inf-store lib a_narrower_admission_ends_no_stretch_of_captures ended the first"
  "inf_canary_reply_refusal_stretch_kept m45-reply-keep stream.refusals_told"
  # A receiver is a count until a reply fills it (ADR-0229 D8). Planted, a reservation allocates and
  # frees a chunk, and a pipeline of small GETs asks the allocator for one each.
  "inf_canary_reply_reserve_allocates crate-test inf-server test:reply_account_alloc a_command_requests_no_byte_for_its_receiver receiver-allocated"
  # A held retirement lowers its store's `maxmemory` comparable as an inline free would, and the
  # retained free moves it no further (ADR-0229 OD-13). Planted, the arena's retained versions
  # stay in its report, and a hold flags its namespace.
  "inf_canary_reply_retained_in_comparable crate-test inf-store lib a_held_version_leaves_its_namespace_budget_at_its_retirement flagged its namespace"
  # RESPOND wakes a pump that holds a command once its receivers fit (ADR-0229 D8). Planted, it does
  # not, and a client that reads again is never answered.
  "inf_canary_reply_room_wake_dropped crate-test inf-server lib a_client_that_does_not_read_is_held_at_its_account reply-stalled"
  # The same in the simulator: a command waits for room with no reply and no message in its way.
  "inf_canary_reply_room_wake_dropped m45-reply-account reply.held-by-nothing"
  # A close owes its open stream's Cancel (ADR-0229 D5, I33). Planted, the close stages none, so
  # the producer's slot stays in use after the close drains.
  "inf_canary_reply_route_close_drops_cancel crate-test inf-server lib a_close_mid_stream_cancels_its_stream freed the owner's slot"
  # A close keeps its route until the step's result is read (ADR-0229 D5, I25). Planted, the close
  # frees it with the step out, so the closed connection's result is a stray.
  "inf_canary_reply_route_close_frees crate-test inf-server lib a_close_with_its_step_out_keeps_the_route_until_the_result no stray"
  # A route slot is freed when its result is read (I24). Planted, when its chunk is consumed, so the
  # turn that credit gives finds none.
  "inf_canary_reply_route_freed_at_consume crate-test inf-server lib a_peers_routes_stop_at_its_credits_and_its_connections_step_in_turn route-held-past-its-result"
  # A step's route is keyed by its peer and token (I24). Planted, by the token alone, so another
  # pair's live token takes this pair's route.
  "inf_canary_reply_route_key_drops_peer crate-test inf-server lib step_routes_keyed_by_peer another pair's live token is a stray"
  # A result whose key names no route is counted and moves nothing (I25). Planted, it takes the
  # peer's oldest route, so a stray's bytes reach a connection whose step is out.
  "inf_canary_reply_route_stray_takes_oldest crate-test inf-server lib a_stray_beside_a_step_out_reaches_no_connection reached no connection"
  # One token counter a pair, so two connections' steps never share a key (I24). Planted, the
  # counter does not move, and the second insert finds `Occupied`, the class-I assert.
  "inf_canary_reply_route_token_per_conn crate-test inf-server lib a_peers_routes_stop_at_its_credits_and_its_connections_step_in_turn names one route at most"
  # A send's buffer is the kernel's from its op's submission to its completion, so a
  # cancellation frees no buffer a send holds. Planted, the close that cancels a stream frees
  # its connection's send in flight, and the pool's release panics.
  "inf_canary_reply_send_freed_on_cancel crate-test inf-server lib a_close_mid_stream_cancels_its_stream released while its send is in flight"
  # Each slice of a bare unsubscription takes the receivers its confirmations fill, before its
  # turn and its first effect (ADR-0249 D2, D8). Planted, a slice past the first takes none, and a
  # client that reads nothing is written every confirmation, past its account.
  "inf_canary_reply_slice_unreserved crate-test inf-server lib a_slice_waits_for_its_room_before_its_turn confirm-unreserved"
  "inf_canary_reply_slice_unreserved m45-reply-account reply.bound"
  # A held version is charged at its retirement what its free releases, at least the least
  # charge (ADR-0229 D9). Planted, the source's bytes go uncharged, and a value over the least
  # charge is charged the least charge alone.
  "inf_canary_reply_source_uncharged crate-test inf-store lib a_held_version_is_charged_at_its_retirement_what_its_free_releases charged what its free releases"
  # In m45-reply-retained: K39's held 256 KiB documents charged the least charge; the cell's
  # counts read below the port's.
  "inf_canary_reply_source_uncharged m45-reply-retained cell_counts"
  # The first command PARSE finds no receiver for executes the stage before it is queued (ADR-0229
  # D8). Planted, the stage is left standing, and the feed's end trips over it.
  "inf_canary_reply_stage_left_standing crate-test inf-server lib a_full_account_leaves_no_command_staged_for_the_next_connection parse-stage-left"
  # ADR-0229 A2: a serve's drains skipped; its batch (its Pulled, its Ended) lands in another
  # step's, red on the step-kind table in m45-reply-retained, whichever effect it reads first.
  "inf_canary_reply_step_merged m45-reply-retained carries."
  # The cell does not park while the pass is owed. Planted, it does.
  "inf_canary_reply_steps_park_unvetoed crate-test inf-server lib a_cell_that_owes_the_pass_does_not_park parked-over-the-pass"
  # A stream lost with a byte of its reply sent closes its connection, though that byte left `out`
  # long since (ADR-0249 D4). Planted, the answer reads what `out` holds now, and a refusal follows
  # the cut frame.
  "inf_canary_reply_stream_answer_reads_out_now crate-test inf-server lib a_reader_a_cap_cut_after_one_chunk_reads_nothing_behind_it capped-stream-followed"
  # A remote `JSON.GET` of the whole document over one chunk is a stream (ADR-0229 D2). Planted,
  # its owner answers it whole, so a paused reader holds the reply; the socket test at a two-cell
  # node reads the same plant by hand (no row kind runs it against a planted node).
  "inf_canary_reply_stream_answered_whole crate-test inf-server lib a_remote_json_get_streams_to_a_slow_reader_byte_for_byte the owner opened one stream"
  # A version an `Asked` stream holds is no room for a reader's step (ADR-0229 D9, *Demand*).
  # Planted, the count is read nowhere and the open revokes it.
  "inf_canary_reply_stream_asked_is_room crate-test inf-store lib the_retained_clause_takes_stalled_versions_alone an Asked holder keeps its version"
  # FABRIC-IN's mark counts one a hold and stamps nothing. Planted, the mark stamps and counts
  # nothing, so a serve owed 10 s makes the version room.
  "inf_canary_reply_stream_asked_stamps_at_mark crate-test inf-store lib the_retained_clause_takes_stalled_versions_alone an Asked holder keeps its version"
  # A cap's end sends its stream's reader nothing: the reader learns it at its next step (ADR-0249
  # D9). Planted, the owner tells the reader's cell in the opener's Prepared.
  "inf_canary_reply_stream_capped_end_pushes crate-test inf-server lib a_cap_ends_an_unread_stream_with_no_word_until_its_first_step capped-end-pushed"
  # A stream the reference clause takes holds of ends in the capture's Prepared (ADR-0229 D9, a
  # cap's end). Planted, its holds return and its record stays.
  "inf_canary_reply_stream_capped_keeps_slot crate-test inf-store lib a_capture_past_l_ends_a_stalled_holder_and_never_a_live_one the victim's record is free"
  # The count clause's victim ends only once every clause decided. Planted, it ends before the
  # reference clause, which then refuses.
  "inf_canary_reply_stream_count_acts_before_reference crate-test inf-store lib the_count_clause_acts_only_once_every_clause_decided a refusal by the reference clause ends no stream"
  # The same, before the retained clause: planted, an open refused for its own bytes ends the
  # stalled head.
  "inf_canary_reply_stream_count_acts_before_retained crate-test inf-store lib the_count_clause_acts_only_once_every_clause_decided a refusal by the retained clause ends no stream"
  # A step of a sequence its stream has passed is no demand and no pull (ADR-0249 D4, D9). Planted,
  # a step delivered twice marks its stream `Asked`, or stamps and relinks it, and an open at S is
  # refused over a stream stalled for 11 s.
  "inf_canary_reply_stream_diagnosed_next_is_demand crate-test inf-server lib a_step_delivered_twice_leaves_its_stream_stalled diagnosed-step-counted"
  "inf_canary_reply_stream_diagnosed_step_refreshes crate-test inf-server lib a_step_delivered_twice_leaves_its_stream_stalled diagnosed-step-counted"
  # A retirement keeps its version's stamp: a version that stalled holders share is as stale as
  # their last served step (ADR-0229 D9, *Freshness*). Planted, a retirement stamps a shared
  # version, so a writer's step revokes a live reader's lone version first.
  "inf_canary_reply_stream_fresh_from_retirement crate-test inf-store lib a_writer_revokes_a_stalled_shared_version_before_a_live_readers_own V1's reader is live"
  # The mark and the serve count one a hold, so a key named twice is counted twice. Planted, an
  # entry is counted once.
  "inf_canary_reply_stream_mark_by_entry crate-test inf-store lib a_key_named_twice_is_counted_twice_by_the_mark a key named twice is counted twice"
  # The count clause reads the stale order's head (ADR-0229 D9): the read stream longest without a
  # served `Next`. Planted, an opened stream joins at the head, or the release reads the tail, and a
  # fresh stream is named or none is.
  "inf_canary_reply_stream_open_joins_head crate-test inf-store lib the_count_clause_names_the_stalest_stream_at_s the stalest stream is the victim"
  # The count test keeps an open past S from the slab's bound, which is an assertion in a release
  # build too. Planted, the test is gone and open S + 1 stops there.
  "inf_canary_reply_stream_open_past_cap crate-test inf-store lib a_refused_open_takes_nothing the count clause found a record free or ended its head"
  # At S an open ends a stalled head and takes its record. Planted, the release is gone and the
  # open is refused.
  "inf_canary_reply_stream_open_refused_over_victim crate-test inf-store lib the_count_clause_acts_only_once_every_clause_decided the stalled head passes the count clause"
  # A read's own bytes are refused while readers pulled within 10 s hold the retained cap.
  # Planted, the clause is gone and the open revokes a live reader's version.
  "inf_canary_reply_stream_open_revokes_live crate-test inf-store lib the_retained_clause_takes_stalled_versions_alone refused while live readers hold the cap"
  # Own bytes fit over Queued and stalled Held versions. Planted, the clause's sum is gone and the
  # read is refused over a stalled version.
  "inf_canary_reply_stream_own_refused_over_stalled crate-test inf-store lib the_retained_clause_takes_stalled_versions_alone admitted over the stalled version"
  # A stream is stalled once its consumer has owed its `Next` 10,000 ms of the stall clock, which adds
  # each pass's gap in the clock's unit. Planted, each gap is floored to ms, and 10,000 ms of 50 us
  # passes add nothing.
  "inf_canary_reply_stream_pass_gap_floored crate-test inf-store lib short_passes_add_their_whole_gaps 50 us passes stall the head"
  # A pass adds at most 1,000 ms to the stall clock, so a whole-process pause stalls no stream.
  # Planted, stamps read the cell's clock, and a 60,000 ms pause counts whole.
  "inf_canary_reply_stream_pause_takes_stalled crate-test inf-store lib a_pause_adds_at_most_one_passes_bound one pass's bound"
  # A `Next` read and not served takes its stream off the stale order until its serve. Planted, the
  # mark is gone, and a stream whose serve waits is the victim.
  "inf_canary_reply_stream_pending_next_stalled crate-test inf-store lib a_stream_whose_next_waits_is_never_stalled is never stalled"
  # Past L a capture is refused when stalled holders cover too little. Planted, the refusal is
  # dropped and the capture passes L.
  "inf_canary_reply_stream_reference_refusal_admits crate-test inf-store lib a_capture_past_l_is_refused_when_stalled_holders_cover_too_little a capture never passes L"
  # An open the reference clause refuses keeps no hold (ADR-0249 D9). Planted, its capture runs
  # before the clause and the refusal leaves its holds out.
  "inf_canary_reply_stream_reference_refusal_keeps_hold crate-test inf-store lib a_refused_open_takes_nothing Reference: a refused open's holds"
  # Past L a capture ends stalled holders, the stalest first. Planted, the walk is gone and the
  # capture is refused over a stalled holder.
  "inf_canary_reply_stream_reference_refused_over_stalled crate-test inf-store lib a_capture_past_l_ends_a_stalled_holder_and_never_a_live_one admitted over the stalled holder"
  # A holder pulled within 10 s never loses a hold to a capture. Planted, the reference clause's
  # threshold compare is gone.
  "inf_canary_reply_stream_reference_victim_live crate-test inf-store lib a_capture_past_l_ends_a_stalled_holder_and_never_a_live_one refused over live holders"
  # A refused capture returns no hold. Planted, the stalled holders' returns run before the
  # clause's sum.
  "inf_canary_reply_stream_refused_capture_returns crate-test inf-store lib a_capture_past_l_is_refused_when_stalled_holders_cover_too_little a refused capture returns no hold"
  # An open refused at S with none stalled takes no hold (ADR-0249 D9). Planted, its capture runs
  # before the count test; with no record to capture under, its holds go on the head's list.
  "inf_canary_reply_stream_refused_open_captures crate-test inf-store lib a_refused_open_takes_nothing Count: a refused open's holds"
  # A read refused for its own bytes leaves the retained account as it was (ADR-0249 D9). Planted,
  # the charge runs before the clause and the refusal leaves it.
  "inf_canary_reply_stream_refused_own_charges crate-test inf-store lib a_refused_open_takes_nothing Retained: a refused open's own bytes"
  # A served `Next` relinks its stream at the tail and stamps it, in one function. Planted, the relink
  # and stamp are gone, and a stream opened first and served since is the victim.
  "inf_canary_reply_stream_served_keeps_place crate-test inf-store lib a_served_stream_moves_to_the_tail_with_its_stamp a served stream moved to the tail"
  # Every served step of any holder stamps each version it holds, Live or Held (ADR-0229 D9,
  # *Freshness*). Planted, a pull stamps a live version only where it holds it alone, so a shared
  # version stays at its last capture and a live reader's is revoked first.
  "inf_canary_reply_stream_shared_starts_stale crate-test inf-store lib a_shared_version_is_as_fresh_as_its_live_reader the stalest revoked"
  # A write row's snapshot is a read stream on the stale order: stalled, it is the count clause's
  # victim, and its reserve hold is no room for a capture. Planted, it never joins the order.
  "inf_canary_reply_stream_snapshot_off_order crate-test inf-store lib a_stalled_snapshot_is_the_count_clauses_victim_and_frees_no_reference its reserve hold is no room"
  # A write row's snapshot takes its hold from the reserve outside L. Planted, it is a reference
  # and is refused at L.
  "inf_canary_reply_stream_snapshot_takes_reference crate-test inf-store lib a_snapshot_takes_its_hold_from_the_reserve a snapshot's hold is from the reserve"
  # A stream a cap ended before its first chunk is answered one refusal, and its connection stays
  # open (ADR-0249 D4). Planted, a `Stale` closes the connection, served or not.
  "inf_canary_reply_stream_stale_closes_unread crate-test inf-server lib a_cap_ends_an_unread_stream_with_no_word_until_its_first_step capped-stream-unread"
  # A head pulled 9,999 ms ago is live: the open is refused. Planted, the threshold's compare is gone.
  "inf_canary_reply_stream_victim_fresh crate-test inf-store lib a_head_unpulled_for_less_than_the_threshold_refuses_the_open pulled 9,999 ms ago is live"
  # The count cap's end frees its victim's producer slot in the opener's Prepared (ADR-0249 D9).
  # Planted, the slot waits for the victim's own step, and S + 1 are counted in use.
  "inf_canary_reply_stream_victim_keeps_slot crate-test inf-server lib an_open_over_a_stalled_head_leaves_s_slots_in_use the slots in use after open S + 1"
  "inf_canary_reply_stream_victim_not_stalest crate-test inf-store lib the_count_clause_names_the_stalest_stream_at_s the stalest stream is the victim"
  # An ended stream leaves the stale order in the step that ends it. Planted, the unlink is gone, and
  # the end's debug assert fires.
  "inf_canary_reply_stream_victim_stays_on_order crate-test inf-store lib an_ended_stream_leaves_the_stale_order an ended stream leaves the stale order"
  # A slice that has its cell's turn never sleeps on its client (ADR-0249 D2). Planted, it takes the
  # turn first, and a client that does not read costs a neighbour's bare form a turn.
  "inf_canary_reply_turn_before_room crate-test inf-server lib a_slice_waits_for_its_room_before_its_turn subs-turn-asleep"
  # ADR-0229 A2: the release turn's drain removed; its frees reach the iteration's drain, an
  # unattributed batch in m45-reply-retained.
  "inf_canary_reply_turn_merged m45-reply-retained retained_steps_unattributed"
  # A turn is one step. Planted, it stages every step its connection owes.
  "inf_canary_reply_turn_serves_all crate-test inf-server lib a_connection_of_many_streams_takes_one_turn_a_lap one-step-a-turn"
  # A vacuity plant: m45-reply-retained's unheld expiring and evicted documents skipped; a
  # document's record retired beside its body is out of the pairs, so the unheld pairs read
  # VACUOUS on the first of them.
  "inf_canary_reply_unheld_docs_skipped m45-reply-retained unengaged-unheld-expiry"
  # A victim's named store is found by its id (ADR-0229 D9). Planted, it is taken by its
  # position, the free lands in another store, and the instance assert fires.
  "inf_canary_reply_victim_store_by_position crate-test inf-store lib a_victim_in_a_named_store_is_found_by_its_id another store instance"
  # A held command waits outside dispatch, so the pump goes on emitting (ADR-0229 D8). Planted, it
  # waits where it stands, and the window that holds its room is never emitted.
  "inf_canary_reply_wait_inside_dispatch crate-test inf-server lib a_held_command_beside_a_full_window_stops_no_emit reply-stalled"
  # The wake's test is the reservation's, the kept empty block counted as room. Planted, it counts
  # the block, and the widest command sleeps over an empty output.
  "inf_canary_reply_wake_counts_kept crate-test inf-server lib a_sleeper_wakes_at_an_empty_output woke no held command"
  # A window of confirmations asks its buffer for all of them once (ADR-0249 D2). Planted, it grows
  # as each name's is appended, and past two chunks holds more than the receivers it was promised.
  "inf_canary_reply_window_grows_by_names crate-test inf-server lib a_window_grows_its_block_once confirm-grown"
  # A window gives back the receiver its command was popped with before it asks for its own
  # (ADR-0249 D8). Planted, that one stays promised for as long as its connection stands.
  "inf_canary_reply_window_keeps_popped m45-reply-account reply.promise-kept"
  # ADR-0139 D5: a refused admit gives back every chunk its trees took.
  # Planted, a close keeps what it took, and the refused write leaves chunks.
  "inf_canary_reserve_kept crate-test inf-store test:index_maint_storm reservation_refusal_is_typed_and_mutates_nothing chunks kept"
  # ADR-0139 D5: the need's internal term covers a split of every node on the
  # path and a new root. Planted, it charges the height alone, and a one-insert
  # diff on a full right edge draws past its need.
  "inf_canary_reserve_uncharged crate-test inf-store lib the_need_covers_every_batch_on_a_full_right_edge internals drawn"
  # A general send keeps one credit free for the publish fan (ADR-0192 D2), so an origin parks
  # at most 7 applies at a peer of 8 credits. Planted, the guard is gone and all 8 arrive.
  "inf_canary_reserve_unguarded m0-capacity applies-high-water --close-leg small-credit"
  # Only a REBUILD moves the generation (ADR-0216 D5). Planted, the restart raises it.
  "inf_canary_restart_raises_generation crate-test inf-store test:index_maint_meter a_restart_queues_a_loss_at_its_generation the restart moved the generation"
  # ADR-0229 D7: the resume pass runs before the inbox. Planted, a later buffer parses first.
  "inf_canary_resume_after_inbox crate-test inf-server lib kept_bytes_parse_before_the_inbox reader-order"
  # ADR-0229 D7: a pass's first slice is never refused. Planted, a carry at the budget stops it.
  "inf_canary_resume_budget_refuses_first crate-test inf-server lib a_carry_at_the_budget_leaves_the_first_slice resume-first-slice"
  # ADR-0229 D7: a pass its budget cut owes the next. Planted, the readers left wait.
  "inf_canary_resume_budget_unowed crate-test inf-server lib a_pass_stops_at_its_budget_and_goes_on_there reader-order"
  # ADR-0229 D7: the pass tests before each of a carry's frames. Planted, the carry's feed runs none.
  "inf_canary_resume_carry_untested crate-test inf-server lib a_carry_past_the_count_stops_at_the_mark_again conn-queue-full-past-admit"
  # ADR-0229 D7: the next pass goes on at the reader the budget cut. Planted, where this one began.
  "inf_canary_resume_cursor_unmoved crate-test inf-server lib a_pass_stops_at_its_budget_and_goes_on_there resume-cursor"
  # ADR-0229 D7: a pass feeds at most its budget, a frame and two buffers. Planted, all kept.
  "inf_canary_resume_pass_unbudgeted crate-test inf-server lib a_pass_stops_at_its_budget_and_goes_on_there resume-budget"
  # ADR-0229 D7: a reader that resumes owes the cell a pass. Planted, none runs.
  "inf_canary_resume_pass_unowed m45-request-bytes quiescence.mark"
  # ADR-0196 A1.3: a reader whose stream ended arms no receive. Planted, its run-out does.
  "inf_canary_resume_rearms_after_eof m0-capacity recv-armed-after-eof --close-leg half-close-stopped"
  # ADR-0156 D3: the worker's wake holds no message's slot or turn. Planted,
  # the bell rings into the control channel, and each ring takes the turn
  # of a message queued behind it.
  "inf_canary_retire_bell_in_channel crate-test inf-server lib a_message_waits_no_turn_behind_the_bell MESSAGE_BEHIND_WAKE:"
  # ADR-0156 D3: a cell's turn that published jobs rings the node's bell.
  # Planted, it rings none, and the worker waits on an empty circuit with a
  # job published and nothing left to wake it.
  "inf_canary_retire_bell_silent loom inf-foundation loom_the_worker_never_waits_with_a_job_published_or_a_message_queued LOST_WAKE:"
  # ADR-0156 D3: the worker waits only after a whole circuit of empty visits.
  # Planted, it waits after any pass that took no job, with a later lane's
  # job queued and nothing left to wake it.
  "inf_canary_retire_block_after_empty_pass crate-test inf-server lib a_last_lanes_job_is_served_before_any_wait WAIT_UNWOKEN:"
  # ADR-0156 D1: a retiring file's bytes count against its namespace's disk
  # budget until its terminal result. Planted, a `Retry` leaves them out, so
  # the budget at the sim disk's bytes refuses nothing.
  "inf_canary_retire_charge_released_on_retry m4-ns-lifetimes RETIRE-CHARGE --lifetimes-leg disk"
  # ADR-0156 D3: a final close consumes its number on every outcome.
  # Planted, the retry after a close error closes that number again, which a
  # sentinel opened since has reused.
  "inf_canary_retire_close_twice crate-test inf-server lib a_retry_after_a_close_error_never_closes_the_number_again SENTINEL_CLOSED:"
  # ADR-0156 D2: a job position is Free only at its result's consumption.
  # Planted, a position counts as free once the worker took its request, so
  # a ninth owner is admitted while eight results are unconsumed.
  "inf_canary_retire_credit_at_dequeue crate-test inf-server lib a_position_frees_only_at_its_results_consumption NINTH_ADMITTED:"
  # ADR-0156 D4: a pass resumes at the lane after the last one it visited.
  # Planted, each pass starts at lane 0 and a later lane is never served.
  "inf_canary_retire_cursor_reset crate-test inf-server lib every_ready_lane_is_served_within_its_share_of_passes LANE_UNSERVED:"
  # O3's stop clause: no file of a namespace dropped in the life is on the
  # disk after its graceful stop. A premise plant, read in the simulator
  # alone: a tier file no owner holds is made under a dropped namespace just
  # before the stop.
  "inf_canary_retire_drop_at_stop m4-ns-lifetimes RETIRE-STOP"
  # ADR-0156 D3: a retried file waits one injected millisecond after its
  # `Retry`'s consumption. Planted, the walk offers it before its due, and
  # the pace leg's retry lands within a 200 µs step of its failure.
  "inf_canary_retire_due_ignored m4-ns-lifetimes RETRY-PACE --lifetimes-leg pace"
  # ADR-0156 D3, ADR-0157 D3: a cell releases its endpoints only with every
  # position Free. Planted, it releases them with a result unconsumed.
  "inf_canary_retire_join_early crate-test inf-server lib the_stop_releases_only_with_every_position_free OWNER_UNCONSUMED:"
  # ADR-0156 D3: the worker returns every owner in a result. Planted, a
  # `Retry` result is dropped, and its owner with it, never consumed.
  "inf_canary_retire_result_dropped crate-test inf-server lib each_outcome_returns_its_owner OWNER_DROPPED:"
  # ADR-0156 D3: a result's publish is followed by the parked cell's wake.
  # Planted, the result is published silently and the parked cell sleeps.
  "inf_canary_retire_result_wake_silent crate-test inf-server lib a_parked_cell_is_woken_by_its_results RESULT_WAKE_MISSING:"
  # The same plant on one thread: a result published between the cell's final check and its
  # park wakes no cell.
  "inf_canary_retire_result_wake_silent crate-test inf-server lib a_result_published_between_the_check_and_the_park_wakes_the_cell WAKE_IN_GAP_LOST:"
  # ADR-0154 A1: a consumed `Retry` arms the retirement role at its due.
  # Planted, it arms nothing, and the idle cell's role stays Idle.
  "inf_canary_retire_timer_unarmed crate-test inf-sim lib tf1_a_retried_files_due_arms_the_retirement_role TF1-ROLE:"
  # ADR-0156 D4: a turn makes at most 64 visits, a pinned owner's included.
  # Planted, a pinned visit is not charged, and the turn reaches the file
  # behind 64 pinned ones.
  "inf_canary_retire_walk_unpaced crate-test inf-server lib a_turn_charges_its_retirement_visits_and_makes_at_most_sixty_four examined"
  # O3's window opens with no harness hold. A premise plant, read in the
  # simulator alone: the worker stays held at the opening.
  "inf_canary_retire_window_held_open m4-ns-lifetimes RETIRE-OPEN"
  # ADR-0156 D3: an idle worker waits on its wake. Planted, it never waits,
  # a busy loop on an idle node.
  "inf_canary_retire_worker_never_waits crate-test inf-server lib an_idle_worker_waits_after_one_empty_circuit NO_WAIT:"
  # ADR-0156 D4: a window's files end within ⌈F / 8⌉ + 5c + 1 steps.
  # Planted, a worker pass runs one job, so the full pass's 16 files and the
  # life after the cut's 9 outlast their bounds.
  "inf_canary_retire_worker_one_job m4-ns-lifetimes RETIRE-BOUND"
  "inf_canary_retire_worker_one_job m4-ns-lifetimes REBOOT-BOUND"
  # ADR-0156 D4: a worker pass runs at most 8 jobs. Planted, it ignores them,
  # and the full pass's step unlinks 16 tier files.
  "inf_canary_retire_worker_unpaced m4-ns-lifetimes RETIRE-STEP"
  # A cold record is passed over only once its bytes named another key. Planted, one that no
  # longer stands first is passed over unread: a neighbour that goes cold during the read hides
  # the key.
  "inf_canary_retry_excludes_unread m4-tiered NEIGHBOUR"
  "inf_canary_retry_excludes_unread crate-test inf-server lib a_neighbour_that_goes_cold_inside_the_read_hides_no_key the key was hidden"
  # A record rewritten in place between a checkpoint's marker and its own table's walk may be
  # flushed by then, and the image names it by reference (ADR-0260 D10). Planted, the rewrite
  # stages no marker of its own address, and a boot reads the device for each pair past its cap.
  "inf_canary_rewrite_drops_marker crate-test inf-sim lib a_boot_reads_no_record_of_a_region_rewritten_in_place_behind_the_marker cold reads of the boot"
  # ADR-0266 D2: while a new key waits, rewrites stop the rewrite room above its line. Planted, they
  # take all that each landing gives, for as long as they go on.
  "inf_canary_rewrites_starve_adds crate-test inf-store test:tiered_disk_rooms a_new_key_that_waits_is_let_in_beside_steady_rewrites STARVED"
  # ADR-0157 D3: a backing owner dropped before its retirement leaks
  # silently instead of failing stop.
  "inf_canary_ring_drop_live_silent crate-test inf-fabric lib a_backing_dropped_before_its_retirement_fails_stop FAIL_STOP_MISSING:"
  # The flush reaps the completion queue before each enter (ADR-0179 A1.1). Planted, it enters
  # over what it never reaped, and a cell's first turn leaves completions on the kernel's list.
  "inf_canary_ring_enters_unreaped crate-test inf-runtime/uring test:driver_conformance a_cells_first_turn_leaves_no_completion_on_the_kernels_list enters that left completions on the kernel's list"
  # A turn enters again only to reap what the kernel's cut left, within a bound of its own
  # (ADR-0276 D2). Planted: an empty buffer group does not end those entries; none is made, which
  # the wire sees as submits too; the turn's own sends and buffer give-backs count, with the ring's
  # flag up or against the bound; the bounds are not read. On a kernel under 6.13, which cuts no
  # entry, the tests say `VACUOUS uncut-kernel` and no plant is caught.
  "inf_canary_ring_harvest_dry crate-test inf-runtime/uring test:driver_conformance a_dry_pool_ends_the_harvest receives ended for want of a buffer"
  "inf_canary_ring_harvest_off crate-test inf-runtime/uring test:driver_conformance a_turn_delivers_every_receive_that_is_ready a turn took fewer receives than were ready"
  "inf_canary_ring_harvest_off crate-test infinityd test:loop_histogram four_hundred_ready_requests_are_answered_in_a_few_submits 400 ready requests took"
  "inf_canary_ring_harvest_own crate-test inf-runtime/uring test:driver_conformance a_turns_own_sends_open_no_harvest a turn's own requests opened a harvest"
  "inf_canary_ring_harvest_own crate-test inf-runtime/uring test:driver_conformance a_turn_with_replies_to_send_takes_every_receive the turn's own sends spent its allowance"
  "inf_canary_ring_harvest_unbounded crate-test inf-runtime/uring test:driver_conformance a_turn_ends_at_its_bound_and_loses_nothing receives of at most 531"
  "inf_canary_ring_harvest_unbounded crate-test inf-runtime/uring test:driver_conformance a_turn_of_long_receives_ends_at_its_bytes full buffers of at most 35"
  # ADR-0157 D3: an endpoint touches nothing after its release. Planted, the producer's drop
  # writes a slot, or reads the header's `mask`, after its decrement; the model whose owner
  # retires before the fixture's thread join reports that access as a causality violation.
  "inf_canary_ring_header_after_release loom inf-fabric loom_retained_retirement_before_the_thread_join Causality"
  # ADR-0157 D3, D5: the retained ring's endpoint release made
  # `Relaxed`, the owner's join load made `Relaxed`, a join after one
  # release, or the producer's release before its last publication's tail
  # store: a join before the fixture's thread join reads a stale tail, or
  # joins while the fixture holds an endpoint.
  "inf_canary_ring_join_after_one loom inf-fabric loom_retained_join_waits_while_the_consumer_is_held JOIN_WITH_HELD_ENDPOINT:"
  "inf_canary_ring_join_relaxed loom inf-fabric loom_retained_join_sees_both_endpoints_final_writes JOIN_VISIBILITY_GAP:"
  # A turn that holds a completion its flush reaped waits for nothing. Planted, it parks over it.
  "inf_canary_ring_parks_over_reaped crate-test inf-runtime/uring test:driver_conformance a_turn_never_parks_over_a_completion_its_flush_reaped parked over completions its flush had reaped"
  # A ring the kernel refuses ends the boot by name and is asked for once (ADR-0235 D4). Planted,
  # the node's second ring is refused: the red is the test's own reading of the whole line.
  "inf_canary_ring_refused crate-test infinityd test:boot_refusal a_refused_ring_ends_the_boot_by_name RING_REFUSED_BY_NAME:"
  # The retained ring's endpoint release, planted as the joins above say.
  "inf_canary_ring_release_before_write loom inf-fabric loom_retained_join_sees_both_endpoints_final_writes JOIN_VISIBILITY_GAP:"
  "inf_canary_ring_release_relaxed loom inf-fabric loom_retained_join_sees_both_endpoints_final_writes JOIN_VISIBILITY_GAP:"
  # The slot write after the release, on the same model as the header read above.
  "inf_canary_ring_slot_after_release loom inf-fabric loom_retained_retirement_before_the_thread_join Causality"
  # A ring holds the data directory from before its first request (ADR-0222 D3). Planted, it
  # registers nothing and is still given a pin.
  "inf_canary_ring_unpinned crate-test inf-runtime/uring test:owner_hold the_lock_outlives_the_holds_descriptor_in_the_ring_and_ends_with_it the ring alone holds the directory"
  # Who waits for the staging's room is woken before the turn's seal (ADR-0083 D1). Planted, after it too: every
  # waiter takes the empty buffer first, and a write that reads its cold record again meets a full one each time.
  "inf_canary_room_wakes_after_seal crate-test inf-sim lib a_write_that_reads_again_after_a_wait_for_room_ends read-again-without-end"
  # A frame's checksum is carried from one build slice to the next (ADR-0225 D2). Planted,
  # each slice starts its sum over: a frame built in two slices seals another checksum.
  "inf_canary_root_build_sum_restarts crate-test inf-log test:root_vectors root_frame_vectors WRITES ANOTHER FRAME"
  # A batch is stated once, when its frame's content is fixed (ADR-0225 D2). Planted, the
  # cell's fix states it again at each slice of the frame's build.
  "inf_canary_root_fix_states_again crate-test inf-server lib a_fact_moved_between_two_slices_leaves_the_frame_s_bytes A FACT MOVED BETWEEN TWO SLICES MOVED THE FRAME"
  # A name is held dropped only once no live section names it (ADR-0220 D5). Planted, the
  # fold drops by the edit's own section: an image a second section names is a reclaimer's.
  "inf_canary_root_fold_drops_by_section crate-test inf-log test:root_fold a_name_is_held_dropped_only_once_no_live_section_names_it a live section names the image"
  # An edit that cannot stand at its place refuses its frame (ADR-0225 D2). Planted, the
  # fold has no place test: such an edit lands, or changes nothing.
  "inf_canary_root_fold_lands_out_of_place crate-test inf-log test:root_fold an_edit_out_of_its_place_refuses_its_frame AN EDIT OUT OF ITS PLACE STOOD"
  # A root begins with its `own` (ADR-0225 D2). Planted, the fold takes a frame of epoch 0
  # while it has no owner.
  "inf_canary_root_fold_ownerless crate-test inf-log test:root_fold each_refusal_of_the_fold_is_reached_and_changes_nothing A FRAME AHEAD OF ANY OWN WAS TAKEN"
  # A root frame's `len` counts the bytes after `crc` (ADR-0225 D2). Planted, the encoder
  # counts it from `crc`, four bytes more: the hand-written vectors read another string.
  "inf_canary_root_frame_len crate-test inf-log test:root_vectors root_frame_vectors THE ENCODER WRITES ANOTHER STRING THAN THE TABLE HOLDS"
  # A root frame of more than one batch holds at most 64 edits (ADR-0225 D5). Planted, the
  # lane's content rule has no row: 65 single edits commanded together are one frame, and
  # the seal's release assert, which reads the row itself, refuses it.
  "inf_canary_root_lane_coalesce_past crate-test inf-server lib a_frame_of_several_batches_holds_at_most_the_row a root frame of several batches holds more edits than its row"
  # No frame is pushed that the fold refuses (ADR-0225 D2, D5). Planted, the lane pushes
  # its sealed frame and asks no judge: an edit commanded out of its place is written.
  "inf_canary_root_lane_pushes_unjudged crate-test inf-server lib the_lanes_table_row_by_row a whole frame its fold refuses"
  # A list's items ascend strictly, so a batch has one encoding (ADR-0225 D2). Planted, the
  # reader accepts a list in any order: the seed kept for it reads whole, and no sender's
  # edits encode to it.
  "inf_canary_root_list_descending crate-test inf-log test:root_vectors a_whole_frame_re_encodes_to_its_own_bytes A WHOLE FRAME RE-ENCODES TO OTHER BYTES"
  # A reader's rows are read an edit at a time, so two readers name one edit (ADR-0225 D2).
  # Planted, the first row is read over every edit ahead of the next row over any.
  "inf_canary_root_read_row_first crate-test inf-log test:root_codec an_edit_s_rows_answer_in_order A LATER EDIT ANSWERED AHEAD OF THE FIRST FAULTY ONE"
  # A root chain that fails outside the space class stops the node, and nothing is sent again
  # (ADR-0225 D5). Planted, an EIO is classed as space, so its frame would be held and pushed
  # again over a cache that is no evidence.
  "inf_canary_root_stop_class_resent crate-test inf-server lib an_errno_has_one_class AN ERRNO OUTSIDE THE SPACE CLASS HOLDS"
  # ADR-0266 D2: a round in its file, its last frame open, is counted on the disk alone. Planted, it
  # is counted again with the bytes that no file holds.
  "inf_canary_round_counted_twice crate-test inf-store test:tiered_disk_rooms the_open_files_last_round_is_counted_once COUNTED TWICE"
  # A frame carries the slot of its command's first key, which routed it (ADR-0104). Planted,
  # the routing hands on its last key's.
  "inf_canary_routed_slot_of_last_key crate-test inf-server lib a_frame_carries_the_slot_of_its_command_s_first_key THE FRAME'S SLOT IS ANOTHER"
  # A run of settled replies that ends at an open front leaves the pump's waker there (ADR-0233 D4).
  # Planted, the front's reply lands and nothing is written.
  "inf_canary_run_drops_the_wake crate-test inf-server lib a_run_of_replies_waits_for_its_front THE FRONT LANDED UNWRITTEN"
  # Replies leave in the order of their commands: planted, the run takes a settled reply from behind
  # an open front.
  "inf_canary_run_emits_any_settled crate-test inf-server lib a_run_of_replies_waits_for_its_front WRITTEN AHEAD OF THE FRONT"
  # A run that wrote a reply gave a gate unit back, so the pump reads its queue before it waits at
  # the open front. Planted, it waits there with a command unread.
  "inf_canary_run_sleeps_unread crate-test inf-server lib a_freed_unit_sends_the_next_command_in_the_same_poll A COMMAND WAITS UNREAD"
  # A .SCAN statement is exact or restarts (ADR-0141 D5, A1.2): planted, a boundary position
  # is honoured across a replacement of its table.
  "inf_canary_scan_boundary_instance_ignored crate-test inf-store test:scan_exactness a_scan_statement_is_exact_or_restarts a position honoured by a table that did not issue it"
  # Planted, an in-group position is honoured under a moved epoch (ADR-0141 A1.2).
  "inf_canary_scan_epoch_ignored crate-test inf-store test:scan_exactness a_scan_statement_is_exact_or_restarts a position honoured by a table that did not issue it"
  # Planted, homes are walked in forward order, which a doubling between legs breaks.
  "inf_canary_scan_forward_cursor crate-test inf-store test:scan_exactness a_scan_statement_is_exact_or_restarts a key emitted twice"
  # Planted, an in-group position under a moved epoch restarts its chain at its head.
  "inf_canary_scan_in_group_restarts_at_head crate-test inf-store test:scan_exactness a_scan_statement_is_exact_or_restarts a position honoured by a table that did not issue it"
  # Planted, no position's instance is compared, so a replaced table pages on.
  "inf_canary_scan_instance_ignored crate-test inf-store test:scan_exactness a_scan_statement_is_exact_or_restarts a position honoured by a table that did not issue it"
  # ADR-0266 D3: what a copy under way will still add is not the rewrites'. Planted, they may take it.
  "inf_canary_scan_left_uncounted crate-test inf-store lib a_copy_under_way_keeps_the_rest_of_its_bytes_from_the_rewrites GIVEN AWAY"
  # A cell's scan pace (ADR-0241 D6): one token a 2 ms, at most 64 parked, oldest first,
  # re-armed while a leg is parked, the head at its token. Each plant breaks one of them.
  "inf_canary_scan_pace_arm_late crate-test inf-server lib a_cell_starts_one_scan_leg_a_token_oldest_first the head starts at its token"
  "inf_canary_scan_pace_arrival_jumps crate-test inf-server lib an_arrival_at_a_token_parks_behind_the_parked oldest first"
  "inf_canary_scan_pace_fire_no_rearm crate-test inf-server lib a_cell_starts_one_scan_leg_a_token_oldest_first re-armed while a leg is parked"
  "inf_canary_scan_pace_no_cap crate-test inf-server lib the_parked_set_refuses_past_its_cap_and_a_long_step_starts_one the 65th parked leg is refused"
  "inf_canary_scan_pace_no_cap crate-test inf-server lib a_peer_scan_leg_past_the_parked_cap_answers_busy the 65th: Busy"
  "inf_canary_scan_pace_no_token crate-test inf-server lib a_cell_starts_one_scan_leg_a_token_oldest_first one leg a token"
  # At the wire (the storm's `live` leg, ADR-0241 D6): planted, no leg parks, and 63 drains
  # begun together walk the scanned cell as fast as it runs them, its tokens past the pace's.
  "inf_canary_scan_pace_no_token binary scan-storm scan-storm-rate --leg live --drains 63"
  # A walk's units past its quota push the next token (ADR-0241 A2.1), and a fire
  # that finds the token pushed re-arms for it. Planted, nothing is pushed, or nothing re-armed.
  "inf_canary_scan_pace_no_token_fire_no_rearm crate-test inf-server lib a_leg_past_its_quota_pushes_the_next_token re-arms for the next"
  "inf_canary_scan_pace_overrun_undebited crate-test inf-server lib a_leg_past_its_quota_pushes_the_next_token a leg past its quota pushes the next token"
  # The same debit reached from a real walk's units, on one cell: planted, a leg that erred
  # past its quota pushes nothing.
  "inf_canary_scan_pace_overrun_undebited crate-test inf-server lib a_scan_legs_units_past_its_quota_push_its_cells_token a leg that erred past its quota pushes the next token"
  # At the wire (the storm's `meter` leg, ADR-0241 A2.1): planted, a leg past its quota pushes
  # no interval and the cell starts its `meter` legs back to back.
  "inf_canary_scan_pace_overrun_undebited binary scan-storm scan-storm-vacuous --leg meter"
  # A parked leg waits on its cell's clock alone (ADR-0241 D6). Planted, a leg takes a
  # gate unit as it arrives: with every unit of the cell held, the first finds none and never
  # starts.
  "inf_canary_scan_pace_unit_before_park m45-scan-pace pace.unit"
  # A scan leg ends at its items inside a home group. Planted, it rounds up to the group's end.
  "inf_canary_scan_quota_to_group_end crate-test inf-query test:leg a_scan_leg_ends_at_its_items_inside_one_home_group a page over its items"
  # Every m4-tiered seed owes the SCAN batching oracle a page to judge on each cell and one to set
  # aside for another reader (phase 6e). Planted, the namespace stays quiet, so no file is
  # compacted beside the second walk: nothing is set aside, and the phase says so.
  "inf_canary_scan_row_left_quiet m4-tiered scan-oracle-floor"
  # A boundary or a cell start is never a leg's start (ADR-0245 D7.3). Planted, a leg's first
  # record is at its start wherever it was sent, handed the cap past its work.
  "inf_canary_scan_start_flag_at_boundary crate-test inf-query test:leg a_record_a_leg_cannot_pay_is_judged_by_the_next a boundary leg consumes the record past its quota"
  # A scan leg's work is charged by the walk (ADR-0141 D5). Planted, the visitor charges home
  # slots alone, and a chain of other homes' slots, or of tombstones, is walked unbudgeted.
  "inf_canary_scan_work_in_visitor crate-test inf-store lib a_scan_chain_stops_where_its_work_is_spent_with_no_home_slot a chain of 410 groups walked within its work"
  "inf_canary_scan_work_in_visitor crate-test inf-store lib a_scan_chain_of_tombstones_stops_where_its_work_is_spent a chain of 410 tombstone groups walked within its work"
  # A barrier over a segment with no byte covers what was covered before it (ADR-0243 D6). Planted,
  # it covers the segment's start: a life that resumed in an empty segment and rotates off it at its
  # first frame stamps that start into the frames behind, and a cut that took the first of them reads
  # as a loss of covered bytes.
  "inf_canary_seal_covers_empty crate-test inf-log lib a_barrier_over_an_empty_segment_moves_no_watermark the watermark stands"
  "inf_canary_seal_covers_empty crate-test inf-sim lib a_cut_behind_a_segment_sealed_empty_is_no_refusal BOOT REFUSED after a cut"
  # ADR-0257 D4: a need with no record start past it seals to the tail. Planted, the marks are the
  # only landing points: a record last in RAM, longer than the lowered budget, holds every write.
  "inf_canary_seal_marks_only crate-test inf-store test:tiered_room_need a_need_under_the_last_record_seals_to_the_tail no room for 100 bytes"
  "inf_canary_seal_marks_only crate-test infinityd test:long_records a_record_longer_than_the_lowered_budget_lets_the_next_writes_in STALLED"
  # ADR-0257 D4: a need above the ro-boundary seals past the mutable region. Planted, the seal
  # keeps the mutable fraction, and a write that waits for room in it waits for good.
  "inf_canary_seal_no_need crate-test inf-store test:tiered_room_need a_need_leaves_the_records_above_it_mutable the seal lands past the need"
  "inf_canary_seal_no_need crate-test infinityd test:long_records a_namespace_whose_values_fill_its_budget_takes_every_write STALLED"
  "inf_canary_second_stop_counts crate-test inf-store test:index_maint_meter the_gate_s_hook_reaches_a_noted_build idx_degraded_trips 2 for one index"
  # The name of a new segment is made durable by a `DirSync` of its directory (ADR-0261 D1).
  # Planted, it is asked as a file's data sync, for which the page promises no name and the
  # simulated disk keeps none: a checkpoint lists a segment whose entry is still owed.
  "inf_canary_segment_name_data_sync m2-recycle ckpt-staged-owed --seed 0xd5f3b000"
  "inf_canary_sep_copies_whole_key crate-test inf-store lib one_length_holds_its_blocks_alone B an entry past its suffix"
  "inf_canary_sep_keeps_length_past_key crate-test inf-store lib every_cut_and_repoint_parts_its_keys re-pointed at"
  "inf_canary_sep_keeps_shared_only crate-test inf-store lib the_directed_rows_hold_after_every_step left: Err(Fence"
  "inf_canary_sep_repoint_after_free crate-test inf-store lib the_directed_rows_hold_after_every_step a separator reads the block a removal frees"
  "inf_canary_sep_repoint_keeps_ref crate-test inf-store lib every_cut_and_repoint_parts_its_keys re-pointed at"
  "inf_canary_sep_repoint_missed crate-test inf-store lib an_insert_in_front_repoints_the_separator left: Err(View"
  # The resumable JSON serializer: a step's rules, one plant each, read by the frozen serializer
  # and the per-step holds of `inf-doc`'s `ser_tests`.
  # A value's indentation starts at the depth of the wrapper it nests in. Planted, at 0.
  "inf_canary_ser_base_ignored crate-test inf-doc lib the_reply_walk_agrees_with_the_frozen_walker the reply bytes differ"
  # A check step stops at its budgets. Planted, it runs to the document's end.
  "inf_canary_ser_check_whole crate-test inf-doc lib a_check_step_examines_at_most_its_budgets a check step examined past its budgets"
  # A string check whose window ends inside a character resumes at the last boundary the
  # window proved. Planted, at the window's end.
  "inf_canary_ser_check_window_end crate-test inf-doc lib a_check_window_that_ends_inside_a_character_resumes_at_its_boundary the check's verdict on four-byte characters differs"
  # A string resumes at its next source byte. Planted, at its first.
  "inf_canary_ser_drop_straddle crate-test inf-doc lib a_string_of_escapes_straddles_every_step_edge the sliced bytes run past the whole run's length"
  # A step yields at its work budget. Planted, the budget is not read.
  "inf_canary_ser_ignore_nodes crate-test inf-doc lib a_step_visits_at_most_its_work_budget_and_one_value a step visited past its work budget"
  # A tabled key's bytes lie in the dictionary. Planted, they are read from the region.
  "inf_canary_ser_key_in_region crate-test inf-doc/doc-intern-keys lib a_tabled_key_straddles_every_step_edge the tabled key's bytes differ"
  # The measure pass counts what the emit pass writes. Planted, it skips a break's indentation.
  "inf_canary_ser_measure_skips_separators crate-test inf-doc lib the_measure_equals_the_emitted_length the measure differs"
  # A step with option lengths other than the first measure step's is refused. Planted, taken.
  "inf_canary_ser_options_unchecked crate-test inf-doc lib a_step_with_changed_option_lengths_is_refused changed options were measured"
  # The lent emit shares the phase: its step with other option lengths is refused too.
  "inf_canary_ser_options_unchecked crate-test inf-doc lib a_lent_emit_refuses_other_option_lengths other option lengths was taken"
  # A root string is stepped like any string. Planted, it is one token, written whole.
  "inf_canary_ser_root_str_atomic crate-test inf-doc lib a_root_string_is_stepped_at_every_entry a step wrote past its byte budget"
  # A string's scan reads no further than its window. Planted, to the string's next escape.
  "inf_canary_ser_scan_to_escape crate-test inf-doc lib a_step_scans_no_further_than_its_window a step examined past its window"
  # A step that yields has written. Planted, the byte check reads one byte early, and a step of
  # one byte yields before it writes.
  "inf_canary_ser_yield_early crate-test inf-doc lib sliced_steps_equal_the_whole_run_at_every_budget_pair a yield wrote nothing"
  # A step that yields under a bounded entry is not the value's end. Planted, it is taken for it.
  "inf_canary_ser_yield_is_ok crate-test inf-doc lib the_bounded_mapping_agrees_with_the_frozen_walker_at_every_limit the bounded verdict differs"
  # ADR-0151 D6: a deque over 8 KiB built while its cell serves lends its slots. Planted, the
  # constructor that lends to nobody never asks the size.
  "inf_canary_serving_backing_unasked crate-test inf-foundation lib a_large_backing_made_while_serving_lends_its_slots backing-unasked:"
  # A settle under a checkpoint's walk leaves its death's bytes out of the file's counter until
  # the walk ends (ADR-0260 D9). Planted, they are counted at once: the walk that named the twin
  # writes them too, and the life that settles it again counts them twice.
  "inf_canary_settle_counted_early crate-test inf-store test:tiered_replay a_ticket_settled_under_a_walk_is_counted_dead_once_over_a_boot with no walk out, at the settle"
  # A ticket settles under a checkpoint's walk (ADR-0260 D9). Planted, it stays open until the
  # walk ends, and writes over cold keys read the device themselves once too much is pinned.
  "inf_canary_settle_waits_for_walk crate-test inf-sim lib a_window_of_tickets_settles_under_a_long_reference_pass tickets stay open under the walk"
  "inf_canary_settle_waits_for_walk crate-test inf-store test:tiered_shadow a_ticket_settles_under_a_walk_and_lets_the_head_go a ticket waits for the walk"
  # ADR-0266 D1: a shadow try that the adds' line refuses goes on to the read, which tells a rewrite
  # from a new key. Planted, it answers -DISKFULL, and no cold key is written over at a full budget.
  "inf_canary_shadow_refused_unread crate-test infinityd test:disk_budget a_cold_key_is_written_over_where_a_new_key_is_refused REFUSED beside the rewrites' room"
  # The short dispatch path hands a command its pair holds back to the long one, and gives back
  # the stream entry it took (ADR-0258 D4). Planted, the connection has one entry fewer for each.
  "inf_canary_short_path_keeps_entry crate-test inf-server lib a_paced_short_attempt_waits_in_its_pairs_line short-path-kept"
  # Its one attempt is a fresh send's, behind every waiter of its line (ADR-0258 D4). Planted,
  # it goes at the head's turn, and a command overtakes those ahead of it.
  "inf_canary_short_path_passes_the_line crate-test inf-server lib a_paced_short_attempt_waits_in_its_pairs_line short-path-passed"
  "inf_canary_short_path_passes_the_line m45-dispatch-pair pair."
  # It refuses what the long path refuses, a RESP2 subscriber's commands among them (ADR-0258
  # D4). Planted, it runs them.
  "inf_canary_short_path_skips_guard crate-test inf-server lib the_guard_halves_answer_as_the_old_lanes P2 differs outside KNOWN:"
  # A boot at a clock before an index section's seal rebuilds the index (ADR-0250 D10): the
  # compare dropped, made with the running clock, or the seal's clock read at the section's open.
  "inf_canary_sidecar_clock_ignored crate-test inf-store test:index_reconcile each_named_history_boots_to_the_documents_rows SC3"
  "inf_canary_sidecar_clock_ignored m45-index-equiv cut-cursor: --sweep 96 --seed 0xD5EE0000"
  "inf_canary_sidecar_clock_running crate-test inf-store test:index_reconcile each_named_history_boots_to_the_documents_rows SC3"
  "inf_canary_sidecar_cut_at_open crate-test inf-store test:index_reconcile each_named_history_boots_to_the_documents_rows SC3"
  # A holder's removal stops on its meter only under a lowered start (ADR-0223 D15), and every
  # cell's count of it reads 0 before each power cut, after each recovery and at the end. Planted
  # (a premise plant), each cell's store takes a removal start of 0 before the writes of a life
  # that ends in a cut (m45-backfill's raced phase, m45-sidecar's last tail), which no other check
  # reads before the reboot builds its trees anew: only the read before the cut can see the count.
  "inf_canary_sim_removal_lowered m45-backfill removal-degraded:"
  "inf_canary_sim_removal_lowered m45-sidecar removal-degraded:"
  # The crash matrix's index carriers read the same count at their end, one keyspace each. Planted,
  # one carrier's store takes a removal start of 0 and rewrites a held document before its read.
  "inf_canary_sim_removal_lowered crate-test inf-store test:index_maint_storm reservation_refusal_is_typed_and_mutates_nothing removal-degraded:"
  # A path of `Child` and `Index` steps names at most one value, so index maintenance reads it by
  # the evaluator's own searches with no match set (ADR-0043 D1). Planted, a wildcard is classed
  # as one value and read as `[0]`: the evaluator's other matches are missing.
  "inf_canary_single_takes_any crate-test inf-doc lib a_single_path_reads_as_the_evaluator a one-value read is the evaluator's"
  # The one-value read charges what the evaluator charges (ADR-0217 D6). Planted, it spends
  # nothing: the value it answers is the evaluator's, so only what is left of the meter shows it.
  "inf_canary_single_uncharged crate-test inf-doc lib a_single_path_reads_as_the_evaluator a one-value read is charged as the evaluator's"
  # The skip opens no share where tier 1's need fits what the tree owns free (ADR-0227 D5, I15).
  # Planted, the skip is taken without its fit test: the first write into an empty tree draws
  # from nothing owned, and the short is counted.
  "inf_canary_skip_uncovered crate-test inf-store test:index_admit_alloc a_one_entry_write_into_a_standing_chunk_opens_no_share the first write drew what it did not own"
  # A slab admits below its capacity now (ADR-0171 A1). Planted, it admits at it: with a slot
  # left the free chain is empty and `reserve` answers `Full` as before, so only a slab whose
  # every slot retired reads it, `Full` where `Exhausted`.
  "inf_canary_slab_admits_at_cap crate-test inf-foundation lib retire_shrinks_the_capacity_to_exhausted_and_reports_it SlabReserved::Exhausted"
  # A Pending first poll takes its class's spare as its task's slot, so no id names the spare
  # (ADR-0177 D2). Planted, the task takes the spare's handle but the spare stays set, and the
  # next first poll writes over the suspended task, at its address.
  "inf_canary_spare_kept_past_suspend crate-test inf-runtime test:executor the_spare_serves_no_task_an_id_names spare-under-id"
  # A spent meter stays spent for every index after (ADR-0223 D15). Planted, the next index
  # evaluates on what the refused charge left.
  "inf_canary_spent_unlatched crate-test inf-store lib a_spent_meter_stays_spent a spent meter charged again"
  # A position whose command carried a value and wrote it stages it (ADR-0098 D4). Planted, it is
  # staged by none, and a restart does not give the value back.
  "inf_canary_stage_carried_lost crate-test inf-sim lib every_write_of_the_registry_recovers_what_it_left write-not-recovered"
  # A value of no bytes is a value (ADR-0098 D4). Planted, a position that carried one stages
  # nothing, and a restart gives back what the key held before.
  "inf_canary_stage_empty_value_lost crate-test inf-sim lib every_write_of_the_registry_recovers_what_it_left write-not-recovered"
  # An apply and its records are one poll, so an image's end is past every effect the
  # walk captured (ADR-0221 D1). Planted, the `everysec` effects applied under a walk
  # stage in the first poll after its footer's push.
  "inf_canary_stage_past_footer crate-test inf-sim lib everysec_an_image_is_named_once_the_durable_log_completes_it captured past durable"
  "inf_canary_stage_past_footer crate-test inf-sim lib everysec_a_loaded_index_is_its_tables captured past durable"
  # A position stages the value its command carried there or nothing (ADR-0098 D4), which is what
  # its admission charged. Planted, it stages whatever the key holds: a refused `NX` its old
  # value, a key named twice its last value at each place, and the cell's allowance is passed.
  "inf_canary_stage_value_not_carried crate-test inf-sim lib a_refused_nx_stages_nothing_of_the_old_value staged past its admission"
  "inf_canary_stage_value_not_carried crate-test inf-sim lib a_key_named_many_times_is_staged_as_it_was_carried staged past its admission"
  "inf_canary_stage_value_not_carried crate-test inf-sim lib a_key_with_no_value_beside_it_stages_nothing staged past its admission"
  # Only a published stage applies (ADR-0223 D5, I8): a stage whose record was not written is
  # dropped at the commit-half. Planted, the commit-half applies an unpublished image stage.
  "inf_canary_stage_without_publish crate-test inf-store test:index_prospect a_stage_whose_record_is_not_written_applies_nothing an unpublished stage applies nothing"
  # A staged named apply asks for its origin's pump when it runs, not when it was staged.
  # Planted, one of a batch passes another of its connection that parked before it.
  "inf_canary_staged_apply_passes_the_pump crate-test inf-sim lib an_apply_behind_one_that_parked_in_its_batch_waits_its_turn batch-order"
  # An op of a batch is looked up by its own key's hash. The debug build hashes the key again;
  # the simulator's model sees the wrong key answered.
  "inf_canary_staged_hash_of_neighbour crate-test inf-server lib a_staged_batch_answers_as_its_commands_do_one_by_one a kept hash is joined to another key"
  "inf_canary_staged_hash_of_neighbour m0-adversarial divergence"
  # Each named apply of a batch runs and is answered. Planted, its second is dropped.
  "inf_canary_staged_ns_apply_lost crate-test inf-sim lib a_drain_of_named_applies_answers_in_the_order_it_was_sent unanswered"
  # ADR-0257 D4: a stall marks the active file by a mark of its own. Planted, it raises the
  # commit's watermark (ADR-0247 D3) to the file's end: a commit waits for a stall's seal, and
  # names files made after its walk began.
  "inf_canary_stall_moves_commit crate-test inf-log lib a_stalls_mark_owes_a_commit_nothing a commit waits for a stall's seal"
  "inf_canary_stall_moves_commit crate-test inf-store test:tiered_room_need a_stalls_seal_leaves_a_commit_the_files_its_walk_counted a file made after its walk began"
  # A start removes the extents a dead start of its checkpoint made (ADR-0257 D3). Planted, they stay.
  "inf_canary_start_dead_starts_stay crate-test crash-matrix test:boot_extents starts_killed_in_a_row_leave_one_starts_files_at_most a start refused by no cut"
  # The same plant in the seeded histories, whose starts die and fall in budget again and again.
  "inf_canary_start_dead_starts_stay crate-test crash-matrix test:boot_extents seeded_histories_of_falling_budgets_outlive_kills_and_cuts seed 0, life"
  # A start syncs its extents' names ahead of its readiness (ADR-0257 D3). Planted, the checkpoint
  # after it names files a power cut takes.
  "inf_canary_start_hand_over_unsynced crate-test crash-matrix test:boot_extents a_power_cut_at_each_file_effect_of_a_converting_boot_loses_nothing and after its checkpoint"
  # A start makes the name of the checkpoint it read durable ahead of its first extent (ADR-0257
  # D3). Planted, a power cut takes the rename back and strands the extents it numbered by it.
  "inf_canary_start_ids_before_manifest crate-test crash-matrix test:boot_extents a_checkpoint_a_cut_takes_back_strands_no_extent then cut"
  # A start's extent has an id of its own space (ADR-0257 D3). Planted, the ids go on from the
  # listing's greatest: one the log names, its file gone, stands for two files.
  "inf_canary_start_ids_from_listing crate-test crash-matrix test:boot_extents a_starts_extent_never_takes_a_name_the_log_holds one id, two files"
  # The same past a gap of a hundred ids (ADR-0257 D3): the replay meets the log's own record of
  # the id, of another length.
  "inf_canary_start_ids_past_a_gap crate-test crash-matrix test:boot_extents a_starts_extent_never_takes_a_name_the_log_holds one extent, one declared length"
  # A listing removes the extents of its own checkpoint's dead starts alone (ADR-0257 D3).
  # Planted, it takes those an older one's start made, which this checkpoint names.
  "inf_canary_start_listing_takes_older crate-test crash-matrix test:boot_extents extents_of_older_checkpoints_outlive_every_later_lowering lowering 2, again false"
  # An extent of this start goes in the step its reference dies in (ADR-0257 D3). Planted, it
  # stays, and a key written often fills the disk.
  "inf_canary_start_own_dead_stay crate-test crash-matrix test:boot_extents a_key_written_long_over_and_over_stands_once two at a time"
  # An extent's bytes are synced ahead of its reference (ADR-0257 D2). Planted, they are not.
  "inf_canary_start_ref_before_sync crate-test crash-matrix test:boot_extents a_power_cut_at_each_file_effect_of_a_converting_boot_loses_nothing and after its checkpoint"
  # A boot that refuses removes the extents it made (ADR-0257 D3). Planted, it leaves them.
  "inf_canary_start_refusal_leaves_files crate-test crash-matrix test:boot_extents a_disk_that_fills_refuses_the_boot_and_is_given_back the disk is given back"
  # The listing removes a dead start's extent set aside as well (ADR-0257 D3). Planted, it stays,
  # and is revived over the new extent of its id.
  "inf_canary_start_set_aside_stays crate-test crash-matrix test:boot_extents a_file_set_aside_under_this_checkpoint_is_not_revived_over_a_new_extent past the ones set aside"
  # ADR-0229 D7: a stash drops no byte before it ran out. Planted, each slice drains its front.
  "inf_canary_stash_drain_per_slice crate-test inf-server lib a_slice_moves_no_byte_behind_it stash-work"
  # ADR-0229 D7: a stash keeps the receive pool's bytes at most. Planted, its bound is never read.
  "inf_canary_stash_unbounded crate-test inf-server lib a_stash_keeps_its_bound_and_no_more stash-bound"
  "inf_canary_step4_bound_counts_build crate-test inf-store test:index_maint_meter a_patch_is_not_declined_for_the_build a patch declined for the build's rows"
  "inf_canary_step4_build_sum_alone crate-test inf-store test:index_maint_meter two_shares_stay_inside_the_cap the two shares pass the entry cap"
  "inf_canary_step4_note_cuts_tail crate-test inf-store test:index_maint_meter a_note_spares_a_holder_of_a_higher_ordinal a holder's staged row died with the note"
  "inf_canary_step4_note_keeps_old crate-test inf-store test:index_maint_meter a_step4_note_cuts_every_key a noted index holds a row of"
  "inf_canary_step4_note_keeps_ranges crate-test inf-store test:index_maint_meter a_step4_note_cuts_every_key range past"
  "inf_canary_step4_note_keeps_stages crate-test inf-store test:index_maint_meter two_staged_keys_keep_the_holders_sum_apart a noted index holds a staged row"
  "inf_canary_step4_share_refuses crate-test inf-store test:index_maint_meter a_refused_build_share_is_noted_at_every_admit the write refused for the build's scratch"
  "inf_canary_step4_sums_shared crate-test inf-store test:index_maint_meter two_staged_keys_keep_the_holders_sum_apart the second key refused for the build's rows of the first"
  # The schedule property's two keys in one bracket keep the build's rows off the held sum.
  # Planted, a second key is refused for the first key's build rows.
  "inf_canary_step4_sums_shared crate-test inf-store test:index_maint_schedule a_schedule_keeps_every_index_state_judged the keys applied"
  # `main` holds the node's bound on a stop: no cell need read its deadline (ADR-0231 D3).
  # Planted, the bound ends nothing, and a node whose every cell is held runs on.
  "inf_canary_stop_bound_never crate-test infinityd test:graceful_stop a_held_cell_ends_the_stop_at_the_nodes_bound HELD_CELL_NO_EXIT:"
  # ADR-0229 D7: a stop keeps its unread bytes. Planted, it drops them.
  "inf_canary_stop_drops_tail crate-test inf-server lib a_pipeline_past_the_count_stops_there_and_resumes_in_order reader-order"
  # ADR-0229 D7: a stop keeps its unread bytes, on the wire. Planted, it drops them.
  "inf_canary_stop_drops_tail m0-capacity STALL --close-leg queue-flood"
  # Each poll of a boot's wait reads the stop flag before it tries the lock (ADR-0222 D2).
  # Planted, a stop requested in the wait is not served in it.
  "inf_canary_stop_ignored_in_wait crate-test infinityd test:owner_hold a_stop_in_the_wait_exits_zero_and_changes_nothing a stop in the wait is served"
  # A drain that never ends is ended by the node itself, at its stated deadline and naming the
  # wait (P1 of ADR-0240), long before the test's own bound. Planted, cell 0 never drains.
  "inf_canary_stop_never_drains crate-test infinityd test:graceful_stop sigterm_drains_and_exits_zero stop drain timed out after 150000 ms"
  # A stop waits for a directory's sync in the driver (ADR-0261 D6). Planted, it looks at none.
  "inf_canary_stop_skips_extents crate-test inf-sim/dst lib boot_order::attach::a_stop_waits_for_a_directorys_sync STOPPED OVER A DIRECTORY'S SYNC"
  # The stop's mark ends every parser (ADR-0196 A1.1). Planted, it reaches active slots alone,
  # and a SET held past the stop runs.
  "inf_canary_stop_skips_peer_reader crate-test inf-server lib stop_ends_every_reader set-after-stop"
  # ADR-0231 D3, ADR-0157 D4: the stop reads its lane's release one load a
  # turn. Planted, it waits for the release in a loop, so a held control
  # thread holds each cell past its stop deadline: the node's bound ends every
  # stop, and no cell's own deadline ever does.
  "inf_canary_stop_waits_worker crate-test infinityd test:graceful_stop a_held_control_thread_ends_the_stop_at_its_deadline HELD_NODE_EXIT:"
  # ADR-0229 D7: a stopped reader's parser is fed nothing. Planted, its buffers join the carry.
  "inf_canary_stopped_feeds_carry m0-capacity reader-bytes --close-leg half-close-stopped"
  # ADR-0229 D7: a stopped reader keeps a buffer unparsed. Planted, it is parsed and queued.
  "inf_canary_stopped_reader_parses m45-request-bytes queue.bound"
  # ADR-0229 D7: the same on the wire, whose multishot receive posts a tail behind the stop.
  "inf_canary_stopped_reader_parses crate-test infinityd test:queue_burst a_burst_behind_a_checkpoint_queues_the_mark_and_one_frame queue-bound"
  # A strike passes nothing: the document is walked again without the struck one (ADR-0223 D18).
  # Planted, it counts as passed, and the walk converges without its entries.
  "inf_canary_strike_advances crate-test inf-store test:index_maint_meter a_walk_strikes_the_kept_it_cannot_hold_and_walks_the_document_again the walk converged without the struck document"
  # A struck index keeps its bit until the walk that struck it ends (ADR-0223 D18). Planted, the
  # strike takes it at once, and a write it cannot hold is admitted, the walk ending or parking.
  "inf_canary_strike_at_once crate-test inf-store test:index_maint_meter a_walk_strikes_the_kept_it_cannot_hold_and_walks_the_document_again admitted before its walk ended"
  "inf_canary_strike_at_once crate-test inf-store test:index_maint_meter a_parked_walk_leaves_its_strike_and_a_later_walk_takes_none admitted: its walk parked"
  # A strike ends its slice, the document charged once there (ADR-0223 D18). Planted, the slice
  # measures it again at once, and one slice charges it twice.
  "inf_canary_strike_goes_on crate-test inf-store test:index_maint_meter a_walk_strikes_the_kept_it_cannot_hold_and_walks_the_document_again a slice charged 2"
  # A strike is the walk's that made it, a token never reissued (ADR-0223 D18). Planted, a later
  # walk takes the first's token, and its end takes the bit the parked walk struck.
  "inf_canary_strike_token_reused crate-test inf-store test:index_maint_meter a_parked_walk_leaves_its_strike_and_a_later_walk_takes_none a struck bit taken by a later walk"
  # ADR-0248 D8, D12: a name costs O(log S), MAINTAIN reads none, and a
  # command past the connection's bound is refused whole.
  "inf_canary_subs_gauges_walk crate-test inf-server lib an_iteration_and_a_mirror_read_no_name subs-gauge-reads"
  "inf_canary_subs_member_scan crate-test inf-server lib a_connection_leaves_a_list_unwalked subs-member-scan"
  "inf_canary_subs_mirror_copies crate-test inf-server lib an_iteration_and_a_mirror_read_no_name subs-mirror-reads"
  "inf_canary_subs_refusal_partial crate-test inf-server lib a_command_past_the_bound_is_refused_whole subs-refusal-partial"
  "inf_canary_subs_scan crate-test inf-server lib a_names_work_does_not_grow_with_the_names_held subs-work-superlinear"
  "inf_canary_subs_slice_parks crate-test inf-server lib closes_together_take_turns subs-slice-parks"
  "inf_canary_subs_slice_wakes_all crate-test inf-server lib closes_together_take_turns subs-slice-turns"
  "inf_canary_subs_slice_whole crate-test inf-server lib a_bare_form_ends_its_names_a_slice_a_turn subs-slice"
  "inf_canary_subs_slice_whole crate-test inf-server lib a_close_ends_its_names_a_slice_a_turn subs-slice"
  "inf_canary_subs_slice_yields crate-test inf-server lib a_bare_form_ends_its_names_a_slice_a_turn subs-slice"
  "inf_canary_subs_slice_yields crate-test inf-server lib a_close_ends_its_names_a_slice_a_turn subs-slice"
  "inf_canary_subs_sweep_sums crate-test inf-server lib an_iteration_and_a_mirror_read_no_name subs-sweep-reads"
  "inf_canary_subs_unbounded crate-test inf-server lib a_command_past_the_bound_is_refused_whole subs-bound"
  # ADR-0139 A1.2: the need charges a heap block an insert. Planted, it
  # charges none, and a long key's insert draws past its need.
  "inf_canary_suffix_uncharged crate-test inf-store lib the_need_covers_every_batch_on_a_full_right_edge blocks drawn"
  # A failed barrier of the shard's directory over a MANIFEST's rename is followed by a new
  # staging, rename and barrier (ADR-0221 D4). Planted, it is believed: the commit frees
  # what the old MANIFEST names over a rename no barrier covered.
  "inf_canary_swap_dir_believed crate-test inf-sim lib a_failed_manifest_barrier_is_not_believed ShardDir, seed 0, 1 failed, cut at 1: a failed barrier published"
  # A failed barrier of the `.ick`'s directory is asked no second time (ADR-0221 D4).
  # Planted, it is, and its answer believed: the cut takes the name the first owed.
  "inf_canary_swap_retry_believed crate-test inf-sim lib a_failed_directory_barrier_is_not_believed the boot refused"
  # The same of the staged MANIFEST's own barrier. Planted, it is believed and the rename
  # puts bytes the cut takes over the old MANIFEST.
  "inf_canary_swap_stage_believed crate-test inf-sim lib a_failed_manifest_barrier_is_not_believed Stage, seed 0, 1 failed, cut at 2: the boot refused"
  # The sweep and an Over leave the kept bit; only an index's own measure takes it (ADR-0223
  # D18). Planted, the sweep takes it, and a swept served index stops counting at step 4.
  "inf_canary_sweep_strikes_kept crate-test inf-store test:index_maint_meter a_write_the_waiting_kept_cannot_hold_is_refused a swept served index's write was admitted"
  # Planted, the hook's Over takes it, and an Over-vetoed served index stops counting.
  "inf_canary_sweep_strikes_kept crate-test inf-store test:index_maint_meter an_over_vetoed_served_index_keeps_its_bit an Over-vetoed served index's write was admitted"
  # Planted, the gate hook's sweep takes it from a kept builder, which stops counting.
  "inf_canary_sweep_strikes_kept crate-test inf-store test:index_maint_meter a_hook_sweep_keeps_the_kept_builder_counted a write the kept builder cannot hold admitted after the hook's sweep"
  # ADR-0253 D1: a barrier makes durable what stood on its file when it was sent, and the
  # ledger credits it with that prefix alone. Planted, a sync is credited with the prefix
  # written at its end, so a frame that landed while it was at the device is acknowledged under
  # it, and the cut at these seeds takes an acknowledged `always` write.
  "inf_canary_sync_covers_late_writes m2-durable DURABILITY --seed 0xd5ee017c"
  "inf_canary_sync_covers_late_writes m2-slow-barrier DURABILITY --seed 0xd5ee003a"
  # A boot that refuses for lost covered data is a violation, for no scenario's disk loses any
  # (ADR-0031 D4). Planted, a frame is stamped with bytes that landed while the sync was at the
  # device; the cut at each seed takes them and keeps the frame. It takes two frames behind one
  # sync, which the hold merges (ADR-0277): red in one seed of 15,000 on the reference device,
  # this one, and in none of m2-combined's, so its driver is read on the slow barrier.
  "inf_canary_sync_covers_late_writes m2-durable LOSS-CLAIMED --seed 0xd5ee22dd"
  "inf_canary_sync_covers_late_writes m2-slow-barrier LOSS-CLAIMED --seed 0xd5ee000e"
  "inf_canary_sync_covers_late_writes m2-combined-slow-barrier LOSS-CLAIMED --seed 0xd5ee0028"
  # The flat table of a pool's chunks: planted, a trim leaves its room whole.
  "inf_canary_table_never_cut crate-test inf-store lib a_trim_cuts_a_table_under_a_quarter_full a trim's pop on a budget of"
  # ADR-0038 D5: an interned document's reads walk its key table, each entry charged:
  # a lookup's needle once, a yielded key's, a reply's one pass. Planted, the table is
  # walked free, and each charge row of an interned form reads the plain form's count.
  "inf_canary_table_walk_free crate-test inf-doc/doc-intern-keys test:intern_equiv a_tabled_key_search_is_charged_its_needles_table_walk table entries charged"
  "inf_canary_table_walk_free crate-test inf-doc/doc-intern-keys test:intern_equiv a_tabled_key_yielded_is_charged_the_table_entries_it_passes table entries charged"
  "inf_canary_table_walk_free crate-test inf-doc/doc-intern-keys test:intern_equiv a_reply_of_an_interned_value_is_charged_one_pass_of_its_table table entries charged"
  "inf_canary_table_walk_free crate-test inf-doc/doc-intern-keys test:intern_equiv a_walk_past_tabled_keys_is_charged_its_searches_alone table entries charged"
  # No idx_meter counter moves in a replay (ADR-0223 D19). Planted, a tail's discard counts as a
  # live refusal.
  "inf_canary_tail_counts_live crate-test inf-store test:index_sidecar a_tail_trip_after_the_load_commits_as_a_rebuild_not_ready an idx_meter counter moved in a replay"
  # Nor does a replay's hook: its spent removal meter is counted live alone. Planted, it
  # counts in a replay.
  "inf_canary_tail_counts_live crate-test inf-store test:index_sidecar a_replay_s_spent_hook_counts_no_meter an idx_meter counter moved in a replay's hook"
  # A tail's discard leaves the kept bit as the boot seeded it (ADR-0223 D18, D19). Planted, it
  # takes it, and a discharged index stops counting at step 4.
  "inf_canary_tail_forgets_kept crate-test inf-store test:index_sidecar a_tail_trip_after_the_load_commits_as_a_rebuild_not_ready after a tail's discard"
  # ADR-0058 A1.3: replay takes a record whose length nobody knows, and the count is no longer exact.
  # Planted, it is still called so, and the file is never read to learn it.
  "inf_canary_taken_called_exact crate-test inf-store lib recovered_files_count_slots_and_clamp_restores TAKEN"
  "inf_canary_taken_called_exact m4-recovery LIVE-SET-SHORT"
  # A class handle carries its slab's `SlabInstance`, which `reserve` compares first (ADR-0171
  # A2.1). Planted, the compare is skipped, and another executor's class, built alike, is
  # granted.
  "inf_canary_task_class_instance_blind crate-test inf-runtime test:executor a_class_and_a_task_of_one_executor_are_foreign_to_another_built_alike not Granted on the other"
  # An id's lookup reads its task's header after the class's instance compare and the index's
  # bound against the class's slots: two censuses of one cell mint equal instances (ADR-0194
  # D5). Planted, the bound is skipped, and another executor's id reads past the header array.
  "inf_canary_task_id_index_unbounded crate-test inf-runtime test:executor an_id_another_class_minted_past_this_class_is_stale a header's index lies in its array"
  # ADR-0236 A2.2: an attempt that made little room is paid off before the next, and one table of many
  # files holds the attempts apart. Planted, neither row is read.
  "inf_canary_thin_unread crate-test inf-server lib a_thin_attempt_is_paid_off_before_the_next EARLY: a byte under it"
  "inf_canary_thin_unread crate-test inf-server lib a_table_of_many_files_holds_the_attempts_apart EARLY: 1025 files"
  # ADR-0236 A2.2: the thin wait ends once the emptied files hold an eighth of what was written.
  # Planted, it is served whole beside a table that was deleted meanwhile.
  "inf_canary_thin_wait_stands crate-test inf-server lib a_thin_wait_ends_once_an_eighth_is_emptied THIN WAIT"
  # ADR-0253 D4: the rotor writes through behind its zero-fill's barrier alone. Planted, a
  # sparse segment is taken for a pre-zeroed one, and each of its frames commits an extent.
  "inf_canary_through_into_holes crate-test inf-log test:direct_segments a_rotor_writes_through_into_a_hole_only_behind_a_kill a frame written through into a hole"
  "inf_canary_through_into_holes m2-durable WRITE-THROUGH-UNMAPPED --seed 0xd5ee0001"
  # ADR-0253 D3: the simulated disk makes a write-through durable with its own mapping and
  # nothing beside it. Planted, it takes the file's other volatile writes with it.
  "inf_canary_through_takes_neighbour crate-test inf-log test:direct_segments sim_write_through_covers_no_write_beside_it a write-through took its neighbour"
  "inf_canary_tier_barrier_early crate-test inf-server lib a_rounds_barriers_wait_for_its_last_write a barrier is offered with a write of its round in flight"
  # The tiered budgets' sum against the machine's memory (ADR-0053 D1). Planted, each namespace's
  # MAINTAIN-SLICE is left out, so budgets that pass the memory by it alone are said to fit.
  "inf_canary_tier_budget_drops_slice crate-test inf-server lib the_tiered_budgets_are_held_against_the_machines_memory A SUM WITHOUT ITS SLICES"
  # A tier flush that wedges ends the R3-exit legs (ADR-0240 A1.4): at the first -STALLED where every
  # round is bounded, at one hang bound for the leg where none is. Planted, a cell plans one
  # round and no other.
  "inf_canary_tier_flush_wedges crate-test inf-server test:node_e2e two_backlogged_tiered_namespaces_at_the_256_cell_share_keep_every_acknowledged_write TIER_FILL_WEDGED:"
  "inf_canary_tier_flush_wedges crate-test inf-server test:node_e2e two_backlogged_tiered_namespaces_on_one_cell_acknowledge_every_write TIER_FILL_STALLED:"
  # The sweep counts each visit that keeps a connection the server owes past its clock
  # (`idle_sweep_deferrals_cell`, ADR-0193 D4), the instrument's liveness. Planted, the visit
  # is kept and not counted, and the held client's test reads no deferral.
  "inf_canary_timeout_deferral_uncounted crate-test inf-sim lib timeout_spares_a_command_held_at_a_frozen_peer deferrals-unread"
  # `timeout` judges no client of a stalled cell: the sweep reads the stall's end the plane
  # keeps (ADR-0193 D1, D2). Planted, it reads none, and a client whose PING the stall holds
  # unread is closed during the stall.
  "inf_canary_timeout_judges_stalled_cell crate-test inf-sim lib timeout_spares_the_replies_of_a_stalled_cell reply-owed-close"
  # `timeout` judges a connection only when the server owes it nothing (ADR-0193 D1). Planted,
  # the sweep closes a slot the server owes past its clock, as the receive clock alone did:
  # the client of a command held at a frozen peer, and of an `always` write held on the
  # device's barrier, is closed before its reply, and no deferral is counted.
  "inf_canary_timeout_receive_clock_only crate-test inf-sim lib timeout_spares_a_command_held_at_a_frozen_peer reply-owed-close"
  "inf_canary_timeout_receive_clock_only crate-test inf-sim lib timeout_spares_an_always_write_held_on_its_fsync reply-owed-close"
  # A send is activity: the offer and its completion restart the clock (ADR-0193 D2).
  # Planted, neither stores it, and a client answered after a two-timeout hold is closed a
  # step after its reply.
  "inf_canary_timeout_send_not_activity crate-test inf-sim lib timeout_spares_a_command_held_at_a_frozen_peer reaped-before-window"
  # A slot is idle since the later of its clock and its cell's last stall's end (ADR-0193 D2).
  # Planted, the clock alone, and at the stall's end a client whose PING waits in the net for a
  # receive buffer is closed with it unread.
  "inf_canary_timeout_since_ignores_stall crate-test inf-sim lib timeout_spares_the_replies_of_a_stalled_cell reply-owed-close"
  # ADR-0086 D4 as amended: a packed tail that ends off the alignment is reopened packed under
  # a `Direct` rotor. Planted, the transition boot keeps the first life's class, so it reopens
  # none of them, and each cell's end on the image says it owed one.
  "inf_canary_transition_class_kept m2-mode-transition TRANSITION-TAIL --seed 0xa9f10520"
  # A flush, a rebuild, a sidecar's discard and a boot veto's discharge empty an index's tree in
  # place, and the ticks free its chunks. Planted, a new tree takes its place and the old one is
  # dropped in the step.
  "inf_canary_tree_dropped_inline crate-test inf-store lib a_site_that_empties_a_tree_frees_nothing_and_the_ticks_free_the_rest chunks freed inside the step"
  # A trim step of that pool frees past its budget.
  "inf_canary_trim_unbounded crate-test inf-store lib a_trim_step_keeps_to_its_budget on a budget of 1"
  # And so does the cell's MAINTAIN tick, over every marked tree's pools.
  "inf_canary_trim_unbounded crate-test inf-store lib a_tick_keeps_to_its_budget a tick of 0 freed"
  # A tick keeps a store's turn until that store's slice resets it for every job of the store
  # (ADR-0223 D16). Planted, the turn is kept for the job the pick met alone, so the store's
  # other job reads its turn from before the slice.
  "inf_canary_turn_slot_per_job crate-test inf-store test:index_maint_meter a_stores_next_walk_begins_in_the_tick_its_last_ends a store's turn read stale"
  # One walk a store (ADR-0223 D16). Planted, the turn and the walk's begin let a second begin.
  "inf_canary_two_builds_a_store crate-test inf-store test:index_maint_meter a_store_builds_one_index_at_a_time two indexes of one store building"
  # The bracket's end parks a noted build only where a key changed (ADR-0223 D17). Planted,
  # it parks it always, so an EXPIRE of a document past the build parks it.
  "inf_canary_unchanged_parks crate-test inf-store test:index_maint_meter expire_and_persist_leave_every_index EXPIRE parked the build"
  # ADR-0236 A2.1: a commit seals no file that begins at the walk's watermark, so its dead bytes are
  # not the landing's: a need seals it (ADR-0257 D4). Planted, a checkpoint is asked for it for good.
  "inf_canary_unclaimed_file_asked crate-test inf-store test:tiered_room_need a_refused_write_seals_the_open_file_that_no_commit_seals FOR NOTHING"
  # A checkpoint's unit lists tier files, and waits for the names above them (ADR-0261 D4).
  # Planted, it is staged while one is owed: a cut leaves a node that does not start.
  "inf_canary_unit_before_attach_syncs crate-test inf-sim/dst lib boot_order::attach::a_checkpoints_unit_waits_for_the_names_above_its_tier_files A UNIT OVER A DIRECTORY A CUT MAY TAKE"
  # ADR-0156 D3: only a consumed `Unlinked` or `AlreadyAbsent` drops a file's
  # owner. Planted, the cell drops it at any result, so a failed unlink is
  # never retried, and the dropped namespace's file is on the disk once
  # every dropped owner has drained.
  "inf_canary_unlink_result_ignored m4-ns-lifetimes RETIRE-WINDOW"
  # An op that is not staged runs once those staged before it have run. Planted, it runs first.
  "inf_canary_unstaged_op_passes_the_stage crate-test inf-sim lib a_drain_of_named_applies_answers_in_the_order_it_was_sent batch-order"
  # The io_uring driver dispatches a reap's completions in the kernel's order, so the bytes a
  # peer wrote before its FIN, posted in one reap with the end of stream, come first. Planted,
  # the reap is dispatched last first, and the end of stream comes before the bytes.
  "inf_canary_uring_cqe_order_reversed crate-test inf-runtime/uring test:driver_conformance multishot_recv_posts_data_before_eof eof-before-data"
  # The end of stream ends the receive: io_uring re-arms a finished multishot receive only after
  # a positive result. Planted, a zero result re-arms it too, and the half-closed socket posts
  # a second zero-length Recv.
  "inf_canary_uring_eof_rearms crate-test inf-runtime/uring test:driver_conformance eof_ends_the_receive recv-after-eof"
  # A JSON write's class is one table of the command surface (ADR-0223 D6): JSON.DEL and
  # JSON.FORGET remove what their path names. Planted, the table reads them as writes in place,
  # and a removal at [3] keeps an index on [5] stale.
  "inf_canary_verb_class_in_place crate-test inf-server lib a_pruned_index_equals_a_rebuild_over_the_planes_verbs pruned index ≠ a rebuild after"
  # A wait dropped while queued unlinks its node and gives it back to the cell's pool in the
  # same step (ADR-0177 D5). Planted, the drop leaves the node linked: the pool keeps it, and a
  # thousand drops on one key fill the pool and starve the first polls after them.
  "inf_canary_void_hook_all crate-test inf-store test:index_maint_meter a_void_prune_hooks_the_pruned_index_alone a converged remove finds its entry"
  "inf_canary_wait_drop_keeps_node crate-test inf-runtime lib a_wait_dropped_while_queued_leaves_no_entry wait-node-kept"
  # A list's wake takes its oldest wait (ADR-0177 D5). Planted, the newest.
  "inf_canary_wait_list_wakes_newest crate-test inf-runtime test:executor waitlist_is_fifo_and_wake_one_wakes_exactly_one first waiter first"
  # The cell's wait nodes and its watermark gate's entry array, one entry a node, are resident
  # from the pool's build (ADR-0177 D5, D8 with A1), inside the gate row's per-cell remainder.
  # Planted, the pool and its array are built over (1 + k) T, k the fewest counts of T whose
  # node and entry bytes pass ten times the idle-resident tool's 256 KiB control a cell: the
  # idle node's resident memory a cell rises by k x T x (s_node + s_entry), 12 x 2,826 x
  # (56 + 24) B at 4 cells. The bytes are that product at the strides the bill's test reads; a
  # stride that moves moves them with it.
  "inf_canary_wait_nodes_oversized binary idle-resident IDLE-RESIDENT-OVER --plant-bytes-cell 2728320 --control-bytes-cell 262144 --plant-row wait-nodes"
  # A walk counts the holders alone (ADR-0223 D15). Planted, a queued or parked neighbour
  # that holds nothing is counted too, and the index that fits parks at the hopeless one.
  "inf_canary_walk_counts_neighbours crate-test inf-store test:index_maint_meter the_hopeless_index_parks_alone the build that fits parks at its neighbour's count"
  # Every entry a walk offers a tree weighs, one it holds already too (ADR-0223 A1 rule 1).
  # Planted, a fresh insert alone weighs, and 63 documents the writes put in the tree pass in one tick.
  "inf_canary_walk_entry_fresh_only crate-test inf-store test:index_maint_meter a_tick_weighs_an_entry_its_tree_holds 63 documents the tree already holds in one tick"
  # An entry offered weighs 20 units and one a 16 B of key (ADR-0223 A1 rule 1). Planted,
  # it weighs nothing, and 64 documents of 4,096 numbers pass in one tick.
  "inf_canary_walk_entry_unweighed crate-test inf-store test:index_maint_meter a_tick_weighs_the_entries_it_offers 64 documents of 4,096 numbers in one tick"
  # A slice cut inside a group resumes past the last hash it passed (ADR-0223 A1 rule 2).
  # Planted, the hash is not kept, and a group of budget-sized documents never ends.
  "inf_canary_walk_group_restarts crate-test inf-store test:index_maint_meter a_group_past_the_budget_ends a group past the budget never ends"
  # A group's documents are walked in hash order under a position that names a hash
  # (ADR-0223 A1 rule 2). Planted, in slot order, and the lower hash behind it is never walked.
  "inf_canary_walk_group_unsorted crate-test inf-store test:index_maint_meter a_tick_ended_inside_a_group_resumes_by_hash the converged tree lacks a key"
  # A checkpoint's walk names what stood at its begin and nothing later (ADR-0260 D1, D2).
  # Planted, it has no cut: what is written while it goes on is imaged too, a blob's reference
  # with it, and across the index's doublings; from the wire, a checkpoint under writes costs
  # them beside what stood at its begin; in the simulator, it costs them too, and its walk goes
  # on until they fill the window.
  "inf_canary_walk_images_late crate-test inf-server test:node_e2e a_checkpoint_under_writes_costs_what_stood_at_its_begin a checkpoint past what stood at its begin"
  "inf_canary_walk_images_late crate-test inf-sim lib a_checkpoint_costs_what_stood_at_its_begin_however_much_is_written_under_it past what stood at the begin"
  "inf_canary_walk_images_late crate-test inf-sim lib a_walk_under_writes_ends_before_they_fill_the_window the walk outlasted the window's room"
  "inf_canary_walk_images_late crate-test inf-store test:ckpt_walk_resume the_tiered_walk_names_nothing_late_across_doublings from the watermark to the cut, and nothing late"
  "inf_canary_walk_images_late crate-test inf-store test:tiered_replay a_walk_leaves_out_a_blob_written_after_its_begin blob:begin is imaged"
  "inf_canary_walk_images_late crate-test inf-store test:tiered_replay a_walk_leaves_out_what_is_written_after_its_begin the images are the slots from W to the cut"
  # A holder a walk counts sums its key bytes with the walking index's (ADR-0223 D15).
  # Planted, they leave the sum, and the walk past the key-bytes cap converges.
  "inf_canary_walk_key_bytes_unsummed crate-test inf-store test:index_maint_meter a_walk_sums_a_holders_key_bytes a counted index's key bytes left a walk's sum"
  # A kept index's stop in another's walk strikes it, never parks the walking one (ADR-0223 D18).
  # Planted, it parks the walking one, as a holder's would.
  "inf_canary_walk_parks_for_kept crate-test inf-store test:index_maint_meter a_walk_strikes_the_kept_it_cannot_hold_and_walks_the_document_again the other index's walk parked"
  # A walk's group is read masked by the table it reads (ADR-0223 A1 rule 2). Planted,
  # unmasked, and after a FLUSHALL's smaller table the position indexes past it.
  "inf_canary_walk_position_unmasked crate-test inf-store test:index_maint_meter a_flush_under_a_walk_masks_its_position index past the table"
  # A unit passes once every member is measured or reaped (ADR-0223 A1 rule 2). Planted, a
  # reap ends its unit, and the live member of the hash after it is never walked.
  "inf_canary_walk_reap_ends_unit crate-test inf-store test:index_maint_meter a_unit_whose_member_is_reaped_walks_its_live_one the converged tree lacks a key"
  # A walk over a bracket's indexes names the ordinals its table holds, the table making every
  # walk. Planted, the walk takes any mask, and one past the block is not caught where it is made.
  "inf_canary_walk_takes_any_mask crate-test inf-store lib a_walk_past_the_held_ordinals_is_caught_where_it_is_made a walk past the held ordinals is caught"
  # A tick of the walk spends 2²² units (ADR-0223 A1 rule 1). Planted, the units are never
  # read, and documents each past the budget pass in one tick.
  "inf_canary_walk_tick_uncharged crate-test inf-store test:index_maint_meter a_tick_spends_its_units_and_one_more a tick spent past its budget and one unit"
  # The documents of one hash are one unit, passed whole (ADR-0223 A1 rule 2). Planted, one
  # a document, and the second of the hash is at the position: never walked.
  "inf_canary_walk_unit_split crate-test inf-store test:index_maint_meter two_keys_of_a_hash_pass_as_one_unit the converged tree lacks a key"
  # A slice of the walk weighs an entry it stages nothing for as a reference (ADR-0221 D11: a
  # slice is bounded). Planted, it weighs nothing, and one slice walks a table held in RAM whole.
  "inf_canary_walk_visits_unweighed crate-test inf-sim lib a_slice_of_a_walk_that_stages_nothing_is_bounded_by_its_visits entries visited in one slice"
  # A fan past its units settles its oldest leg and keeps its outcome (ADR-0177 D4). Planted, the
  # outcome settled is lost, in the window that folds and the one that keeps it.
  "inf_canary_window_drops_settled crate-test inf-server lib a_full_window_settles_its_oldest window-lost-a-leg: NUMSUB behind 31 GETs"
  # The window refuses a bracket that meets a closed index, and admits one its prune keeps off
  # (ADR-0139 A1.1). Planted, the window refuses the whole store.
  "inf_canary_window_refuses_store crate-test inf-store test:index_prospect a_lost_bracket_closes_at_its_exit_and_reopens_when_its_rebuild_walks the prune keeps off"
  # The window's reply is split by its walk's state (ADR-0139 A1.4): `TRYAGAIN` only while a walk
  # will reopen the index. Planted, the stopped window (a lost bracket's request stuck on the
  # spent generation counter) answers `TRYAGAIN` too, and the admit wire leg reads the stopped
  # rows' bytes from both protocols' clients.
  "inf_canary_window_reply_unsplit m45-backfill stopped-window:"
  # It settles with legs out behind it, which it keeps. Planted, they are lost.
  "inf_canary_window_settle_drops_younger crate-test inf-server lib a_full_window_settles_its_oldest window-lost-a-leg: NUMSUB behind 30 GETs"
  # A word resolves its slot by the generation bits it carries, the low bits of the occupant's
  # (ADR-0194 D6 with A2). Planted, the whole generation is compared with the field, and from
  # a slot's 2²³-th use its word reads Stale.
  "inf_canary_word_resolve_unmasked crate-test inf-foundation lib a_word_resolves_its_slot_past_the_field_width key-stale-past-width"
  # The same plant at the shipped topology: every cell's fabric holders start two uses short of
  # the key's generation field, so a fan's word past it resolves stale and its reply is lost.
  "inf_canary_word_resolve_unmasked m0-capacity fan-reply-lost --close-leg holder-near-wrap"
  # A write that replaces a blob whole reads none of it (ADR-0255 D2). Planted, the pump reads the
  # displaced value's extent, and the victim's commands wait behind it.
  "inf_canary_write_reads_old_extent m4-extent-window peer-victim-held --window-leg peer"
  # A bracket's write set holds at most WRITE_SET_KEYS_MAX keys, so an admit's word names each
  # slot (ADR-0139 D10). Planted, the begin notes the key past the cap and admits the write.
  "inf_canary_write_set_uncapped crate-test inf-store test:index_prospect a_write_set_at_its_cap_admits_and_one_key_past_it_is_refused a key past the cap is refused"
  # A database or a namespace with no index pays its guard alone (ADR-0139 A1.1 row 3). Planted, a
  # guard that opens no bracket runs a fenced chain and counts it: the tally reads the writes at each entry.
  # These rows, one an entry, are the plant's reachability; its timing red is the zero-index
  # bench's planted leg.
  "inf_canary_zero_index_tax crate-test inf-server lib a_zero_index_write_pays_the_guard_alone_at_the_parse_stage a zero-index write taxed at the parse stage"
  "inf_canary_zero_index_tax crate-test inf-server lib a_zero_index_write_pays_the_guard_alone_inline a zero-index write taxed inline"
  "inf_canary_zero_index_tax crate-test inf-server lib a_zero_index_write_of_a_namespace_pays_its_check_alone_at_home a namespace's zero-index write taxed at home"
  "inf_canary_zero_index_tax crate-test inf-server lib a_zero_index_write_of_a_namespace_pays_its_check_alone_at_its_owner a namespace's zero-index write taxed at its owner"
)
if [ -n "${INF_CANARY_ROWS_FILE:-}" ]; then
  # A fixture's table is ordered whole.
  [ -f "$INF_CANARY_ROWS_FILE" ] || { echo "sim-canaries: no rows file $INF_CANARY_ROWS_FILE"; exit 2; }
  rows=() ordered_rows=()
  while IFS= read -r line; do [ -n "$line" ] && ordered_rows+=("$line"); done < "$INF_CANARY_ROWS_FILE"
elif [ "${#rows[@]}" -ne "$historical_rows" ]; then
  echo "sim-canaries: SCOPE ERROR — the table's first part holds ${#rows[@]} rows, not" \
    "$historical_rows: a new row goes in the ordered part, in its cfg's place"
  exit 1
fi
rows+=(${ordered_rows[@]+"${ordered_rows[@]}"})
[ "${#rows[@]}" -gt 0 ] || { echo "sim-canaries: SCOPE ERROR — no canary rows"; exit 1; }

# crate_package_ok <package[/features]>: the row's package token is a
# package name, alone or with a `/` and a comma-separated list of feature
# names; an empty list (`pkg/`) or an empty name in it is malformed.
crate_package_ok() {
  [[ "$1" =~ ^[A-Za-z0-9_-]+(/[A-Za-z0-9_-]+(,[A-Za-z0-9_-]+)*)?$ ]]
}

# binary_flags_ok <instrument[/features]> <flag…>: a binary row's flags are a
# plant's. An `idle-resident` row's name `--plant-bytes-cell` and never
# `--budget-bytes-cell`: a plant's bytes separate it from the plain node's
# same-binary boots, so a caught row has its control green by construction; a
# budget names no such separation. A `fork-cost` row's plant is a vacuity
# plant, read by the liveness leg alone: it names no features, as its
# control is the plain node, its flags `--liveness-only`, and never
# `--control-command`, which would send a command the plant does not
# touch. A `scan-storm` row names its `--leg`, the storm's leg its plant is
# read on, and no features: its base is the plain node, so a feature would make
# its plant more than its cfg. Another instrument is no binary row's.
binary_flags_ok() {
  local flag plant=0
  case "${1%%/*}" in
    idle-resident) ;;
    scan-storm)
      case "$1" in */*) return 1 ;; esac
      shift
      for flag in "$@"; do
        case "$flag" in --leg) plant=1 ;; esac
      done
      [ "$plant" -eq 1 ]
      return
      ;;
    fork-cost)
      case "$1" in */*) return 1 ;; esac
      shift
      for flag in "$@"; do
        case "$flag" in
          --liveness-only) plant=1 ;;
          --control-command) return 1 ;;
        esac
      done
      [ "$plant" -eq 1 ]
      return
      ;;
    *) return 1 ;;
  esac
  shift
  for flag in "$@"; do
    case "$flag" in
      --plant-bytes-cell) plant=1 ;;
      --budget-bytes-cell) return 1 ;;
    esac
  done
  [ "$plant" -eq 1 ]
}

# kind_deadline_s <kind>: a run's deadline in seconds on a row of that kind, `crate-test`,
# `clippy`, `loom`, `binary` or a scenario's name, or, for the kind `build`, of each build the lane
# runs. A deadline is a hang bound: it ends a run that would wait forever and never decides
# pass or fail, so it sits far above the slowest run a sound build makes. A row kind's is 6
# times the slowest row of that kind the lane timed on the dev box (24 cores, K = 4: the
# whole lanes of 2026-11-19 and the rows of 2026-11-25 and 26), rounded up to a minute. A
# row's elapsed holds both its legs, and on the table's first cfg its planted build too, so
# one run takes at most that. The 6 is a guess at the nightly's hosted runner, untimed: 16 GB
# on 4 vCPUs, or 7 GB on 2, as its workflow says, where the slowest tests run 10 threads, so
# 2.5 or 5 times fewer cores, on slower ones; a hang then costs its shard minutes of the job's
# 360.
#   crate-test  96.2 s  inf_canary_recover_sweep_gone_counted's boot-at-size test   600 s
#   clippy      18.4 s  inf_canary_ql_await_holding_listed's first row, its planted 600 s
#                       check build cold, its plain one warm (2026-12-11)
#   loom        58.6 s  inf_canary_post_rings_no_wake's model                      360 s
#   scenario    88.3 s  inf_canary_foreign_segment's m2-recycle --sweep 64         540 s
#   binary      91 s    idle-resident's run (its catch line's second figure, 90 or  600 s
#                       91 s in 22 runs; the row's 160.5 s holds the planted node's build)
#   build       148.2 s the slowest build ahead (K = 4); an hour holds a cold one on  3600 s
#                       the runner many times over, and ends a build that cannot end
# 2026-11-26: the four row kinds' values are the dev box's; each is to be read again from the
# first timed nightly's `<label>: elapsed` lines, as 6 times its kind's slowest there.
# The clippy kind departs from the rule: its two legs are check builds, which the lane builds
# nothing ahead for, so its first row on the runner may hold two cold builds where the dev box
# timed one, and 6 times 18.4 s (120 s) would hold a cold build to a run's slack. It keeps
# the crate-test kind's 600 s until the first timed nightly's clippy rows are read the same way.
# A row whose runs need more carries its own deadline, `deadline=<N>s` as its last word,
# with the reason in its comment.
kind_deadline_s() {
  case "$1" in
    crate-test) echo 600 ;;
    clippy) echo 600 ;;
    loom) echo 360 ;;
    binary) echo 600 ;;
    build) echo 3600 ;;
    *) echo 540 ;;
  esac
}

# row_words <row>: sets `words`, the row's words (split as every reader of a row splits
# it, on blanks and tabs) less a last `deadline=<N>s`, and row_deadline_s, that N, or empty
# where the row takes its kind's (kind_deadline_s). Non-zero when a word begins `deadline=`
# and is not the last one spelled `deadline=<N>s`, N 1 to 99999 with no leading zero: a
# misspelt deadline read as a witness word or a flag would leave its row on the kind's
# without a word. The pre-pass and the run read a row through it alone, so both read its
# deadline one way; a row that holds no `deadline=` anywhere is its words already.
row_words() {
  local word count
  # shellcheck disable=SC2206
  words=($1)
  row_deadline_s=''
  case "$1" in *deadline=*) ;; *) return 0 ;; esac
  count=${#words[@]}
  if [ "$count" -gt 0 ] && [[ "${words[$((count - 1))]}" =~ ^deadline=([1-9][0-9]{0,4})s$ ]]; then
    row_deadline_s=${BASH_REMATCH[1]}
    words=("${words[@]:0:$((count - 1))}")
  fi
  for word in ${words[@]+"${words[@]}"}; do
    case "$word" in deadline=*) return 1 ;; esac
  done
}

# row_ok <row>: the row starts with its cfg, `inf_canary_<name>` with a name
# of letters, digits and `_`, as the cfg names the row's planted directory
# under the root: another spelling could name a path outside it or another
# directory of it. Its words are its kind's: `<cfg> crate-test
# <package[/features]> <lib|bin|test:NAME> <test> [witness…]`, `<cfg> loom
# <package> <test> <witness>`, `<cfg> binary <instrument> <token>
# <flags…>`, or a scenario's `<cfg> <scenario> <expected> [flags…]`, each
# with or without a last `deadline=<N>s` (row_words), read without it.
cfg_spelled='^inf_canary_[A-Za-z0-9_]+ '
binary_word='^[A-Za-z0-9][A-Za-z0-9_-]*$'
# A binary row's instrument, and after a `/` the planted node's features.
binary_instrument='^[A-Za-z0-9][A-Za-z0-9_-]*(/[A-Za-z0-9_-]+(,[A-Za-z0-9_-]+)*)?$'
row_ok() {
  local parts
  [[ "$1" =~ $cfg_spelled ]] || return 1
  row_words "$1" || return 1
  parts=(${words[@]+"${words[@]}"})
  case "${parts[1]:-}" in
    crate-test)
      [ "${#parts[@]}" -ge 5 ] && crate_package_ok "${parts[2]}" \
        && [[ "${parts[3]}" =~ ^(lib|bin|test:[A-Za-z0-9_-]+)$ ]]
      ;;
    loom) [ "${#parts[@]}" -eq 5 ] ;;
    clippy)
      [ "${#parts[@]}" -eq 4 ] && crate_package_ok "${parts[2]}" \
        && [[ "${parts[3]}" =~ ^[a-z_][a-z0-9_]*(::[A-Za-z_][A-Za-z0-9_]*)+$ ]]
      ;;
    binary)
      [ "${#parts[@]}" -ge 5 ] && [[ "${parts[2]}" =~ $binary_instrument ]] \
        && [[ "${parts[3]}" =~ $binary_word ]] && binary_flags_ok "${parts[2]}" "${parts[@]:4}"
      ;;
    *) [ "${#parts[@]}" -ge 3 ] ;;
  esac
}

# row_label <row words…>: `<cfg> <kind> <subject>`, the subject a crate
# test's or Loom model's name, a binary row's instrument, or a scenario with
# its flags.
row_label() {
  case "$2" in
    crate-test) echo "$1 crate-test $5" ;;
    clippy) echo "$1 clippy $4" ;;
    loom) echo "$1 loom $4" ;;
    binary) echo "$1 binary $3" ;;
    *) echo "$1 scenario $2${4:+ ${*:4}}" ;;
  esac
}

# rows_out_of_order <row…>: prints the first row whose cfg sorts before the
# cfg of the row above it, in byte order; non-zero when there is none. Every
# reader of a pipe here reads it whole: under pipefail an awk that exits
# early kills its writer with SIGPIPE on a long input, and the pipeline's
# status is then the writer's 141, not the reader's verdict.
rows_out_of_order() {
  printf '%s\n' "$@" | LC_ALL=C awk '
    !found && NR > 1 && $1 < cfg { print $0 " (after " cfg ")"; found = 1 }
    { cfg = $1 }
    END { exit !found }'
}

# The pre-pass: every row of the table is read before the first build.
for row in "${rows[@]}"; do
  row_ok "$row" || { echo "sim-canaries: SCOPE ERROR — malformed row: $row"; exit 1; }
done
if [ "${#ordered_rows[@]}" -gt 0 ] && misplaced=$(rows_out_of_order "${ordered_rows[@]}"); then
  echo "sim-canaries: SCOPE ERROR — a row out of its cfg's place: $misplaced"
  exit 1
fi
# The process-group premise (run_deadline): a run ends as its process group, so a process
# that leaves the group (a new session or group) outlives the run's end, and the lane sees
# nothing of it. No Rust file under crates/, bins/ or tests/ may spell a way out: `setsid`,
# `setpgid`, `setpgrp`, `process_group` or `pre_exec` (which runs any code in the child) on
# any line is a scope error naming it, until the lane ends such a process by another means.
# It reads text: a name split in the text is review's. The lane's own table is read with the
# tree it runs in; a rows file, the self-test's stub route, reads no tree.
# shellcheck source=source-files.sh
. scripts/source-files.sh
group_scan=''
if [ -z "${INF_CANARY_ROWS_FILE:-}" ]; then
  rust_files=$(source_files '*.rs' crates bins tests) || {
    echo "sim-canaries: SCOPE ERROR — the process-group premise cannot list crates/, bins/ and" \
      "tests/"
    exit 1
  }
  [ -n "$rust_files" ] || { echo "sim-canaries: SCOPE ERROR — no Rust file to read"; exit 1; }
  IFS=$'\n' read -r -d '' -a rust_list <<<"$rust_files" || true
  escape=$(LC_ALL=C awk '/setsid|setpgid|setpgrp|process_group|pre_exec/ {
      print FILENAME ":" FNR ": " substr($0, 1, 120); found = 1
    }
    END { exit found ? 3 : 0 }' "${rust_list[@]}") || {
    status=$?
    if [ "$status" -eq 3 ]; then
      echo "sim-canaries: SCOPE ERROR — a Rust file names a way out of a process group, which a" \
        "run's end cannot reach:"
      printf '%s\n' "$escape" | sed -n '1,5p'
    else
      echo "sim-canaries: SCOPE ERROR — the process-group premise could not read its files"
    fi
    exit 1
  }
  group_scan="; ${#rust_list[@]} Rust files read, none leaving its process group"
fi
if [ "$table_only" -eq 1 ]; then
  echo "sim-canaries: table only: ${#rows[@]} rows well formed, the last ${#ordered_rows[@]}" \
    "ordered by cfg$group_scan; nothing built or run"
  exit 0
fi
if [ -n "${INF_CANARY_SHARD:-}" ]; then
  if ! [[ "$INF_CANARY_SHARD" =~ ^(0|[1-9][0-9]*)/([1-9][0-9]*)$ ]] \
      || [ "${BASH_REMATCH[1]}" -ge "${BASH_REMATCH[2]}" ]; then
    echo "sim-canaries: SCOPE ERROR — INF_CANARY_SHARD wants I/K with 0 <= I < K, got '$INF_CANARY_SHARD'"
    exit 1
  fi
  shard_i=${BASH_REMATCH[1]} shard_k=${BASH_REMATCH[2]}
  cfgs=() picked=()
  for row in "${rows[@]}"; do
    row_cfg=${row%% *} index=-1
    for j in "${!cfgs[@]}"; do
      if [ "${cfgs[$j]}" = "$row_cfg" ]; then index=$j; break; fi
    done
    if [ "$index" -lt 0 ]; then index=${#cfgs[@]}; cfgs+=("$row_cfg"); fi
    if [ $((index % shard_k)) -eq "$shard_i" ]; then picked+=("$row"); fi
  done
  echo "sim-canaries: shard $shard_i/$shard_k: ${#picked[@]} of ${#rows[@]} rows (${#cfgs[@]} cfgs)"
  [ "${#picked[@]}" -gt 0 ] || { echo "sim-canaries: SCOPE ERROR — shard $shard_i/$shard_k holds no cfg"; exit 1; }
  rows=("${picked[@]}")
fi

# Every build lands in this checkout's target root, each planted cfg in a
# directory of its own there (its RUSTFLAGS differ), and every leg runs the
# binary its own build made, whatever CARGO_TARGET_DIR holds (ADR-0198 A2).
# shellcheck source=target-root.sh
. scripts/target-root.sh
target_root_setup "$(pwd -P)"
# The simulator directory and the host are the self-test's stub routes: a
# real cargo builds into the root and runs on this host, so a row read
# elsewhere would judge another build, and one judged as another host's
# could read a red as not run. A cargo is real when none is named, or when
# it answers `--version` as cargo does: the real one or a wrapper passing
# through to it.
cargo_is_real() {
  local answer=
  if [ -n "${INF_CANARY_CARGO:-}" ]; then answer=$("$CARGO" --version 2>/dev/null || true); fi
  case "${INF_CANARY_CARGO:+named}:$answer" in
    : | named:"cargo "[0-9]*) return 0 ;;
  esac
  return 1
}
if [ -n "${INF_CANARY_SIM_TARGET:-}" ] && cargo_is_real; then
  echo "sim-canaries: SCOPE ERROR — INF_CANARY_SIM_TARGET is the self-test's stub route, and" \
    "this cargo is a real one: unset INF_CANARY_SIM_TARGET, so each row reads what it built" \
    "in $TARGET_ROOT"
  exit 1
fi
if [ -n "${INF_CANARY_HOST:-}" ] && cargo_is_real; then
  echo "sim-canaries: SCOPE ERROR — INF_CANARY_HOST is the self-test's stub route, and this" \
    "cargo is a real one: unset INF_CANARY_HOST, so each row is judged on this host"
  exit 1
fi
if [ -n "${INF_CANARY_BENCH:-}" ] && cargo_is_real; then
  echo "sim-canaries: SCOPE ERROR — INF_CANARY_BENCH is the self-test's stub route, and this" \
    "cargo is a real one: unset INF_CANARY_BENCH, so each binary row runs the inf-bench" \
    "its own build made"
  exit 1
fi

fail=0 caught=0 controls_green=0
not_run=()
work=$(mktemp -d "${TMPDIR:-/tmp}/sim-canaries.XXXXXX")
case "$work" in
  */sim-canaries.??????) [ -d "$work" ] || { echo "sim-canaries: mktemp failed"; exit 2; } ;;
  *) echo "sim-canaries: mktemp failed"; exit 2 ;;
esac
# The builds ahead, by the cfg's index in cfg_order (below): the job's
# process id, its start, and once it is waited for its exit status and the
# wait, each empty before.
ahead_pid=() ahead_began=() ahead_status=() ahead_waited=()
# groups_end <what> <process group…>: each group ends: it is sent SIGTERM, then
# SIGKILL once 3 s pass, and the end polls each group until no process of it
# is left but a zombie, its tick a 1 s read of the `tick` FIFO nobody writes (a
# tick that is no FIFO would read at once, so the end then sends SIGKILL at
# once); past 10 s it names the groups left, red. The poll is group_alive's:
# the process table (`ps`), a group alive while a process of it is listed that
# is not a zombie, and `kill -0` only when the table cannot be read: a killed
# process whose reaper is slow to collect it (an orphan left to the user's
# service manager, say) answers `kill -0` until it is reaped, where the table
# lists it as a zombie, so the poll ends at its next tick, whatever the
# reaper's pace. Only then is each group's leader, a job of the lane, waited
# for, so a leader that ignores SIGTERM never holds the poll.
groups_end() {
  local what=$1 pid alive tick=0 kill_at=3
  shift
  [ "$#" -gt 0 ] || return 0
  for pid in "$@"; do kill -TERM -- "-$pid" 2>/dev/null || true; done
  if [ -p "$work/tick" ]; then exec 4<>"$work/tick"; else kill_at=0; fi
  while :; do
    alive=''
    for pid in "$@"; do
      group_alive "$pid" >/dev/null || continue
      alive="$alive $pid"
    done
    [ -n "$alive" ] || break
    if [ "$tick" -eq "$kill_at" ]; then
      for pid in $alive; do kill -KILL -- "-$pid" 2>/dev/null || true; done
    elif [ "$tick" -ge 10 ] || [ "$kill_at" -eq 0 ]; then
      echo "   red: the process groups of $what$alive outlived SIGKILL"
      fail=1
      break
    fi
    if [ "$kill_at" -gt 0 ]; then read -r -t 1 -u 4 _ || true; fi
    tick=$((tick + 1))
  done
  if [ "$kill_at" -gt 0 ]; then exec 4>&-; fi
  for pid in "$@"; do wait "$pid" 2>/dev/null || true; done
}
# The run in flight (run_deadline, below): its process id, which names its
# process group, and its deadline's watcher job, each empty between runs.
run_pid='' run_watch=''
# jobs_stop: every job of the lane still running ends: the deadline's watcher
# at once (SIGKILL; it holds nothing), then, through groups_end, the run in
# flight and every build ahead not yet waited for, each a whole process group
# (cargo, and every compiler, linker, test and node it started). A job started
# but not yet recorded when a signal came is in `jobs -p`.
jobs_stop() {
  local j pid groups=' '
  if [ -n "$run_watch" ]; then
    kill -KILL "$run_watch" 2>/dev/null || true
    wait "$run_watch" 2>/dev/null || true
    run_watch=''
  fi
  if [ -n "$run_pid" ]; then groups="$groups$run_pid "; fi
  for j in ${ahead_pid[@]+"${!ahead_pid[@]}"}; do
    [ -z "${ahead_status[$j]:-}" ] || continue
    ahead_status[$j]=stopped
    groups="$groups${ahead_pid[$j]} "
  done
  for pid in $(jobs -p 2>/dev/null); do
    case "$groups" in *" $pid "*) ;; *) groups="$groups$pid " ;; esac
  done
  [ -n "${groups// /}" ] || return 0
  # shellcheck disable=SC2086 # the groups' ids, one word each
  groups_end "the lane's jobs" $groups
}
# On any exit every job ends first, each whole process group; then the
# work directory goes, and so do the planted directory of the cfg whose rows
# were running and of each cfg a build ahead was started for (ahead_began, set
# before the fork, so a build a signal stopped before its process id was
# recorded is counted too; remove_planted, below), so a run a
# signal stops leaves no planted build behind. The signals are trapped for the
# order: the run or build in flight, a job, ends with the builds ahead before
# anything is removed, so the removal never runs beside a cargo still writing
# into the directory, where an untrapped signal runs the exit trap at once.
# SIGKILL runs no trap and leaves the jobs.
planted_cfg=
trap 'jobs_stop
  case "$work" in */sim-canaries.??????) rm -rf -- "$work" ;; esac
  [ -z "$planted_cfg" ] || remove_planted "$planted_cfg"
  for j in ${ahead_began[@]+"${!ahead_began[@]}"}; do remove_planted "${cfg_order[$j]}"; done' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
log=$work/planted.log
control=$work/control.log
# The tick of every timed wait (groups_end, run_deadline): a FIFO the lane
# never writes, each reader opening it both ways, so a read never meets an end
# of file and lasts its whole timeout. A line written there ends the wait in
# progress as its timeout would: the self-test's clock (pass_deadline).
mkfifo "$work/tick" || { echo "sim-canaries: mkfifo failed"; exit 2; }
# The job pool at K > 1: J - K one-byte tokens in a FIFO the lane holds open
# both ways, so a token given back never blocks and a take never reads an end
# of file; a cargo that inherits a pool ignores its own job bound. J - K is
# under 1,000 bytes, which any system's pipe buffer holds.
if [ "$builds" -gt 1 ]; then
  mkfifo "$work/pool" || { echo "sim-canaries: mkfifo failed"; exit 2; }
  exec 3<>"$work/pool"
  token=$builds
  while [ "$token" -lt "$build_jobs" ]; do
    printf + >&3
    token=$((token + 1))
  done
  export CARGO_MAKEFLAGS="-j --jobserver-auth=fifo:$work/pool"
fi

# control_names <token> <control log>: zero when the plain build's own log
# carries the row's substring or witness, read as bytes with the control
# bytes dropped; prints 160 bytes of the first such line from 60 before the
# token. The whole log is read, so no writer of the pipe is cut short.
control_names() {
  tr -d '\000-\010\013-\037\177' <"$2" | TOKEN=$1 LC_ALL=C awk '
    !found && (at = index($0, ENVIRON["TOKEN"])) > 0 {
      from = at > 60 ? at - 60 : 1
      print (from > 1 ? "..." : "") substr($0, from, 160)
      found = 1
    }
    END { exit !found }'
}

# refuse_printed <what> <token>: the row's verdict when its control printed
# the token (control_names' line in $printed).
refuse_printed() {
  echo "   no catch possible: the plain build prints the $1 '$2' too, so any red reads caught:"
  echo "   $printed"
  fail=1
}

# judged_nothing <kind> <exit status> <log> [<test name>]: zero, printing
# the reason, when a run judged nothing: a crate test or Loom model that
# exited 0 with no verdict line for its test, a scenario that exited 0 with
# a line beginning `WITHHELD:`, an instrument (kind `binary`: a preflight or
# a binary row's run) that exited 2 with one. Any other exit is never
# judged nothing.
judged_nothing() {
  local line
  case "$1:$2" in
    crate-test:0 | loom:0)
      if grep -Eq -- "^test ([A-Za-z0-9_]+::)*$4 \\.\\.\\. " "$3"; then return 1; fi
      echo "no test $4 ran"
      ;;
    scenario:0 | binary:2)
      line=$(tr -d '\000-\010\013-\037\177' <"$3" | LC_ALL=C awk '
        !found && /^WITHHELD:/ { print substr($0, 1, 160); found = 1 }
        END { exit !found }') || return 1
      echo "$line"
      ;;
    *) return 1 ;;
  esac
}

# nothing_judged <label> <reason>: the row's verdict on a run that judged
# nothing: red on Linux, the lane's host; elsewhere not run, and named.
nothing_judged() {
  if [ "$host" = Linux ]; then
    echo "   red: judged nothing on the lane's host: $1 ($2)"
    fail=1
  else
    echo "   NOT RUN on $host: $1 ($2)"
    not_run+=("$1")
  fi
}

# uring_unavailable <package[/features]> <log>: on a row whose features name
# `uring`, prints the message line of a panic that begins `io_uring` (the
# test could not build its ring: seccomp, an old kernel); non-zero when the
# row names no such feature or the log holds no such panic.
uring_unavailable() {
  case ",${1#*/}," in
    *,uring,*) [ "$1" != "${1%%/*}" ] || return 1 ;;
    *) return 1 ;;
  esac
  tr -d '\000-\010\013-\037\177' <"$2" | LC_ALL=C awk '
    !found && after_panic && /^io_uring/ { print substr($0, 1, 160); found = 1 }
    { after_panic = ($0 ~ /panicked at /) }
    END { exit !found }'
}

# plain_red <what> <log>: the row's verdict when its plain leg is not green.
plain_red() {
  echo "   red for another reason: the plain build does not pass $1 (a canary needs a green" \
    "control):"
  red_excerpt "$2"
  fail=1
}

# red_excerpt <log>: what a red leg's log says of its failure: each line holding
# `panicked at` and the lines of its message after it, up to a blank line, a
# `note:` or `stack backtrace:` line or a test's `---- ` header (at most 4
# panics of 8 lines), then the log's last 5 lines, libtest's summary; every line
# read as bytes with the control bytes dropped and cut at 160 bytes, so a log's
# line of any length or bytes prints bounded. The whole log is read, so no
# writer of the pipe is cut short.
red_excerpt() {
  tr -d '\000-\010\013-\037\177' <"$1" | LC_ALL=C awk '
    /panicked at / { taking = panics++ < 4 ? 8 : 0 }
    taking && !/panicked at / && (/^$/ || /^note: / || /^stack backtrace:/ || /^---- /) {
      taking = 0
    }
    taking { print substr($0, 1, 160); taking-- }
    { last[NR % 5] = substr($0, 1, 160) }
    END { for (line = NR > 5 ? NR - 4 : 1; line <= NR; line++) print last[line % 5] }'
}

# hung_red <plain|planted|preflight> <seconds> <whose> <log>: the row's verdict
# when a run passed its deadline (run_deadline ended its whole process group):
# red, on the plain leg a control that is not green, on the planted leg never a
# catch, whatever its log holds; <whose> names the deadline, `the row's`, the
# kind's (`the crate-test`) or `the build`.
hung_red() {
  case "$1" in
    plain)
      echo "   HUNG after $2 s ($3 deadline) on the plain build: its process group is ended," \
        "and a canary needs a green control:"
      ;;
    planted)
      echo "   HUNG after $2 s ($3 deadline) on the planted build: its process group is ended," \
        "and a hang is never a catch:"
      ;;
    preflight)
      echo "   HUNG after $2 s ($3 deadline) in the preflight: its process group is ended:"
      ;;
  esac
  red_excerpt "$4"
  fail=1
}

# ended_outside <log>: zero, the row red, when a signal no plant raises ended the
# planted run (run_status): by its status, or by cargo's line of a test's process
# (cargo itself exits 101). Such a run judged no oracle, whatever its log holds:
# the memory's killer (SIGKILL), a runner's bound (SIGTERM). A process's own abort
# or fault (own_signals) is judged by its log like any red.
readonly own_signals=" ILL TRAP ABRT BUS FPE SEGV "
ended_outside() {
  local number=0 name
  if [ "$run_status" -gt 128 ] && [ "$run_status" -le 192 ]; then
    number=$((run_status - 128))
  elif [ "$run_status" -eq 101 ]; then
    number=$(tr -d '\000-\010\013-\037\177' <"$1" | LC_ALL=C awk '
      /^  process didn.t .*successfully: .* \(signal: [0-9]+, SIG/ {
        sub(/.* \(signal: /, ""); last = $0 + 0
      }
      END { print last + 0 }')
  fi
  [ "$number" -gt 0 ] || return 1
  name=$(kill -l "$number" 2>/dev/null) || name=$number
  name=${name#SIG}
  case "$own_signals" in *" $name "*) return 1 ;; esac
  echo "   red: SIG$name ended the planted run, which no plant raises: its log is no verdict:"
  red_excerpt "$1"
  fail=1
}

# group_alive <process group>: prints the process ids and names of the group's
# processes that are not zombies, read from the process table (`ps`), comma
# separated, and is non-zero when none is; when the table cannot be read, a
# group `kill -0` reaches is alive, its processes unnamed.
group_alive() {
  local table
  table=$(ps -A -o pgid= -o pid= -o stat= -o comm= 2>/dev/null) || {
    kill -0 -- "-$1" 2>/dev/null || return 1
    echo "processes the table does not list"
    return 0
  }
  printf '%s\n' "$table" | LC_ALL=C awk -v g="$1" '$1 == g && $3 !~ /^Z/ {
      printf "%s%s %s", (live++ ? ", " : ""), $2, substr($4, 1, 32)
    }
    END { if (live) printf "\n"; exit !live }'
}

# wait_bounded <job> <seconds>: the lane waits for its job at most <seconds>. A
# watcher job reads the tick for <seconds>, then signals the lane (SIGUSR1,
# again each second until it is stopped), which ends the wait; the watcher is
# stopped once the wait ends. run_status is the job's exit status, and run_late
# is 1 when the seconds passed first: the job then still runs, or ended on the
# deadline's tick, and its status is not its own. The signal's trap is the
# lane's for its whole life, and run_late is read only once the watcher is gone,
# so a signal it sent before it was stopped is counted.
run_late=0 run_status=0 run_late_s='' run_late_whose=''
trap 'run_late=1' USR1
wait_bounded() {
  run_late=0 run_status=0
  {
    read -r -t "$2" -u 4 _ 4<>"$work/tick" || true
    while kill -USR1 "$$" 2>/dev/null; do read -r -t 1 -u 4 _ 4<>"$work/tick" || true; done
  } </dev/null >/dev/null 2>&1 3>&- &
  run_watch=$!
  wait "$1" || run_status=$?
  kill -KILL "$run_watch" 2>/dev/null || true
  wait "$run_watch" 2>/dev/null || true
  run_watch=''
}

# run_deadline <seconds> <whose> <log|-> <command…>: one run, bounded. The
# command, an executable the lane forks with no shell between (so its parent is
# the lane), runs as a job in a process group of its own, stdin and the pool's
# descriptor closed, its output the log, written whole, or the lane's own for
# `-`, and the lane waits for it at most <seconds> (wait_bounded). Past them the
# run's whole group ends (groups_end), and run_late is 1, with the seconds and
# <whose> deadline they were in run_late_s and run_late_whose. A run that ends
# in time and leaves a process of its group alive (a node it did not reap) has
# that process named and its group ended, so nothing it started outlives it:
# the run's verdict is still its own.
run_deadline() {
  local seconds=$1 whose=$2 out=$3 left
  shift 3
  set -m
  if [ "$out" = - ]; then
    "$@" </dev/null 3>&- &
  else
    "$@" </dev/null >"$out" 2>&1 3>&- &
  fi
  run_pid=$!
  set +m
  wait_bounded "$run_pid" "$seconds"
  if [ "$run_late" -eq 1 ]; then
    run_late_s=$seconds run_late_whose=$whose
    groups_end "a run past its deadline" "$run_pid"
  elif kill -0 -- "-$run_pid" 2>/dev/null && left=$(group_alive "$run_pid"); then
    echo "   left behind: the run ended with processes of its group alive ($left); the group" \
      "is ended"
    groups_end "a run's leftovers" "$run_pid"
  fi
  run_pid=''
}

# leg_run <seconds> <whose> <log> <command…> -- <test arguments…>: a test leg.
# Its build alone (`<command…> --no-run`, the command a build ahead runs), under
# the build deadline (kind_deadline_s build), then, built, its run (`<command…>
# -- <test arguments…>`) under <whose> deadline of <seconds>, each a bounded run
# (run_deadline) writing the log whole. A build that fails leaves its status in
# run_status and its output as the leg's log, judged as a compile error always
# was: red for another reason; a build past its deadline reads late, as a run.
leg_run() {
  local seconds=$1 whose=$2 out=$3
  local -a command
  shift 3
  command=()
  while [ "$#" -gt 0 ] && [ "$1" != -- ]; do
    command+=("$1")
    shift
  done
  run_deadline "$(kind_deadline_s build)" "the build" "$out" "${command[@]}" --no-run
  if [ "$run_late" -eq 1 ] || [ "$run_status" -ne 0 ]; then return 0; fi
  run_deadline "$seconds" "$whose" "$out" "${command[@]}" "$@"
}

# build_bounded <what> <command…>: a build the lane runs in its own output under
# the build deadline (run_deadline); non-zero when it failed or passed the
# deadline, which it names: the caller reads either as the build failed.
build_bounded() {
  local what=$1
  shift
  run_deadline "$(kind_deadline_s build)" "the build" - "$@"
  if [ "$run_late" -eq 1 ]; then
    echo "   HUNG after $run_late_s s (the build deadline) building $what: its process group" \
      "is ended"
    return 1
  fi
  [ "$run_status" -eq 0 ]
}

# now_ds: the clock in tenths of a second, for the times the log prints:
# bash 5's EPOCHREALTIME where it is set, else whole seconds (bash 3.2).
now_ds() {
  local t=${EPOCHREALTIME:-}
  t=${t/,/.}
  if [ -n "$t" ]; then
    echo $((${t%.*} * 10 + 10#${t#*.} / 100000))
  else
    echo $((SECONDS * 10))
  fi
}

# tenths <ds>: tenths of a second as seconds, `<s>.<d>`.
tenths() {
  local ds=$1
  if [ "$ds" -lt 0 ]; then ds=0; fi
  echo "$((ds / 10)).$((ds % 10))"
}

# crate_target_args <package[/features]> <lib|bin|test:NAME>: a crate-test row's
# target and features, in target_args: one list for its plain control, its
# planted leg and its cfg's build ahead, so the control runs the test the
# planted build is judged by and the leg finds its units built.
crate_target_args() {
  local package=${1%%/*}
  case "$2" in
    lib) target_args=(--lib) ;;
    bin) target_args=(--bin "$package") ;;
    *) target_args=(--test "${2#test:}") ;;
  esac
  if [ "$package" = inf-sim ]; then target_args+=(--features dst); fi
  if [ "$1" != "$package" ]; then target_args+=(--features "${1#*/}"); fi
}

# The planted builds, each command in one place: a row's planted leg runs it,
# and its cfg's build ahead runs the same, a test's built alone (`--no-run`),
# as the leg's own build is before its run names the test (`-- <test>`).
# planted_sim <cfg>: sets `leg` to the planted simulator's build command.
planted_sim() {
  leg=(env "RUSTFLAGS=--cfg $1" "$CARGO" build --release -p inf-sim --features dst --bin inf-sim
    --target-dir "$TARGET_ROOT/canary-$1")
}
# planted_crate_test <cfg> <package>: sets `leg` to the planted test command of
# the crate's target in target_args (crate_target_args), an executable (`env`)
# and its arguments, so a run of it is the lane's own child (run_deadline).
planted_crate_test() {
  leg=(env "RUSTFLAGS=--cfg $1" "$CARGO" test -p "$2" "${target_args[@]}"
    --target-dir "$TARGET_ROOT/canary-$1")
}
# planted_loom <cfg> <package>: sets `leg` to the planted Loom models' command,
# as planted_crate_test does.
planted_loom() {
  leg=(env "RUSTFLAGS=--cfg loom --cfg $1" LOOM_MAX_PREEMPTIONS=3 "$CARGO" test -p "$2" --release
    --lib --target-dir "$TARGET_ROOT/canary-$1")
}

# crate_test <label> <cfg> <package[/features]> <lib|bin|test:NAME> <test name>
# <witness, or empty>: each leg under the row's deadline (row_deadline_s).
crate_test() {
  local label=$1 cfg=$2 spec=$3 target=$4 name=$5 witness=$6 package=${3%%/*} target_args
  local status reason printed
  local -a leg
  crate_target_args "$spec" "$target"
  local verdict="^test ([A-Za-z0-9_]+::)*${name} \\.\\.\\. "
  echo "== canary $label: $spec $target on the plain build must stay green"
  leg_run "$row_deadline_s" "$row_deadline_from" "$control" "$CARGO" test -p "$package" \
    "${target_args[@]}" --target-dir "$TARGET_ROOT" -- "$name" --show-output
  status=$run_status
  if [ "$run_late" -eq 1 ]; then
    hung_red plain "$run_late_s" "$run_late_whose" "$control"
    return
  fi
  if reason=$(judged_nothing crate-test "$status" "$control" "$name"); then
    nothing_judged "$label" "$reason"
    return
  fi
  if [ "$status" -ne 0 ] && printed=$(uring_unavailable "$spec" "$control"); then
    echo "   red: io_uring unavailable on this host ($printed)"
    fail=1
    return
  fi
  if [ "$status" -ne 0 ] || ! grep -Eq -- "${verdict}ok" "$control"; then
    plain_red "'$name'" "$control"
    return
  fi
  if [ -n "$witness" ] && printed=$(control_names "$witness" "$control"); then
    refuse_printed witness "$witness"
    return
  fi
  controls_green=$((controls_green + 1))
  if [ "$controls_only" -eq 1 ]; then return; fi
  echo "== canary $label: $spec $target on the planted build must go red"
  planted_crate_test "$cfg" "$package"
  leg_run "$row_deadline_s" "$row_deadline_from" "$log" "${leg[@]}" -- "$name"
  status=$run_status
  if [ "$run_late" -eq 1 ]; then
    hung_red planted "$run_late_s" "$run_late_whose" "$log"
  elif ended_outside "$log"; then
    :
  elif reason=$(judged_nothing crate-test "$status" "$log" "$name"); then
    nothing_judged "$label" "$reason"
  elif [ "$status" -eq 0 ]; then
    echo "   NOT CAUGHT: the planted build ran green (the oracle has no teeth)"
    fail=1
  elif printed=$(uring_unavailable "$spec" "$log"); then
    echo "   red: io_uring unavailable on this host ($printed)"
    fail=1
  elif ! grep -Eq -- "${verdict}FAILED" "$log"; then
    echo "   red for another reason (expected 'test $name ... FAILED'):"
    red_excerpt "$log"
    fail=1
  elif grep -Fq -- "VACUOUS" "$log"; then
    echo "   red for another reason (the test's engagement check, not its oracle):"
    grep -F -m1 -- "VACUOUS" "$log" | cut -c1-160
    fail=1
  elif [ -n "$witness" ] && ! grep -Fq -- "$witness" "$log"; then
    echo "   red for another reason (expected the oracle's assertion '$witness'):"
    red_excerpt "$log"
    fail=1
  elif [ -n "$witness" ]; then
    echo "   caught: $(grep -F -m1 -- "$witness" "$log" | cut -c1-160)"
    caught=$((caught + 1))
  else
    echo "   caught: $(grep -E -m1 -- "${verdict}FAILED" "$log")"
    caught=$((caught + 1))
  fi
}

# clippy_row <label> <cfg> <package[/features]> <path>: the package's library
# under clippy, plain then planted, each leg one run under the row's deadline
# (clippy builds as it lints: no build alone first, which `--no-run` would
# be): the plain build passes and names no await held of <path>, the planted
# one names it (ADR-0241 I2).
clippy_row() {
  local label=$1 cfg=$2 spec=$3 path=$4 package=${3%%/*} status printed
  local witness="holding a disallowed type across an await point \`$path\`"
  local -a leg features=()
  if [ "$spec" != "$package" ]; then features=(--features "${spec#*/}"); fi
  echo "== canary $label: $spec's library under clippy on the plain build must name no $path"
  run_deadline "$row_deadline_s" "$row_deadline_from" "$control" "$CARGO" clippy -p "$package" \
    --lib ${features[@]+"${features[@]}"} --target-dir "$TARGET_ROOT"
  status=$run_status
  if [ "$run_late" -eq 1 ]; then
    hung_red plain "$run_late_s" "$run_late_whose" "$control"
    return
  fi
  if [ "$status" -ne 0 ]; then
    plain_red "clippy" "$control"
    return
  fi
  if printed=$(control_names "$witness" "$control"); then
    refuse_printed witness "$witness"
    return
  fi
  controls_green=$((controls_green + 1))
  if [ "$controls_only" -eq 1 ]; then return; fi
  echo "== canary $label: $spec's library under clippy on the planted build must name $path"
  leg=(env "RUSTFLAGS=--cfg $cfg" "$CARGO" clippy -p "$package" --lib
    ${features[@]+"${features[@]}"} --target-dir "$TARGET_ROOT/canary-$cfg")
  run_deadline "$row_deadline_s" "$row_deadline_from" "$log" "${leg[@]}"
  if [ "$run_late" -eq 1 ]; then
    hung_red planted "$run_late_s" "$run_late_whose" "$log"
  elif ended_outside "$log"; then
    :
  elif grep -Fq -- "$witness" "$log"; then
    echo "   caught: $(grep -F -m1 -- "$witness" "$log" | cut -c1-160)"
    caught=$((caught + 1))
  else
    echo "   NOT CAUGHT: the planted build names no await held of $path (an entry that"
    echo "   resolves to nothing, or a plant that holds nothing across its await):"
    red_excerpt "$log"
    fail=1
  fi
}

# loom_test <label> <cfg> <package> <test name> <witness>: the model under
# `--cfg loom`, planted and plain, each in its own target dir (RUSTFLAGS
# differ), each leg under the row's deadline (row_deadline_s).
loom_test() {
  local label=$1 cfg=$2 package=$3 name=$4 witness=$5 status reason printed
  local -a leg
  local verdict="^test ([A-Za-z0-9_]+::)*${name} \\.\\.\\. "
  echo "== canary $label: $package on the plain loom build must stay green"
  leg_run "$row_deadline_s" "$row_deadline_from" "$control" env "RUSTFLAGS=--cfg loom" \
    LOOM_MAX_PREEMPTIONS=3 \
    "$CARGO" test -p "$package" --release --lib --target-dir "$TARGET_ROOT/loom" -- "$name" \
    --show-output
  status=$run_status
  if [ "$run_late" -eq 1 ]; then
    hung_red plain "$run_late_s" "$run_late_whose" "$control"
    return
  fi
  if reason=$(judged_nothing loom "$status" "$control" "$name"); then
    nothing_judged "$label" "$reason"
    return
  fi
  if [ "$status" -ne 0 ] || ! grep -Eq -- "${verdict}ok" "$control"; then
    plain_red "the loom model '$name'" "$control"
    return
  fi
  if printed=$(control_names "$witness" "$control"); then
    refuse_printed witness "$witness"
    return
  fi
  controls_green=$((controls_green + 1))
  if [ "$controls_only" -eq 1 ]; then return; fi
  echo "== canary $label: $package on the planted loom build must go red"
  planted_loom "$cfg" "$package"
  leg_run "$row_deadline_s" "$row_deadline_from" "$log" "${leg[@]}" -- "$name"
  status=$run_status
  if [ "$run_late" -eq 1 ]; then
    hung_red planted "$run_late_s" "$run_late_whose" "$log"
  elif ended_outside "$log"; then
    :
  elif reason=$(judged_nothing loom "$status" "$log" "$name"); then
    nothing_judged "$label" "$reason"
  elif [ "$status" -eq 0 ]; then
    echo "   NOT CAUGHT: the planted build ran green (the model has no teeth)"
    fail=1
  elif ! grep -Eq -- "${verdict}FAILED" "$log"; then
    echo "   red for another reason (expected 'test $name ... FAILED'):"
    red_excerpt "$log"
    fail=1
  elif ! grep -Fq -- "$witness" "$log"; then
    echo "   red for another reason (expected the model's assertion '$witness'):"
    red_excerpt "$log"
    fail=1
  else
    echo "   caught: $(grep -F -m1 -- "$witness" "$log" | cut -c1-160)"
    caught=$((caught + 1))
  fi
}

# token_catches <token> <log>: the log's lines naming a scenario row's
# expected violation substring, read as bytes with the control bytes dropped
# (a violation line may quote a key's raw bytes), less every engagement
# clause the token does not name. A line carrying `VACUOUS` is kept only
# where the token stands whole (no name character before it) and is closed
# by `:` or ` —`, the clause's name; wherever else it stands — before the
# word, as a leg's name, in the clause's text — the line is an engagement
# clause, not the oracle. Non-zero when no line is left.
token_catches() {
  tr -d '\000-\010\013-\037\177' <"$2" | TOKEN=$1 LC_ALL=C awk '
    function names_clause(line, token,    from, at, pos, before, after) {
      from = 1
      while (from <= length(line) && (at = index(substr(line, from), token)) > 0) {
        pos = from + at - 1
        before = pos > 1 ? substr(line, pos - 1, 1) : " "
        after = substr(line, pos + length(token))
        if (before !~ /[A-Za-z0-9_-]/ && (substr(after, 1, 1) == ":" || index(after, " —") == 1))
          return 1
        from = pos + 1
      }
      return 0
    }
    index($0, ENVIRON["TOKEN"]) == 0 { next }
    index($0, "VACUOUS") == 0 || names_clause($0, ENVIRON["TOKEN"]) { print; kept = 1 }
    END { exit !kept }'
}

# The plain simulator: 0 not built yet, 1 built, 2 its build failed (every
# scenario row then reads that red, and no planted simulator is built).
sim_built=0
# A plain leg is the scenario, its flags and the seed, not the plant: rows
# that share one share its run and its log (three rows run m4-recovery
# --replay-above-window at the lane seed, about 34 s each), and the run's
# deadline is its first row's. A leg's log is `leg-<index>.log`, its index its
# place in `control_legs`, matched whole; `control_state` holds the leg's
# verdict at the same index: `green`, `red`, `nothing` with the reason after a
# space, or `hung` with the deadline's seconds and whose it was.
control_legs=()
control_state=()

# scenario_row <label> <cfg> <scenario> <expected> [flags…]: each run under
# the row's deadline (row_deadline_s).
scenario_row() {
  local label=$1 cfg=$2 name=$3 expect=$4 leg index j status reason printed catches planted
  local hung
  local -a flags
  flags=("${@:5}")
  if [ "$sim_built" -eq 0 ]; then
    sim_built=1
    build_bounded "the plain inf-sim" \
      "$CARGO" build --release -p inf-sim --features dst --bin inf-sim --target-dir "$TARGET_ROOT" \
      || sim_built=2
  fi
  if [ "$sim_built" -eq 2 ]; then
    echo "== canary $label: the plain inf-sim build"
    echo "   red for another reason (the plain build failed; its output is above)"
    fail=1
    return
  fi
  leg="$name ${flags[*]:-}" index=-1
  for j in ${control_legs[@]+"${!control_legs[@]}"}; do
    if [ "${control_legs[$j]}" = "$leg" ]; then index=$j; break; fi
  done
  if [ "$index" -ge 0 ]; then
    echo "== canary $label: on the plain build: ${control_state[$index]%% *} above, not run again"
  else
    echo "== canary $label: on the plain build must stay green"
    index=${#control_legs[@]}
    control_legs+=("$leg")
    run_deadline "$row_deadline_s" "$row_deadline_from" "$work/leg-$index.log" \
      "$sim_target/release/inf-sim" --scenario "$name" --seed "$seed" ${flags[@]+"${flags[@]}"}
    status=$run_status
    if [ "$run_late" -eq 1 ]; then
      control_state+=("hung $run_late_s $run_late_whose")
    elif reason=$(judged_nothing scenario "$status" "$work/leg-$index.log"); then
      control_state+=("nothing $reason")
    elif [ "$status" -ne 0 ]; then
      control_state+=(red)
    else
      control_state+=(green)
    fi
  fi
  case "${control_state[$index]}" in
    nothing\ *)
      nothing_judged "$label" "${control_state[$index]#nothing }"
      return
      ;;
    hung\ *)
      hung=${control_state[$index]#hung }
      hung_red plain "${hung%% *}" "${hung#* }" "$work/leg-$index.log"
      return
      ;;
    red)
      plain_red "'${leg% }'" "$work/leg-$index.log"
      return
      ;;
    green) ;;
    *)
      echo "   red: the plain leg's state '${control_state[$index]}' is none the lane writes"
      fail=1
      return
      ;;
  esac
  if printed=$(control_names "$expect" "$work/leg-$index.log"); then
    refuse_printed substring "$expect"
    return
  fi
  controls_green=$((controls_green + 1))
  if [ "$controls_only" -eq 1 ]; then return; fi
  echo "== canary $label: building inf-sim with --cfg $cfg into $TARGET_ROOT/canary-$cfg"
  planted_sim "$cfg"
  if ! build_bounded "the planted inf-sim" "${leg[@]}"; then
    echo "   red for another reason (the planted build failed; its output is above)"
    fail=1
    return
  fi
  planted="$sim_target/canary-$cfg/release/inf-sim"
  echo "== canary $label: lane seed $seed on the planted build must go red"
  run_deadline "$row_deadline_s" "$row_deadline_from" "$log" "$planted" --scenario "$name" \
    --seed "$seed" ${flags[@]+"${flags[@]}"}
  status=$run_status
  if [ "$run_late" -eq 1 ]; then
    hung_red planted "$run_late_s" "$run_late_whose" "$log"
  elif ended_outside "$log"; then
    :
  elif reason=$(judged_nothing scenario "$status" "$log"); then
    nothing_judged "$label" "$reason"
  elif [ "$status" -eq 0 ]; then
    echo "   NOT CAUGHT: the planted build ran green (the oracle has no teeth)"
    fail=1
  elif ! grep -q -- "$expect" "$log"; then
    echo "   red for another reason (expected a violation mentioning '$expect'):"
    red_excerpt "$log"
    fail=1
  elif ! catches=$(token_catches "$expect" "$log"); then
    # Each line naming the token is an engagement clause it does not name:
    # the run missed a regime, and the oracle judged nothing.
    echo "   red for another reason (the leg's engagement clause, not its oracle):"
    grep -a -m1 -- "$expect" "$log" | tr -d '\000-\010\013-\037\177' | cut -c1-160
    fail=1
  else
    echo "   caught: $(cut -c1-160 <<<"${catches%%$'\n'*}")"
    caught=$((caught + 1))
  fi
}

# The binary rows' shared builds, each once a lane, beside the plain node:
# 0 not built yet, 1 built, 2 its build failed (every binary row then reads
# that red, and no node is built for it). `inf-bench` is the named stub's
# in a fixture and is not built then.
bench_built=0 node_built=0
bench=${INF_CANARY_BENCH:-$sim_target/canary-plain/release/inf-bench}
plain_node=$sim_target/canary-plain/release/infinityd
# Each instrument's preflight, once a lane, under the binary kind's deadline
# (kind_deadline_s): its name in `preflight_names` and, at the same index, its
# verdict in `preflight_state`, `ok`, `red` or `nothing` with the reason after
# a space, or `hung` with the deadline's seconds; its log
# `preflight-<index>.log`.
preflight_names=()
preflight_state=()

# binary_preflights: before the first row, `inf-bench` built once (when no
# stub is named) and each binary row's instrument preflighted once, so a
# host outside an instrument's scope builds no node at all.
binary_preflights() {
  local row name j index status reason seconds
  local -a parts
  for row in "${rows[@]}"; do
    # shellcheck disable=SC2206
    parts=($row)
    [ "${parts[1]}" = binary ] || continue
    name=${parts[2]%%/*} index=-1
    for j in ${preflight_names[@]+"${!preflight_names[@]}"}; do
      if [ "${preflight_names[$j]}" = "$name" ]; then index=$j; break; fi
    done
    [ "$index" -lt 0 ] || continue
    if [ "$bench_built" -eq 0 ]; then
      bench_built=1
      if [ -z "${INF_CANARY_BENCH:-}" ]; then
        echo "== binary rows: building inf-bench into $TARGET_ROOT/canary-plain"
        build_bounded "inf-bench" env RUSTFLAGS= "$CARGO" build --release -p inf-bench \
          --target-dir "$TARGET_ROOT/canary-plain" || bench_built=2
      fi
    fi
    index=${#preflight_names[@]}
    preflight_names+=("$name")
    if [ "$bench_built" -eq 2 ]; then preflight_state+=(unbuilt); continue; fi
    echo "== binary rows: $name --preflight"
    seconds=$(kind_deadline_s binary)
    run_deadline "$seconds" "the binary" "$work/preflight-$index.log" "$bench" "$name" --preflight
    status=$run_status
    tr -d '\000-\010\013-\037\177' <"$work/preflight-$index.log" \
      | LC_ALL=C awk 'NR <= 3 { print "   " substr($0, 1, 160) }'
    if [ "$run_late" -eq 1 ]; then
      preflight_state+=("hung $seconds")
    elif reason=$(judged_nothing binary "$status" "$work/preflight-$index.log"); then
      preflight_state+=("nothing $reason")
    elif [ "$status" -eq 0 ]; then
      preflight_state+=(ok)
    else
      preflight_state+=("red $status")
    fi
  done
}

# token_line <token> <log>: the first line that begins `<token>:`, read as
# bytes with the control bytes dropped, 160 of them; non-zero when none. A
# token inside another line (an error quoting it) is no verdict.
token_line() {
  tr -d '\000-\010\013-\037\177' <"$2" | TOKEN="$1:" LC_ALL=C awk '
    !found && index($0, ENVIRON["TOKEN"]) == 1 { print substr($0, 1, 160); found = 1 }
    END { exit !found }'
}

# storm_arms <log>: a scan-storm run's lines about its two arms, `scan-storm: base …` and
# `scan-storm: candidate …` (each arm's leg line, which ends in its box, and its VACUOUS and
# INVALID reasons), indented, read as bytes with the control bytes dropped, 2,000 of each:
# the run's log goes with the work directory, and a reader of the lane's output judges the
# box each arm ran beside. Zero when each arm's leg line is there once with its box, and
# whole.
storm_arms() {
  tr -d '\000-\010\013-\037\177' <"$1" | LC_ALL=C awk '
    /^scan-storm: (base|candidate) / {
      print "   " substr($0, 1, 2000)
      if (length($0) <= 2000 && $0 ~ /^scan-storm: [a-z]+ leg [a-z]+: .*; box load .*, foreign /) {
        seen[$2]++
      }
    }
    END { exit !(seen["base"] == 1 && seen["candidate"] == 1) }'
}

# binary_control <label> [flags…]: a fork-cost row's control, zero when the
# plain node, read as the candidate, reads LIVE under the row's own command;
# else the row is red, named, and fail set.
binary_control() {
  local label=$1 status line
  shift
  echo "== canary $label: its control, the plain node, must read LIVE"
  run_deadline "$row_deadline_s" "$row_deadline_from" "$log" "$bench" fork-cost \
    --base "$plain_node" --candidate "$plain_node" "$@"
  status=$run_status
  if [ "$run_late" -eq 1 ]; then
    hung_red plain "$run_late_s" "$run_late_whose" "$log"
    return 1
  fi
  if [ "$status" -eq 0 ] && line=$(token_line FORK-COST-LIVE "$log"); then
    echo "   control live: $line"
    return 0
  fi
  echo "   red: the control did not read LIVE (exit $status), so a VACUOUS plant proves nothing:"
  red_excerpt "$log"
  fail=1
  return 1
}

# binary_row <label> <cfg> <instrument[/features]> <token> [flags…]: the
# instrument's run under the row's deadline (row_deadline_s), its node builds
# unbounded; the planted node built with the features, after a fork-cost
# row's control (binary_control) read LIVE. A scan-storm row prints its two
# arms' lines before its verdict (storm_arms), and is caught only with both.
binary_row() {
  local label=$1 cfg=$2 name=${3%%/*} token=$4 index=-1 j state status reason line built_at ran_at
  local arms=1
  local -a flags features
  flags=("${@:5}")
  features=()
  case "$3" in */*) features=(--features "${3#*/}") ;; esac
  if [ "$controls_only" -eq 1 ]; then
    echo "== canary $label: its control is the plain node inside its planted run: not run here"
    return
  fi
  for j in ${preflight_names[@]+"${!preflight_names[@]}"}; do
    if [ "${preflight_names[$j]}" = "$name" ]; then index=$j; break; fi
  done
  state=unbuilt
  if [ "$index" -ge 0 ]; then state=${preflight_state[$index]}; fi
  case "$state" in
    unbuilt)
      echo "== canary $label: the inf-bench build"
      echo "   red for another reason (the inf-bench build failed; its output is above)"
      fail=1
      return
      ;;
    nothing\ *)
      nothing_judged "$label" "${state#nothing }"
      return
      ;;
    red\ *)
      echo "== canary $label: $name --preflight"
      echo "   red for another reason (the preflight exited ${state#red }):"
      red_excerpt "$work/preflight-$index.log"
      fail=1
      return
      ;;
    hung\ *)
      echo "== canary $label: $name --preflight"
      hung_red preflight "${state#hung }" "the binary" "$work/preflight-$index.log"
      return
      ;;
    ok) ;;
    *)
      echo "== canary $label: $name --preflight"
      echo "   red: the preflight's state '$state' is none the lane writes"
      fail=1
      return
      ;;
  esac
  if [ "$node_built" -eq 0 ]; then
    node_built=1
    echo "== binary rows: building the plain infinityd into $TARGET_ROOT/canary-plain"
    build_bounded "the plain infinityd" env RUSTFLAGS= "$CARGO" build --release -p infinityd \
      --target-dir "$TARGET_ROOT/canary-plain" || node_built=2
  fi
  if [ "$node_built" -eq 2 ]; then
    echo "== canary $label: the plain infinityd build"
    echo "   red for another reason (the plain build failed; its output is above)"
    fail=1
    return
  fi
  if [ "$name" = fork-cost ] && ! binary_control "$label" "${flags[@]}"; then
    return
  fi
  echo "== canary $label: building infinityd with --cfg $cfg into $TARGET_ROOT/canary-$cfg"
  built_at=$SECONDS
  if ! build_bounded "the planted infinityd" env "RUSTFLAGS=--cfg $cfg" "$CARGO" build --release \
      -p infinityd ${features[@]+"${features[@]}"} --target-dir "$TARGET_ROOT/canary-$cfg"; then
    echo "   red for another reason (the planted build failed; its output is above)"
    fail=1
    return
  fi
  echo "== canary $label: the planted node against the plain one must read $token"
  ran_at=$SECONDS
  run_deadline "$row_deadline_s" "$row_deadline_from" "$log" "$bench" "$name" \
    --base "$plain_node" --candidate "$sim_target/canary-$cfg/release/infinityd" "${flags[@]}"
  status=$run_status
  if [ "$name" = scan-storm ]; then storm_arms "$log" || arms=0; fi
  if [ "$run_late" -eq 1 ]; then
    hung_red planted "$run_late_s" "$run_late_whose" "$log"
  elif reason=$(judged_nothing binary "$status" "$log"); then
    nothing_judged "$label" "$reason"
  elif [ "$status" -eq 0 ]; then
    echo "   NOT CAUGHT: the instrument read the planted node within (the plant has no teeth):"
    tail -3 "$log"
    fail=1
  elif [ "$status" -eq 1 ] && [ "$arms" -eq 0 ] && line=$(token_line "$token" "$log"); then
    echo "   red for another reason (not one leg line with its box for each arm): $line"
    fail=1
  elif [ "$status" -eq 1 ] && line=$(token_line "$token" "$log"); then
    echo "   caught: $line ($((ran_at - built_at)) s + $((SECONDS - ran_at)) s)"
    caught=$((caught + 1))
  elif [ "$status" -eq 2 ]; then
    line=$(tr -d '\000-\010\013-\037\177' <"$log" | LC_ALL=C awk '
      !found && /^NO VERDICT:/ { print substr($0, 1, 160); found = 1 }
      END { if (!found) print "no NO VERDICT line" }')
    echo "   red for another reason (the instrument gave no verdict): $line"
    fail=1
  else
    echo "   red for another reason (exit $status, expected 1 and a line beginning '$token:'):"
    red_excerpt "$log"
    fail=1
  fi
}

# A planted cfg's build serves its own rows alone: its RUSTFLAGS give every
# unit a hash of its own, so no other cfg reuses an artifact, and kept, the
# builds outgrow the disk (over 100 GB for the whole table). So each cfg
# builds in `canary-<cfg>` under the root, whatever its rows' kinds; its rows
# run together, cfgs in the order of their first rows and a cfg's rows in
# the table's, each judged as its own; and the directory goes once the last
# of them is judged, caught or red: at most K planted cfgs' builds at once
# (one at K = 1), whatever the table's order. The removal is the root's own,
# target_root_remove: a directory directly below this checkout's root that
# holds no work tree and no other root, the walk of ADR-0204 D2.
seen_cfgs=" "
cfg_order=() grouped=()
for row in "${rows[@]}"; do
  case "$seen_cfgs" in
    *" ${row%% *} "*) ;;
    *)
      cfg_order+=("${row%% *}")
      seen_cfgs="$seen_cfgs${row%% *} "
      ;;
  esac
done
for row_cfg in "${cfg_order[@]}"; do
  for row in "${rows[@]}"; do
    if [ "${row%% *}" = "$row_cfg" ]; then grouped+=("$row"); fi
  done
done
rows=("${grouped[@]}")
# The tests the nextest config runs alone, read at K > 1, where they schedule,
# from the config's own gate (`check-nextest-config.sh --print-alone`), which
# parses `.config/nextest.toml` as TOML and holds the one copy of the filter
# forms: each override with `threads-required = "num-test-threads"` gives its
# filter's binary (`<package>` a library's tests, `<package>::<target>` an
# integration test's, `*<package>` every binary of the package, from
# `package(<package>)`) in alone_binary and its test (empty for every test)
# in alone_test, at one index. A missing or unreadable config, or a run-alone
# filter in none of the forms, is the gate's scope error and the lane's.
alone_binary=() alone_test=()
if [ "$builds" -gt 1 ]; then
  alone_rows=$(env -u INF_CHECK_ROOT scripts/check-nextest-config.sh --print-alone 2>&1) || {
    echo "sim-canaries: SCOPE ERROR — at INF_CANARY_BUILDS $builds the tests the nextest config" \
      "runs alone schedule the lane, and its gate cannot name them:"
    printf '%s\n' "$alone_rows" | sed -n '1,5p'
    exit 1
  }
  while IFS='|' read -r alone_id alone_package alone_name; do
    [ -n "$alone_id$alone_package" ] || continue
    if [ -n "$alone_package" ]; then
      alone_binary+=("*$alone_package")
    else
      alone_binary+=("$alone_id")
    fi
    alone_test+=("$alone_name")
  done <<<"$alone_rows"
fi

# runs_alone <row words…>: zero when the row is a crate-test or Loom row whose
# test the nextest config runs alone: its binary (a Loom model's is its
# package's library tests) and its test name, which a filter's
# `test(=<path>)` names whole or as the path's last segment.
runs_alone() {
  local package binary name j
  case "$2" in
    crate-test)
      package=${3%%/*} name=$5 binary=$package
      case "$4" in test:*) binary="$package::${4#test:}" ;; esac
      ;;
    loom) package=$3 name=$4 binary=$package ;;
    *) return 1 ;;
  esac
  for j in ${alone_binary[@]+"${!alone_binary[@]}"}; do
    case "${alone_binary[$j]}" in "$binary" | "*$package") ;; *) continue ;; esac
    case "${alone_test[$j]}" in "" | "$name" | *"::$name") return 0 ;; esac
  done
  return 1
}

# cfg_kinds, at a cfg's index in cfg_order: what its build ahead may build,
# ` tests` when it holds a crate-test or Loom row and ` sim` a scenario row;
# or why the cfg runs alone, which none builds ahead: ` binary` when it holds
# a binary row, else ` alone` when a test row's test runs alone. One pass, as
# a cfg's rows stand together.
cfg_kinds=() kinds= row_cfg=
for row in "${rows[@]}"; do
  # shellcheck disable=SC2206
  parts=($row)
  if [ "${parts[0]}" != "$row_cfg" ]; then
    [ -z "$row_cfg" ] || cfg_kinds+=("$kinds")
    row_cfg=${parts[0]} kinds=
  fi
  case "$kinds:${parts[1]}" in
    " binary":* | *:binary) kinds=" binary" ;;
    " alone":* | " clippy":*) ;;
    *:clippy) kinds=" clippy" ;;
    *:crate-test | *:loom)
      if runs_alone "${parts[@]}"; then
        kinds=" alone"
      else
        case "$kinds" in *tests*) ;; *) kinds="$kinds tests" ;; esac
      fi
      ;;
    *) case "$kinds" in *sim*) ;; *) kinds="$kinds sim" ;; esac ;;
  esac
done
[ -z "$row_cfg" ] || cfg_kinds+=("$kinds")

# ahead_build <cfg>: the body of a cfg's build ahead, a background job: the
# planted builds its rows' legs run, one after another and each once, in the
# table's order, with stdin closed; a binary row's never, and a scenario
# row's only once the plain simulator is built (as the job was started). The
# job's seconds go to `ahead-<cfg>.ds`; it exits with its first failed
# build's status, after every build ran.
ahead_build() {
  local cfg=$1 row key made=" " status=0 built began package target_args
  local -a parts leg
  began=$(now_ds)
  for row in "${rows[@]}"; do
    [ "${row%% *}" = "$cfg" ] || continue
    # shellcheck disable=SC2206
    parts=($row)
    package=${parts[2]%%/*}
    case "${parts[1]}" in
      crate-test) key="test:${parts[2]}:${parts[3]}" ;;
      loom) key="loom:$package" ;;
      binary | clippy) continue ;;
      *)
        [ "$sim_built" -eq 1 ] || continue
        key=sim
        ;;
    esac
    case "$made" in *" $key "*) continue ;; esac
    made="$made$key "
    built=0
    case "$key" in
      test:*)
        crate_target_args "${parts[2]}" "${parts[3]}"
        planted_crate_test "$cfg" "$package"
        3>&- "${leg[@]}" --no-run
        ;;
      loom:*)
        planted_loom "$cfg" "$package"
        3>&- "${leg[@]}" --no-run
        ;;
      sim)
        planted_sim "$cfg"
        3>&- "${leg[@]}"
        ;;
    esac </dev/null >>"$work/ahead-$cfg.log" 2>&1 || built=$?
    if [ "$status" -eq 0 ]; then status=$built; fi
  done
  echo $(($(now_ds) - began)) >"$work/ahead-$cfg.ds"
  return "$status"
}

# ahead_start <index>: the build ahead of the cfg at that index of cfg_order,
# a job in a process group of its own, so jobs_stop ends its compilers too.
ahead_start() {
  ahead_began[$1]=$(now_ds)
  set -m
  ahead_build "${cfg_order[$1]}" </dev/null >/dev/null 2>&1 &
  ahead_pid[$1]=$!
  set +m
}

# ahead_fill <index>: the builds ahead of the K - 1 cfgs after the one at
# <index>, each not yet started and with a build to make now: a test or Loom
# row's, or a scenario row's once the plain simulator is built. A cfg left
# out is taken up by a later fill while it is in the window.
ahead_fill() {
  local j=$(($1 + 1))
  while [ "$j" -lt $(($1 + builds)) ] && [ "$j" -lt "${#cfg_order[@]}" ]; do
    if [ -z "${ahead_pid[$j]:-}" ]; then
      case "${cfg_kinds[$j]}:$sim_built" in
        *tests*:* | *sim*:1) ahead_start "$j" ;;
      esac
    fi
    j=$((j + 1))
  done
}

# ahead_reap <index>: the cfg's build ahead, if started, waited for once, at
# most until the build deadline (kind_deadline_s build) from its start passes:
# then its whole group ends and its status is `hung`. Its status and the wait
# kept.
ahead_reap() {
  local status began left_s
  [ -n "${ahead_pid[$1]:-}" ] && [ -z "${ahead_status[$1]:-}" ] || return 0
  began=$(now_ds)
  left_s=$(($(kind_deadline_s build) - (began - ahead_began[$1]) / 10))
  if [ "$left_s" -lt 1 ]; then left_s=1; fi
  wait_bounded "${ahead_pid[$1]}" "$left_s"
  status=$run_status
  if [ "$run_late" -eq 1 ]; then
    groups_end "a build ahead past its deadline" "${ahead_pid[$1]}"
    status=hung
  fi
  ahead_status[$1]=$status
  ahead_waited[$1]=$(($(now_ds) - began))
}

# ahead_drain: every build ahead started, waited for.
ahead_drain() {
  local j
  for j in ${ahead_pid[@]+"${!ahead_pid[@]}"}; do ahead_reap "$j"; done
}

# ahead_join <index>: before the cfg's first row, its build ahead waited for
# and named: its seconds and the wait, or its failure and its log's last lines.
ahead_join() {
  local cfg=${cfg_order[$1]} built
  [ -n "${ahead_pid[$1]:-}" ] || return 0
  ahead_reap "$1"
  built=$(cat "$work/ahead-$cfg.ds" 2>/dev/null || echo 0)
  case "${ahead_status[$1]}" in
    0)
      echo "== canary $cfg: built ahead in $(tenths "$built") s, $(tenths "${ahead_waited[$1]}")" \
        "s waited for"
      ;;
    hung)
      echo "== canary $cfg: its build ahead passed the build deadline ($(kind_deadline_s build) s" \
        "from its start) and is ended; each row's leg builds again, in order:"
      red_excerpt "$work/ahead-$cfg.log"
      ;;
    *)
      echo "== canary $cfg: its build ahead failed (exit ${ahead_status[$1]} after" \
        "$(tenths "$built") s); each row's leg builds again, in order:"
      tail -5 "$work/ahead-$cfg.log"
      ;;
  esac
}

# remove_planted <cfg>: the cfg's planted directory, through the root's own
# removal (row_ok spelled the cfg); refused or failed, it is red.
remove_planted() {
  local dir=$TARGET_ROOT/canary-$1 removed
  if [ ! -e "$dir" ] && [ ! -L "$dir" ]; then return 0; fi
  if removed=$(target_root_remove "$dir" 2>&1); then
    echo "== canary $1: its planted build $removed removed"
  else
    echo "   red: $dir is not removed: $removed"
    fail=1
  fi
}

if [ "$host" = Linux ]; then echo "host: Linux $(uname -r)"; fi
if [ "$builds" -gt 1 ]; then
  echo "builds: $builds cfgs' planted builds at once, on $build_jobs jobs (a pool of" \
    "$((build_jobs - builds)) tokens)"
elif [ "$controls_only" -eq 0 ]; then
  echo "builds: one cfg's planted build at a time"
fi
start=$SECONDS
if [ "$controls_only" -eq 0 ]; then binary_preflights; fi
cfg_index=-1
for index in "${!rows[@]}"; do
  # shellcheck disable=SC2206
  parts=(${rows[$index]})
  if [ "${parts[0]}" != "$planted_cfg" ]; then
    cfg_index=$((cfg_index + 1))
    planted_cfg=${parts[0]}
    if [ "$builds" -gt 1 ]; then
      case "${cfg_kinds[$cfg_index]}" in
        " binary") alone="a binary row" ;;
        " alone") alone="a test .config/nextest.toml runs alone" ;;
        " clippy") alone="a clippy row, which builds its own leg" ;;
        *) alone= ;;
      esac
      if [ -n "$alone" ]; then
        echo "== canary $planted_cfg: its rows run alone ($alone): every build ahead ends, and" \
          "none starts until they are judged"
        ahead_drain
      else
        ahead_fill "$cfg_index"
      fi
      ahead_join "$cfg_index"
    fi
  fi
  # The row's words without its deadline (the pre-pass read each), and the
  # deadline every run of the row is held to.
  row_words "${rows[$index]}"
  parts=("${words[@]}")
  row_deadline_from="the row's"
  if [ -z "$row_deadline_s" ]; then
    case "${parts[1]}" in
      crate-test | clippy | loom | binary) row_deadline_from="the ${parts[1]}" ;;
      *) row_deadline_from="the scenario" ;;
    esac
    row_deadline_s=$(kind_deadline_s "${parts[1]}")
  fi
  label=$(row_label "${parts[@]}")
  began=$(now_ds)
  case "${parts[1]}" in
    crate-test)
      crate_test "$label" "${parts[0]}" "${parts[2]}" "${parts[3]}" "${parts[4]}" "${parts[*]:5}"
      ;;
    loom) loom_test "$label" "${parts[0]}" "${parts[2]}" "${parts[3]}" "${parts[4]}" ;;
    clippy) clippy_row "$label" "${parts[0]}" "${parts[2]}" "${parts[3]}" ;;
    binary) binary_row "$label" "${parts[0]}" "${parts[@]:2}" ;;
    *) scenario_row "$label" "${parts[0]}" "${parts[@]:1}" ;;
  esac
  echo "== canary $label: elapsed $(tenths $(($(now_ds) - began))) s"
  next=${rows[$((index + 1))]:-}
  if [ "${next%% *}" != "${parts[0]}" ]; then
    remove_planted "${parts[0]}"
    planted_cfg=
  fi
done
if [ "$fail" -ne 0 ]; then echo "sim-canaries: FAILED"; exit 1; fi
judged=$caught
if [ "$controls_only" -eq 1 ]; then judged=$controls_green; fi
if [ "$judged" -eq 0 ]; then echo "sim-canaries: SCOPE ERROR — no row ran on $host"; exit 1; fi
not_run_text=
if [ "${#not_run[@]}" -gt 0 ]; then
  not_run_text=$(printf '; %s' "${not_run[@]}")
  not_run_text=", ${#not_run[@]} not run on $host (${not_run_text#; })"
fi
if [ "$controls_only" -eq 1 ]; then
  echo "sim-canaries: controls only: $judged rows' controls green$not_run_text, none printing its" \
    "row's substring or witness, no plant judged, in $((SECONDS - start)) s (seed $seed)"
  exit 0
fi
echo "sim-canaries: $judged canaries caught$not_run_text, plain builds green in" \
  "$((SECONDS - start)) s (seed $seed)"
