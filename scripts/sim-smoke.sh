#!/usr/bin/env bash
# The DST smoke lane (F-L19-03, review 2026-08-30): every scenario the
# `inf-sim` binary accepts, once, at a fixed seed, determinism-verified.
# One registry for `just sim-smoke`, the PR CI `sim-smoke` job and
# `bins/inf-sim/tests/lanes.rs` (which fails when a scenario in
# `inf_sim::SCENARIOS` has no row here, or a row names no scenario).
# Rows are `<scenario> [flags…]`; a row's flags replace the default
# `--verify-determinism`. Usage: scripts/sim-smoke.sh [seed]
set -euo pipefail
cd "$(dirname "$0")/.."
seed=${1:-0xC0FFEE}

# The simulator this run builds is the one it runs: both in this checkout's
# target root, whatever CARGO_TARGET_DIR holds (ADR-0198 A2).
# shellcheck source=target-root.sh
. scripts/target-root.sh
target_root_setup "$(pwd -P)"
cargo build --release -p inf-sim --features dst --bin inf-sim --target-dir "$TARGET_ROOT"
bin="$TARGET_ROOT/release/inf-sim"

# F-L11-05: an accept-path error is a counter, never connection teardown.
# The accept-broken row parks each listener as broken, which no close
# resumes: the plane's accept retry is the queued clients' one way in, and
# its oracle times each re-arm against the retry's deadline. Its twin runs,
# as its trace is its own.
# Adversarial key/value lengths at 4 cells.
# F-L19-05/06: namespace-bound + SELECTed clients, the served surface and
# the stored content under audit at 4 cells.
# F-L12-02: one hot owner, the binary's mesh sizing, deep pipelines.
# maxclients refusal at accept (ADR-0123) + the idle reaper (ADR-0193).
# ADR-0124 (F-L15-08): a graceful stop before the cut keeps every ack.
# F-L17-14: the M4.5 index crash scenarios.
# F-L04-02 (ADR-0119): one EIO under a cold read is one typed reply.
# F-L19-03: the m2 device/mode/window/recycle oracles and the three
# m2 fill/hold/pending scenarios ran in no automated lane.
# m2-fill-dense is the fill scenario's dense leg: hundreds of hold
# episodes inside one window, and a cell's timers stay its roles' owners.
# The two --park-at-once rows run the wake oracle on the hold scenarios at
# spin 0: a held frame's park asks no longer than its window. The fill leg
# drops the twin (its trace is its base row's, which runs the twin); the
# group leg keeps it, and its twin compares the wake readings too.
# ADR-0174 D1: the replay-above-window seed class forced on the smoke
# seed — a boot whose tiered replay exceeds the window demotes. D2 rule
# 6: m4-recovery's spec-variant class, each case forced — a boot at a
# window below its ring pads. ADR-0202 D5: m4-tiered's listing-repeat class
# forced on the smoke seed — the post-drop reboot's sweep reads its dropped
# namespace past one batch and takes each repeated name as its earlier
# removal.
# m4-tier-budget runs each of its legs (two namespaces at 8mb, eight at
# 1mb, the one-namespace control, two at 1mb at the hostile share, one at
# 64mb with no device model, and two at the hostile share whose first is a
# thief of the tier class's credit) on its own row, and the retry arm (one tier
# write fails and is retried) on the 8mb leg and on the no-model leg,
# where the 64 MiB round is more ops than one turn's visits and the
# retry group is built behind a run of done writes: a leg is named,
# never drawn from the seed.
# m2-ledger-wedge runs its main leg (a seal held while 128 writers keep the
# log rotating: at most one segment id appears inside the hold) and its
# control (one writer: no rotation and no new segment inside the hold) on
# their own rows.
# m4-epoch-marks runs its two legs on their own rows: the everysec leg (no
# wedge, every merge of the reclaim marks exact, no crossing) and the wedge
# leg (a seal held at the ledger's front with write-through frames behind
# it: the marks' row must reach its cap and cross it).
rows=(
  "m0-smoke"
  "m0-smoke --plant accept-error"
  "m0-smoke --plant accept-broken --verify-determinism"
  "m0-adversarial --cells 4 --verify-determinism"
  "m0-surface --cells 4 --verify-determinism"
  "m0-fabric-fairness"
  "m0-wide-turn --verify-determinism"
  "m0-admission"
  # m0-capacity runs each close leg green on this tree on its own row, a leg named, never
  # drawn from the seed; every other leg is a pinned red in its source until it is green.
  "m0-capacity --close-leg tasks --verify-determinism"
  "m0-capacity --close-leg tasks-lowered --verify-determinism"
  # The fan leg is also the `conn` class's control: exactly the share's clients on one cell
  # read the class's census row full at its cap and never crossed.
  "m0-capacity --close-leg fan --verify-determinism"
  "m0-capacity --close-leg close --verify-determinism"
  "m0-capacity --close-leg rearm --verify-determinism"
  "m0-capacity --close-leg eof-with-data --verify-determinism"
  "m0-capacity --close-leg subscribe-reset --verify-determinism"
  "m0-capacity --close-leg subscribe-fin --verify-determinism"
  "m0-capacity --close-leg registry-reset --verify-determinism"
  "m0-capacity --close-leg registry-fin --verify-determinism"
  "m0-capacity --close-leg quit-subscriber --verify-determinism"
  "m0-capacity --close-leg stall --verify-determinism"
  "m0-capacity --close-leg half-close --verify-determinism"
  "m0-capacity --close-leg half-close-eof-with-data --verify-determinism"
  "m0-capacity --close-leg half-close-reset --verify-determinism"
  "m0-capacity --close-leg deferred-quit --verify-determinism"
  "m0-capacity --close-leg protocol-order --verify-determinism"
  "m0-capacity --close-leg small-credit --verify-determinism"
  # An odd seed writes by direct I/O, whose ring is the smaller one.
  "m0-capacity --close-leg small-credit --seed 0x1 --verify-determinism"
  "m0-capacity --close-leg gated-hold --verify-determinism"
  "m0-capacity --close-leg gated-cold --verify-determinism"
  "m0-capacity --close-leg gated-error --verify-determinism"
  "m0-capacity --close-leg holder-near-wrap --verify-determinism"
  "m0-capacity --close-leg orphan --verify-determinism"
  "m0-capacity --close-leg half-close-stopped --verify-determinism"
  "m0-capacity --close-leg queued-quit-stopped --verify-determinism"
  "m0-capacity --close-leg queue-flood --verify-determinism"
  "m0-capacity --close-leg queue-flood-spin0 --verify-determinism"
  "m0-capacity --close-leg queue-stall --verify-determinism"
  "m0-capacity --close-leg queue-small-pool --verify-determinism"
  "m1-cache"
  "m2-durable"
  # The barrier each seed's log class sends is the slow one: an even seed's flush, an odd
  # one's write-through.
  "m2-slow-barrier"
  "m2-slow-barrier --seed 0x1"
  "m2-clean-stop"
  "m2-device-budget"
  "m2-mode-transition"
  "m2-reorder-window"
  "m2-fill-tick"
  "m2-fill-tick --park-at-once"
  "m2-fill-dense"
  "m2-group-hold"
  "m2-group-hold --park-at-once --verify-determinism"
  "m2-fua-pending"
  "m2-ledger-wedge --wedge-leg main --verify-determinism"
  "m2-ledger-wedge --wedge-leg control --verify-determinism"
  "m2-stop-tick --verify-determinism"
  # ADR-0263 D1, D3: a flush longer than the tolerance of every other oracle, the age of each
  # answered `everysec` write against D1's bound: a segment that fills slowly, and one behind another.
  "m2-everysec-slow-disk --seed 0x2 --verify-determinism"
  "m2-everysec-slow-disk --seed 0x1 --verify-determinism"
  "m2-ckpt-refused"
  "m2-recycle"
  "m2-combined"
  "m2-combined-slow-barrier"
  "m2-ns-create-window"
  "m2-ns-drop-window"
  "m2-ns-ddl-race"
  "m3-document"
  "boot-storm"
  "m4-steel"
  "m4-pressure"
  "m4-cold"
  "m4-recovery"
  "m4-recovery --replay-above-window --verify-determinism"
  "m4-recovery --spec-variant ring-top --verify-determinism"
  "m4-recovery --spec-variant page --verify-determinism"
  "m4-diskfull"
  "m4-tiered"
  "m4-ns-lifetimes --verify-determinism"
  "m4-ns-lifetimes --lifetimes-leg control"
  # A retired file's close and its retry's unlink failing once each, on
  # 200 µs steps, each retry 1 ms after its failure; failed tier-file
  # creates before and after their file exists, on every attempt and under
  # a drop, each name made again only after its residue's unlink; a live
  # namespace's retired file failing every unlink, still counted against
  # its disk budget until the worker removes it.
  "m4-ns-lifetimes --lifetimes-leg pace --verify-determinism"
  "m4-ns-lifetimes --lifetimes-leg create-fault --verify-determinism"
  "m4-ns-lifetimes --lifetimes-leg disk --verify-determinism"
  # A tiered namespace dropped mid-checkpoint-walk, past its first pass.
  "m4-ns-lifetimes --seed 0x2"
  "m4-tiered --plant tier-read-eio"
  "m4-tiered --replay-above-window --verify-determinism"
  "m4-tiered --listing-repeats --verify-determinism"
  # m4-tiered at a seed whose cold burst takes a second round: a reader's candidate held another
  # key's record, so it reads again after its resume, and the next round releases that read.
  "m4-tiered --seed 0x51ee0630 --verify-determinism"
  "m4-tier-budget --tier-leg two-8mb --verify-determinism"
  "m4-tier-budget --tier-leg eight-1mb --verify-determinism"
  "m4-tier-budget --tier-leg one-1mb --verify-determinism"
  "m4-tier-budget --tier-leg two-1mb-hostile --verify-determinism"
  "m4-tier-budget --tier-leg two-8mb --plant tier-write-eio --verify-determinism"
  "m4-tier-budget --tier-leg one-64mb-no-model --plant tier-write-eio --verify-determinism"
  "m4-epoch-marks --marks-leg everysec --verify-determinism"
  "m4-epoch-marks --marks-leg wedge --verify-determinism"
  "m4-extent-window --window-leg burst --verify-determinism"
  "m4-extent-window --window-leg cap --verify-determinism"
  "m4-extent-window --window-leg cold --verify-determinism"
  # ADR-0255: one connection's blob writes hold no other's command at the owner.
  "m4-extent-window --window-leg peer --verify-determinism"
  # Nor its credit: more blob writes, and longer pipelines, than the pair has credits.
  "m4-extent-window --window-leg peer-credits --verify-determinism"
  "m45-backfill"
  # ADR-0216 D3 to D7: INF.IDX's programs against a naive lifecycle model at
  # each quiet point, and the log-behind-the-catalog and restart cuts.
  "m45-ddl --verify-determinism"
  # The same programs cut at a drawn stage, ADR-0216 D3 to D8; `just
  # durable-sweep` runs the row's 10,000 seeds.
  "m45-ddl-cut --verify-determinism"
  # Four typed indexes under path verbs, deadlines, a rebuild and a power cut: each served
  # tree, in its order, and each drained statement against the documents' own derivation.
  "m45-index-equiv --verify-determinism"
  "m45-push-order --verify-determinism"
  # ADR-0258 D3: each shape on both dispatch paths, which must leave one history.
  "m45-dispatch-pair --verify-determinism"
  # ADR-0212 D7: a maximum-frame flood from every origin to one owner, a pipeline past the
  # queue's byte mark, and the three lowering schedules: parked frames, a 16 MiB RENAME under
  # 1mb, maximum publishes parked; each to quiescence.
  "m45-request-bytes --verify-determinism"
  # ADR-0258 D3: at a seed that draws its client's cell the short dispatch path: attempts paced
  # for a pair's bytes, and a RENAME of two owners.
  "m45-request-bytes --seed 0x1 --verify-determinism"
  # ADR-0229 D8 and D10: three pipelines past a connection's reply account, pushes behind an open
  # frame, and `timeout` on a client that reads nothing, at 32 receivers and at one a cell.
  "m45-reply-account --verify-determinism"
  "m45-reply-account --cells 1 --verify-determinism"
  "m45-reply-account --cells 33 --verify-determinism"
  "m45-reply-keep --verify-determinism"
  # ADR-0229 A2: the retained account's port fed by the armed effect log; K39's row.
  "m45-reply-retained --verify-determinism"
  "m45-scan-pace --verify-determinism"
  # INF.QL paged across four cells under writes: each item judged at a gap of
  # its page's bracket on its owner, a quiesced control before and after.
  "m45-ql-storm --verify-determinism"
  # The statement's index rebuilt and dropped, and its namespace dropped, between
  # its pages and inside one: the old cursor answers a line, then stale alone.
  "m45-ql-ddl --verify-determinism"
  # A block of documents expiring at one millisecond, paged across it: a
  # crossing leg reads its cell's block expired and unreaped, serves none of it
  # and reaps it.
  "m45-ql-ttl --verify-determinism"
  # Index DDL while faults strike at random: each refusal needs a strike in its own
  # span, and with the faults off each tree is what its cell's documents derive.
  "m45-ambient --verify-determinism"
  "m45-sidecar"
  # The pressure storm on a ring past the seal marks' reach at one page: their
  # stride is two pages, so a seal step may overrun its slice by one stride.
  "m4-pressure --pressure-leg wide-ring --verify-determinism"
  # Publishes that cross between cells faster than their owners answer, on
  # eight credits: two cells publishing to each other's channels, a ring of
  # three, eight cells each publishing to any other, the two-credit floor;
  # and the controls, no publish crossing and a window that never fills.
  "m1-pub-cross"
  "m1-pub-cross --cells 3 --verify-determinism"
  "m1-pub-cross --cells 8 --pub-target others --verify-determinism"
  "m1-pub-cross --fabric-credits 2 --verify-determinism"
  "m1-pub-cross --pub-target own --verify-determinism"
  "m1-pub-cross --fabric-credits 256 --verify-determinism"
  "m4-tier-budget --tier-leg two-1mb-thief --verify-determinism"
  # m4-cold's identity leg: the cold-read host's issuer placed 32 pairs before
  # the end of its 2^55, so the space runs out inside the run (ADR-0181 R4).
  "m4-cold --cold-leg identity --cold-identity-start 0x7fffffffffffe0 --verify-determinism"
  # m4-cold's delivery legs: 31-member cohorts past a turn's 64 visits, 65
  # orphaned members, and errored reads, each round's visits counted.
  "m4-cold --cold-leg dense --verify-determinism"
  "m4-cold --cold-leg cancel-all --verify-determinism"
  "m4-cold --cold-leg errors --verify-determinism"
)

