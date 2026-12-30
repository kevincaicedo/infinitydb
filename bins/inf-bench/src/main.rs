#![allow(
    clippy::disallowed_types,
    reason = "tool: corpus and campaign files outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "inf-bench is the load generator: the wall clock is its instrument; it drives \
         infinityd over the wire and runs no cell"
)]
//! `inf-bench` — InfinityDB benchmark harness (M0).
//!
//! Subcommands:
//! - `env-check` — benchmark environment validation (M0-S03): dirty tree,
//!   cpufreq governor/EPP, thermal throttling, macOS power state.
//! - `load` — native pipelined RESP load generator (M0-S18 harness core).
//! - `gate-run m0` — replicate runner + gate-report generator against
//!   `docs/milestones/m0-gates.toml` (M0-S18/S19 scaffold).
//! - `zipfian` — zipfian LFU hit-rate parity vs Redis (M1 `hit_rate_parity`).
//! - `doc-corpus` — seeded M3 JSON reference-corpus generator (M3-S20).
//! - `blob-set` — the blob `SET` throughput instrument: a load-response
//!   curve on one cell with a same-binary control leg.
//! - `idle-resident` — the idle node's resident memory, one build against
//!   another, in bytes a cell: a resident-delta verdict whose exit code is
//!   the verdict's alone (0 within, 1 over, 2 no verdict).
//!
//! Tooling tier: `std::thread` and blocking sockets are fine here; this
//! binary never runs on the data plane. It deliberately does not depend on
//! `inf-wire` (client-side RESP lives in [`resp`]). Internal `inf-foundation`
//! primitives are shared; there are no external dependencies (ADR-0134).
#![forbid(unsafe_code)]
// ADR-0144 D1: a production `match` names every variant of its enum.
#![cfg_attr(
    not(test),
    deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants)
)]

mod blobset;
mod bootstorm;
mod carriers;
mod cli;
mod contention;
mod doc_corpus;
mod drive;
mod envcheck;
mod finehist;
mod forkcost;
mod gaterun;
mod gates;
mod idle_resident;
mod index_corpus;
mod load;
mod loop_histogram;
mod m1rows;
mod m2rows;
mod m45rows;
mod m4rows;
mod mixedaudit;
mod node;
mod resident_delta;
mod resp;
mod writeamp;
mod ycsb;
mod zipfian;

use std::process::ExitCode;

const USAGE: &str = "\
inf-bench — InfinityDB benchmark harness (M0)

USAGE:
    inf-bench env-check [--allow-dirty] [--cells N] [--pin-start N] [--pin-stride N]
                   [--node FILE]
                   (what else runs is read for 3 s; the pins are those of the
                    node about to be measured; --node also wants FILE to be the
                    `infinityd` of a scripts/release-build.sh directory)
    inf-bench load --host H --port P [--threads N] [--conns-per-thread N] [--pipeline P]
                   [--duration SECS] [--mix SET:GET] [--keys N] [--key-prefix S]
                   [--value-size BYTES] [--seed N] [--out FILE.toml]
                   [--cells N [--no-balance]]   (connections balanced over the node's
                    N cells, each asking INFO server for its cell; --no-balance keeps
                    the kernel's split; either prints `split =`)
    inf-bench gate-run m0|m1|m2|m4|m4.5 [--replicates N] [--gates FILE] [--artifacts-root DIR]
                   [--allow-dirty] [--unsafe-env] [--reference-box] [--skip-fill]
                   [--cells N] [--duration SECS] [--fill-keys N]
                   [--infinityd-bin PATH] [--redis-bin PATH]
                   m1 rows: [--storm-keys N] [--flushall-keys N] [--maxmemory-mb N]
                            [--subs N] [--sub-channels N]
                            [--only-empty-node] [--data-root DIR]  (empty-node
                            rows run first; data-root must not be tmpfs)
                            [--only-subscribed-commands [--baseline-bin PATH]
                             [--pin-start N]]  (512 subscribers' GET and SET
                             under one publisher on one cell: both builds'
                             commands and deliveries, the base against itself
                             first; no verdict without both flags)
                   m2 rows: [--baseline-bin PATH]  (pre-M2 infinityd for the
                            zero-cost A/B; delta rows PENDING without it)
                   m4 rows: [--baseline-bin PATH]  (M3-tip infinityd for the
                            degenerate-case A/B — M4-S03 hard sub-gate;
                            tiering-counter tripwire binds on every box)
                   m4.5 rows: [--data-root DIR] [--pin-start N]
                            (S29 tiered-always scaling row; data-root
                             must not be tmpfs — fsyncs must hit a device)
                            [--only-s17 [--parts NAME,...] [--smoke]
                             [--price-log FILE]]  (the
                             indexed corpus. Parts: writes and backfill on 4
                             cells, queries on 8, one-cell, and boot, a cold
                             boot of 10^7 documents, run only when named. Cells
                             take every second CPU from 0, the generator is
                             bound past them. --smoke runs every leg small,
                             beside other work, and gives no verdict.
                             --price-log is what the earlier passes of the
                             writes read, an empty file before the first: on
                             the reference box the part does not run without
                             it, nor once a price in it read RED or
                             UNRESOLVED and no `change TICKET NS` follows)
    inf-bench boot-storm --infinityd-bin PATH [--cycles 500] [--cells 4]
                   [--pressure-mb 2048] [--data-root DIR] [--ready-timeout-s 10]
                   [--pin-start N] [--artifacts-root DIR]
                   [--life-before none|clean|idle|busy]
                   [--barrier-class flush|fua]
                   (M2.5-S01 wedge regression; data-root must not be tmpfs)
    inf-bench blob-set --data-root DIR [--infinityd-bin PATH]
                   [--cells N] [--pin-start N]
                   [--connections 1,8,16,17,32,64,128]
                   [--replicates 5] [--warmup-s 5] [--duration-s 30]
                   [--value-size 65536] [--blob-threshold 4kb]
                   [--plant blob-threshold-above|reply-err]
                   [--artifacts-root DIR] [--allow-dirty] [--unsafe-env]
                   [--reference-box]
                   (the blob SET load-response curve on one cell: acked
                    SETs per second and client ack latency by connection
                    count, two interleaved legs of the same binary as
                    the control, the server's extent counter as the
                    liveness; data-root must not be tmpfs. Run the binary
                    under `taskset -c <loadgen cpus>`)
    inf-bench idle-resident --preflight
    inf-bench idle-resident --base PATH --candidate PATH --control-bytes-cell BYTES
                   (--budget-bytes-cell BYTES | --plant-bytes-cell BYTES --plant-row ROW[,ROW])
                   [--caps-row ROW[,ROW]] [--pinned-bytes-cell BYTES]
                   (the idle node's VmRSS a cell, candidate against base: six
                    boots of four cells at the defaults in the order A B B A
                    A B, each arm's three within the control; a plant must
                    rise over 9/10 of its bytes and move its census rows.
                    Exit 0 within, 1 over, 2 no verdict; Linux only)
    inf-bench fork-cost --preflight
    inf-bench fork-cost --base PATH --candidate PATH --pin-start N
                   [--pin-stride 2] [--cells 2] [--replicates 5] [--duration-s SECS]
                   [--warmup-s 1] [--control-command 'INF.QL x'] [--no-balance]
                   [--allow-dirty] [--unsafe-env]
    inf-bench fork-cost --liveness-only --candidate PATH [--cells 2] [--unsafe-env]
                   (the M0 GET/SET point rows' throughput on a filled keyspace: the
                    candidate over the BASE, each built as it ships, legs rotated and
                    mirrored each replicate, one fresh node a leg; cells pinned apart
                    from the generator's mask; each arm's A/A within 2 % or VOID; a
                    regression counts beyond both spreads and 0.5 %; one line, `fork`;
                    each leg's connections
                    balanced over the cells (--no-balance keeps the kernel's split, the
                    placement's planted red), VOID off their shares; a control leg on the
                    candidate must raise table_commands_resolved_cell, else VACUOUS.
                    Exit 0 within or LIVE, 1 a regression or VACUOUS, 2 no verdict.
                    Run under `taskset -c <loadgen cpus>`)
    inf-bench scan-storm --preflight
    inf-bench scan-storm --base PATH --candidate PATH --leg live|fuel|price|meter
                   [--drains 8] [--data-root DIR]
                   (one .SCAN storm leg at its canary size on each node, 8 cells, a
                    foreground of 10^4 ops/s: `scan-storm-rate:` a cell of the candidate's
                    over the scan pace's tokens by more than 1 %, the base's under;
                    `scan-storm-red:` its scanned cell's loop p99.9 at or over 2 ms, the
                    base's under; `scan-storm-vacuous:` the meter leg's pushed intervals 0
                    where the base's push once a leg. Exit 0 within, 1 caught, 2 no
                    verdict; Linux only.
                    The whole row is `gate-run m4.5 --only-s14`)
    inf-bench zipfian [--keyspace N] [--ops N] [--warmup N] [--theta F] [--seed N]
                   [--maxmemory-mb N] [--value-size BYTES] [--cells N] [--window N]
                   [--threshold-pp F] [--infinityd-bin PATH] [--redis-bin PATH]
                   [--artifacts-root DIR] [--reference-box]
    inf-bench doc-corpus --seed N [--diagnostic] [--out DIR]
                   [--pipe FILE --counts shape=N[,shape=N...]]
                   (--pipe emits a RESP JSON.SET load file with per-index
                    unique documents — corpus v2, ADR-0046 D3; the RSS
                    gate binds on this form)
    inf-bench mixed-audit [--duration SECS] [--cells N] [--pin-start N]
                   [--infinityd-bin PATH] [--artifacts-root DIR] [--seed N]
                   [--data-root DIR] [--allow-dirty] [--unsafe-env]
                   [--reference-box]
                   (M4-S20 coexistence audit: cache + document legs solo
                    then mixed on one durable node with a standing tiered
                    namespace; continuous sum(domains)-vs-RSS; the tiered
                    data leg is a named-absent row until command wiring +
                    S22. Run the binary under `taskset -c <loadgen cpus>`
                    so the generators stay off the server cells)
    inf-bench ycsb [--workloads a,b,c,d,e,f] [--distribution zipfian|uniform|both]
                   [--theta 0.99] [--mem-budget-mb 64] [--dataset-multiple 10]
                   [--value-size 1024] [--duration SECS] [--conns N] [--pipeline P]
                   [--cells N] [--pin-start N] [--seed N] [--data-root DIR]
                   [--infinityd-bin PATH] [--artifacts-root DIR] [--gates FILE]
                   [--verify-seed] [--allow-dirty] [--unsafe-env] [--reference-box]
                   (M4-S22 YCSB-style rows with split latency reporting:
                    memory-hit and cold-read percentiles separately, never
                    blended. Tiered rows require command wiring (M4-S26);
                    until then the run drops to harness-validation mode
                    against a memory namespace with named-absent tiered
                    figures. Run under `taskset -c <loadgen cpus>`)

See bins/inf-bench/README.md for what runs on macOS vs what is Linux-pending.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let rest = &args[1..];
    if cmd == "fork-cost" {
        // A verdict's codes, never the generic failure's: 1 means red.
        return ExitCode::from(forkcost::cmd_fork_cost(rest));
    }
    if cmd == "scan-storm" {
        // A verdict's codes: 1 means the planted node read red.
        return ExitCode::from(m45rows::scan_storm::cmd_scan_storm(rest));
    }
    if cmd == "idle-resident" {
        // A verdict's codes, never the generic failure's: 1 means over.
        let ended = idle_resident::cmd_idle_resident(rest);
        return ExitCode::from(resident_delta::exit_code(&ended));
    }
    let outcome = match cmd.as_str() {
        "env-check" => envcheck::cmd_env_check(rest),
        "load" => load::cmd_load(rest),
        "gate-run" => gaterun::cmd_gate_run(rest),
        "boot-storm" => bootstorm::cmd_boot_storm(rest),
        "blob-set" => blobset::cmd_blob_set(rest),
        "zipfian" => zipfian::cmd_zipfian(rest),
        "doc-corpus" => doc_corpus::cmd_doc_corpus(rest),
        "mixed-audit" => mixedaudit::cmd_mixed_audit(rest),
        "ycsb" => ycsb::cmd_ycsb(rest),
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            Ok(())
        }
        other => Err(format!("unknown subcommand `{other}`\n\n{USAGE}")),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("inf-bench: {msg}");
            ExitCode::FAILURE
        }
    }
}