# Rows run side by side, SIM_SMOKE_JOBS at once: each is a process of its own on
# virtual time, so none reads another's. A red hides no row behind it: every row
# runs, each prints whole in the table's order, and the reds are named last.
jobs=${SIM_SMOKE_JOBS:-4}
start=$SECONDS
logs=$(mktemp -d "${TMPDIR:-/tmp}/sim-smoke.XXXXXX")
trap 'rm -rf -- "${logs:?}"' EXIT
printf '%s\n' "${rows[@]}" > "$logs/rows"
run_row() { # <logs> <bin> <seed> <row's line in the table>
  local logs=$1 bin=$2 seed=$3 at=$4 row name flags
  row=$(sed -n "${at}p" "$logs/rows")
  read -r name flags <<<"$row"
  # Before the row, so one that hangs until the job's limit is named too.
  echo "start: $row" >&2
  # shellcheck disable=SC2086
  "$bin" --scenario "$name" --seed "$seed" ${flags:---verify-determinism} > "$logs/$at.out" 2>&1
  echo $? > "$logs/$at.rc"
}
export -f run_row
# A row that is killed ends xargs: what it left unrun has no status, and is red below.
seq 1 "${#rows[@]}" | xargs -P "$jobs" -n 1 bash -c 'run_row "$@"' _ "$logs" "$bin" "$seed" || true

reds=()
for ((at = 1; at <= ${#rows[@]}; at++)); do
  echo "== sim-smoke: ${rows[at - 1]} (seed $seed)"
  cat "$logs/$at.out" 2>/dev/null || true
  rc=$(cat "$logs/$at.rc" 2>/dev/null) || rc=none
  [ "$rc" = 0 ] || reds+=("exit $rc: ${rows[at - 1]}")
done
if [ ${#reds[@]} -ne 0 ]; then
  echo "sim-smoke: ${#reds[@]} of ${#rows[@]} rows red in $((SECONDS - start)) s (seed $seed)"
  printf '  %s\n' "${reds[@]}"
  exit 1
fi
echo "sim-smoke: ${#rows[@]} rows green in $((SECONDS - start)) s (seed $seed)"
