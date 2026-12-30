//! `inf-bench gate-run m4` (M4-S03 today; S22/S24 add the tiered YCSB and
//! campaign rows): the **memory-mode degenerate-case A/B** — the hard §22
//! sub-gate. An M3-tip `infinityd` (`--baseline-bin`) vs the M4 build over
//! the same memory-only gate mixes the C15/M2-S09 zero-cost A/B used,
//! crossover replicates (S24 instrument fix — see [`degenerate_row`]),
//! Δ ≤ 1% on throughput and p99.9 — plus two report-enforced tripwires on
//! the M4 leg:
//! `log_records_appended == 0` (the M2 posture, carried) and **the `tiering_*`
//! counters this module lists identically zero** (a nonzero listed counter
//! aborts the run). Counters outside the list, such as
//! `tiering_cold_read_errors`, `tiering_promotions` and the `tiering_shadow_*`
//! family, are not read.
//!
//! Memory is read by legs of its own beside the same baseline, never off the
//! timed rows, whose key count moves with their speed: what a load adds, the
//! same with an expiry on every key and at milestone 0's ten million keys, and
//! at rest what no decision names ([`memory`], ADR-0271 D2). The timed rows
//! still print their nodes' memory.
//!
//! Tier honesty (L10): dev runs report measured values with non-binding
//! verdicts on reference-box gates; the two zero tripwires are
//! box-independent and always bind. Failing the delta gate is a **STOP**
//! (release blocker), not a backlog item — the M4 plan says so by name.
//! Baseline provenance (the C15 lesson): both binaries are fingerprinted
//! into the report notes; rebuild the baseline from the M3 tip commit and
//! keep the fingerprint stable across the week-4 and final re-runs.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::carriers::{Carrier, Carriers, Unit};
use crate::cli::Flags;
use crate::contention::MeasuredNode;
use crate::gaterun::{
    Measurements, ServerGuard, env_gate, finish_report, load_gates, median, scrape_cells,
    spawn_infinityd, sum_field,
};
use crate::gates::Reader;
use crate::load::{LoadSpec, render, run as run_load};
use crate::m2rows::{delta_pct, rel_spread_pct};
use crate::node::{NodeFile, RunNodes};
use crate::writeamp;

mod memory;

/// Measurement keys for one degenerate A/B row.
struct RowKeys {
    ops_delta: &'static str,
    p999_delta: &'static str,
}

/// Per-leg sample vectors for one binary across a row's replicates.
#[derive(Default)]
struct LegSamples {
    ops: Vec<f64>,
    p999: Vec<f64>,
    rss: Vec<f64>,
}

/// Runs one leg against `server` and records its report into `samples`.
fn run_leg(
    m: &mut Measurements,
    name: &str,
    label: &str,
    rep: usize,
    server: &ServerGuard,
    spec: &LoadSpec,
    samples: &mut LegSamples,
) -> Result<(), String> {
    let report = run_load(spec)?;
    println!("  rep {rep} {label}: {:.0} ops/s, p999 {} µs", report.ops_per_sec, report.p999_us);
    m.raw_section(&format!("{name} {label} rep {rep}"), &render(&report));
    samples.ops.push(report.ops_per_sec);
    samples.p999.push(report.p999_us as f64);
    let sample = server.proc_sample().map_err(|e| format!("{name} {label} rep {rep} RSS: {e}"))?;
    samples.rss.push(sample.rss_bytes() as f64);
    Ok(())
}

/// One crossover A/B row — the S24 instrument fix. The week-4 A/A control
/// (`.artifacts/m4/s03/week-4-risk-gate/verdict.md`) showed the
/// first-spawned slot's unpipelined p99.9 reading one LogHistogram bucket
/// high with *identical binaries*: the bias follows the slot (spawn order,
/// port draw, process lifetime), not the binary. Fix: servers respawn
/// fresh **per replicate** and the binary↔slot assignment alternates; legs
/// run in spawn order, so the slot and load-order nuisances move together
/// and alternate sign against the binary — both cancel in the leg medians
/// over an even replicate count. Both legs stay equally fresh within a
/// replicate (the fresh-server wire effect hits them symmetrically). Returns
/// the last replicate's M4-leg scrape, which the write-amplification
/// disposition reads.
#[allow(clippy::too_many_arguments)] // orchestration row: linear, not branchy
fn degenerate_row(
    m: &mut Measurements,
    name: &str,
    keys: &RowKeys,
    replicates: usize,
    infinityd_bin: &NodeFile,
    baseline_bin: Option<&NodeFile>,
    cells: u16,
    server_extra: &[&str],
    spec_for: impl Fn(u16) -> LoadSpec,
) -> Result<Vec<BTreeMap<String, String>>, String> {
    println!("\n== row: {name} (crossover A/B × {replicates}) ==");
    let mut base = LegSamples::default();
    let mut m4 = LegSamples::default();
    let mut m4_scrape: Vec<BTreeMap<String, String>> = Vec::new();
    for rep in 0..replicates {
        // Slot order this replicate: (binary, is_m4) in spawn order.
        let order: Vec<(&NodeFile, bool)> = match baseline_bin {
            Some(base_bin) if rep.is_multiple_of(2) => {
                vec![(infinityd_bin, true), (base_bin, false)]
            }
            Some(base_bin) => vec![(base_bin, false), (infinityd_bin, true)],
            None => vec![(infinityd_bin, true)],
        };
        // Spawn every slot before any leg runs: the pre-fix shape kept
        // both servers resident on the same cpu set while one served —
        // the crossover changes assignment, never the concurrency shape.
        let servers = order
            .iter()
            .map(|(bin, _)| spawn_infinityd(bin, cells, server_extra))
            .collect::<Result<Vec<_>, String>>()?;
        for ((_, is_m4), server) in order.iter().zip(&servers) {
            let (label, samples) =
                if *is_m4 { ("m4", &mut m4) } else { ("m3-baseline", &mut base) };
            run_leg(m, name, label, rep, server, &spec_for(server.port), samples)?;
            if *is_m4 {
                // Audit the M4 leg before its server drops: both zero
                // tripwires bind per replicate now (each server lifetime
                // owns its own zero), and the last scrape feeds the row's
                // write-amplification disposition.
                let scrape = scrape_cells(server.port, cells)?;
                let appended = sum_field(&scrape, "log_records_appended");
                if appended != 0 {
                    return Err(format!(
                        "memory-only row `{name}` appended {appended} log records — the \
                         M2-S09 zero-cost contract is broken"
                    ));
                }
                assert_zero_tiering(&scrape, name)?;
                m4_scrape = scrape;
            }
        }
    }
    if baseline_bin.is_none() {
        return Ok(m4_scrape);
    }
    let (a_ops, b_ops) = (median(&mut base.ops), median(&mut m4.ops));
    let (a_p999, b_p999) = (median(&mut base.p999), median(&mut m4.p999));
    let (a_rss, b_rss) = (median(&mut base.rss), median(&mut m4.rss));
    // Regression bound ("pays nothing"): a faster/leaner M4 build clamps
    // to 0; the signed deltas are disclosed — improvements are findings
    // to explain, never gate passes to bank.
    let ops_signed = delta_pct(a_ops, b_ops); // negative = m4 slower
    let p999_signed = delta_pct(a_p999, b_p999); // positive = m4 worse tail
    m.set(keys.ops_delta, (-ops_signed).max(0.0));
    m.set(keys.p999_delta, p999_signed.max(0.0));
    m.note(format!(
        "{name}: m3 {a_ops:.0} ops/s (spread {:.2}%) vs m4 {b_ops:.0} ops/s (spread {:.2}%) — \
         signed ops delta {ops_signed:+.2}% · p999 {a_p999:.0} → {b_p999:.0} µs \
         ({p999_signed:+.2}%) · RSS after the row {a_rss:.0} → {b_rss:.0} B ({:+.2}%)",
        rel_spread_pct(&mut base.ops),
        rel_spread_pct(&mut m4.ops),
        delta_pct(a_rss, b_rss),
    ));
    Ok(m4_scrape)
}

/// The report-enforced tiering tripwire: the tiering counters this function
/// lists read zero on the M4 leg after the row; counters it does not list,
/// such as `tiering_cold_read_errors`, `tiering_promotions` and the
/// `tiering_shadow_*` family, are not read. Returns the summed counter total
/// (0 on pass); any nonzero value aborts the run with the same teeth as the M2
/// zero-record assert.
fn assert_zero_tiering(
    scrape: &[BTreeMap<String, String>],
    row: &str,
) -> Result<(u64, u64), String> {
    let tables = sum_field(scrape, "tiering_tables");
    let total = sum_field(scrape, "tiering_tail_allocs")
        + sum_field(scrape, "tiering_seal_holes")
        + sum_field(scrape, "tiering_seal_hole_bytes")
        + sum_field(scrape, "tiering_region_commit_pages")
        + sum_field(scrape, "tiering_region_decommit_pages")
        + sum_field(scrape, "tiering_cold_resolves")
        // M4-S07 demotion/backpressure counters + L5 usage attribution —
        // all identically zero when no tiered table exists.
        + sum_field(scrape, "tiering_tail_alloc_stalls")
        + sum_field(scrape, "tiering_demote_slices")
        + sum_field(scrape, "tiering_demote_sealed_bytes")
        // M4-S11 flush-pipeline counters — identically zero without a
        // tiered table.
        + sum_field(scrape, "tiering_flush_slices")
        + sum_field(scrape, "tiering_flush_confirmed_bytes")
        // M4-S15 copy-forward slices — identically zero without a
        // tiered table.
        + sum_field(scrape, "tiering_compact_slices")
        + sum_field(scrape, "tiering_reserved_bytes")
        + sum_field(scrape, "tiering_committed_bytes")
        + sum_field(scrape, "tiering_allocated_bytes")
        + sum_field(scrape, "tiering_dead_bytes")
        + sum_field(scrape, "tiering_live_bytes")
        + sum_field(scrape, "tiering_index_bytes")
        // M4-S13 write-path accounting — a memory-mode node writes no
        // user, WAL, flush, or compaction byte *through a tiered
        // namespace*, so these are zero for the same structural reason
        // (no `TieredTable` exists to hold a counter).
        + sum_field(scrape, "tiering_user_bytes")
        + sum_field(scrape, "tiering_wal_bytes")
        + sum_field(scrape, "tiering_flush_bytes")
        + sum_field(scrape, "tiering_compaction_bytes")
        + sum_field(scrape, "tiering_written_bytes")
        // M4-S16 write amplification: no tiered namespace means no ratio
        // to report and none that cannot answer — both fields read zero
        // structurally, so they belong in the same zero-assert.
        + sum_field(scrape, "tiering_write_amp_milli_max")
        + sum_field(scrape, "tiering_write_amp_undefined_ns")
        // M4-S17 blob extents (ADR-0061 D8): no table, no extents — the
        // whole blob leg reads zero for the same structural reason.
        + sum_field(scrape, "tiering_blob_user_bytes")
        + sum_field(scrape, "tiering_blob_bytes")
        + sum_field(scrape, "tiering_blob_extents_live")
        + sum_field(scrape, "tiering_blob_extent_bytes_live")
        + sum_field(scrape, "tiering_blob_extents_created")
        + sum_field(scrape, "tiering_blob_extents_reclaimed")
        + sum_field(scrape, "tiering_blob_reclaim_slices")
        + sum_field(scrape, "tiering_blob_rmw_ops")
        // M4-S18: the blob ratio aggregates and the reclaim backlog —
        // zero without a table, same contract.
        + sum_field(scrape, "tiering_blob_write_amp_milli_max")
        + sum_field(scrape, "tiering_blob_write_amp_undefined_ns")
        + sum_field(scrape, "tiering_blob_reclaimable")
        + sum_field(scrape, "tiering_blob_reclaim_deferred")
        // M4-S19: extent disk occupancy — zero without a table.
        + sum_field(scrape, "tiering_blob_disk_bytes")
        // M4-S21 (ADR-0063 D5): disk-admission observables — no table,
        // no budget, no refusal, no alarm; same structural zero.
        + sum_field(scrape, "tiering_diskfull_ns")
        + sum_field(scrape, "tiering_diskfull_refusals")
        + sum_field(scrape, "tiering_compact_idle_pressure")
        + sum_field(scrape, "tiering_disk_used_bytes")
        + sum_field(scrape, "tiering_disk_waiting_bytes")
        // Nor a recovered tier file to count again (ADR-0058 A1.4).
        + sum_field(scrape, "tiering_measured_bytes")
        + sum_field(scrape, "tiering_measure_passed")
        + sum_field(scrape, "tiering_measure_disagreed")
        // Nor a checkpoint that a table's disk pressure began (ADR-0236 A2.3).
        + sum_field(scrape, "ckpt_pressure_requests")
        + sum_field(scrape, "ckpt_pressure_attempts");
    if tables != 0 || total != 0 {
        return Err(format!(
            "memory-only row `{row}` shows tiering activity (tables {tables}, counter sum \
             {total}) — the §3.3 degenerate-case contract is broken (STOP, not a note)"
        ));
    }
    Ok((tables, total))
}

/// `hash64` fingerprint of a binary for baseline provenance (zero-dep
/// harness: not cryptographic, disclosed as such — it pins *which file
/// ran*, the commit pin lives in the ledger row).
fn binary_fingerprint(path: &str) -> String {
    match std::fs::read(path) {
        Ok(bytes) => {
            format!(
                "hash64:{:016x} ({} bytes)",
                inf_foundation::hash64(&bytes, 0x4D34),
                bytes.len()
            )
        }
        Err(e) => format!("unreadable ({e})"),
    }
}

/// The gate rows measured by tooling this campaign cannot host. The
/// write-amplification figure is the store-side harness's
/// (`cargo test -p inf-store --test tiered_write_amp`): the rows here run on
/// memory namespaces and report `n/a`. The hot-set deltas are computed from
/// two `ycsb` legs, the tiered one against `--dataset-multiple 1`.
const CARRIERS: [Carrier; 16] = [
    carrier("write-amp-milli", "wa:write_amp_max", Unit::Milli, "the store-side harness"),
    carrier(
        "mixed-attribution-pct",
        "mixed_attribution_divergence_pct",
        Unit::Plain,
        "the mixed-audit sampler",
    ),
    carrier(
        "cache-isolation-pct",
        "cache_isolation_p99_delta_pct",
        Unit::Plain,
        "the mixed-audit sampler",
    ),
    carrier(
        "recovery-gbps-per-cell",
        "recovery:tiered_gbps_per_cell",
        Unit::Plain,
        "the recovery gate",
    ),
    carrier("recovery-boot-s", "recovery:tiered_10gb_boot_s", Unit::Plain, "the recovery gate"),
    carrier(
        "recovery-setup-s",
        "recovery:tiered_setup_s",
        Unit::Plain,
        "the recovery gate's start phase, split from its replay",
    ),
    carrier("dst-violations", "dst:never_none_violations", Unit::Plain, "the DST sweeps"),
    carrier("crash-failures", "crash:matrix_failures", Unit::Plain, "the crash matrix"),
    carrier("m3-regression-pct", "m3:regression_worst_pct", Unit::Plain, "the M3 gate set's run"),
    carrier("foreground-p999-ms", "storm:foreground_p999_ms", Unit::Plain, "the storm bench"),
    carrier(
        "endurance-rss-slope-pct",
        "endurance:rss_slope_pct_per_24h",
        Unit::Plain,
        "the endurance soak",
    ),
    carrier("endurance-crashes", "endurance:crashes", Unit::Plain, "the endurance soak"),
    carrier("hot-set-p50-pct", "ycsb:hot_set_p50_delta_pct", Unit::Plain, "two `ycsb` legs"),
    carrier("hot-set-p99-pct", "ycsb:hot_set_p99_delta_pct", Unit::Plain, "two `ycsb` legs"),
    carrier("hot-set-p999-pct", "ycsb:hot_set_p999_delta_pct", Unit::Plain, "two `ycsb` legs"),
    carrier("cold-read-p99-ms", "ycsb:cold_read_p99_ms", Unit::Plain, "two `ycsb` legs"),
];

const fn carrier(flag: &'static str, key: &'static str, unit: Unit, from: &'static str) -> Carrier {
    Carrier { flag, key, unit, from }
}

#[allow(
    clippy::too_many_lines,
    reason = "shape: orchestration script: linear rows, not branchy logic"
)]
pub fn cmd_gate_run_m4(flags: &Flags) -> Result<(), String> {
    let gates_list = load_gates(flags, "m4")?;
    let carriers = Carriers::parse(flags, &CARRIERS)?;
    let artifacts_root = flags.str_or("artifacts-root", ".artifacts/m4/s03");
    // Default is even by design: the crossover cancels the slot bias in
    // the medians only when both assignments appear equally often.
    let replicates: usize = flags.usize_or("replicates", 6)?;
    let duration: u64 = flags.u64_or("duration", 10)?;
    let cells: u16 = flags.u16_or("cells", 4)?;
    let nodes = RunNodes::of(flags)?;
    let infinityd = &nodes.candidate;
    let baseline_bin = nodes.baseline.as_ref();
    let reference_box = nodes.reference_box;
    let pin_args: Vec<String> = flags
        .get("pin-start")
        .map(|v| vec!["--pin-start".to_string(), v.to_string()])
        .unwrap_or_default();
    let server_extra: Vec<&str> = pin_args.iter().map(String::as_str).collect();

    let env = env_gate(flags, MeasuredNode::of(flags, cells)?)?;
    let mut m = Measurements::owing(&[Reader::M4]);
    if !env.ok() {
        m.note("env-check FAILED and was overridden (--unsafe-env): not citation-grade");
    }
    if !reference_box {
        m.note(
            "dev-tier run: reference-box gates report measured values, non-binding verdicts — \
             the degenerate-case verdict binds on the reference box (week-4 risk gate + S24)",
        );
    }
    m.note(
        "p99.9 deltas are quantized by the client histogram (256 sub-buckets/octave ≈ 0.4% \
         since 2026-08-22; 32 ≈ 3% before): 0.0% = same bucket; any non-zero delta spans \
         ≥ 1 bucket",
    );
    m.note(format!("m4 binary {}: {}", infinityd, binary_fingerprint(infinityd.path())));
    match baseline_bin {
        Some(bin) => m.note(format!(
            "m3 baseline {}: {} — pin this fingerprint across the week-4 and S24 re-runs; \
             the commit it was built from is recorded in the ledger row (C15 lesson)",
            bin,
            binary_fingerprint(bin.path())
        )),
        None => m.note(
            "--baseline-bin not given: delta rows report UNMEASURED (build the M3 tip commit's \
             infinityd and pass its path)"
                .to_string(),
        ),
    }
    if !server_extra.is_empty() {
        m.note(format!("server cells pinned: {} (same cpu set both legs)", pin_args.join(" ")));
    }
    m.note(
        "slot crossover active (week-4 instrument fix): servers respawn per replicate and the \
         binary↔slot assignment alternates; legs run in spawn order so slot + load-order bias \
         cancels in the leg medians over an even replicate count",
    );
    if !replicates.is_multiple_of(2) {
        m.note(format!(
            "replicates {replicates} is odd: the slot crossover is unbalanced by one \
             replicate — prefer an even count for a binding tail verdict"
        ));
    }

    // The C15 row set — M0/M1 memory-only gate mixes, unchanged (S03:
    // `inf-bench gate-run m1` workloads remain the source; no bespoke
    // workloads). Fresh servers per replicate: each replicate owns its
    // keyspace state and its slot assignment (the crossover fix).
    type SpecFn = fn(u16, u64) -> LoadSpec;
    let rows: [(&str, RowKeys, SpecFn); 3] = [
        (
            "pipelined 1:10 (M0 gate mix)",
            RowKeys {
                ops_delta: "ab:degenerate_pipelined_ops_delta_pct",
                p999_delta: "ab:degenerate_pipelined_p999_delta_pct",
            },
            |port, duration| LoadSpec {
                port,
                duration: Duration::from_secs(duration),
                ..Default::default()
            },
        ),
        (
            "unpipelined 512-conn (M0 gate mix)",
            RowKeys {
                ops_delta: "ab:degenerate_unpipelined_ops_delta_pct",
                p999_delta: "ab:degenerate_unpipelined_p999_delta_pct",
            },
            |port, duration| LoadSpec {
                port,
                conns: 512,
                pipeline: 1,
                duration: Duration::from_secs(duration.min(5)),
                ..Default::default()
            },
        ),
        (
            "ttl-heavy 1:1 writes (M1 gate mix)",
            RowKeys {
                ops_delta: "ab:degenerate_ttl_ops_delta_pct",
                p999_delta: "ab:degenerate_ttl_p999_delta_pct",
            },
            |port, duration| LoadSpec {
                port,
                duration: Duration::from_secs(duration),
                set_weight: 1,
                get_weight: 1,
                ttl_range_ms: Some((100, 5_000)),
                ..Default::default()
            },
        ),
    ];

    let mut tiering_tables_seen = 0u64;
    let mut tiering_counter_total = 0u64;
    let mut worst_write_amp: f64 = 0.0;
    for (name, keys, spec) in &rows {
        m.row_open(name);
        // Both zero tripwires now bind per replicate inside the row (each
        // server lifetime owns its own zero — M2 posture + the M4 §3.3
        // contract); the row returns the last M4-leg scrape for the
        // write-amplification disposition.
        let m4_scrape = degenerate_row(
            &mut m,
            name,
            keys,
            replicates,
            infinityd,
            baseline_bin,
            cells,
            &server_extra,
            |port| spec(port, duration),
        )?;
        let (tables, total) = assert_zero_tiering(&m4_scrape, name)?;
        tiering_tables_seen = tiering_tables_seen.max(tables);
        tiering_counter_total += total;
        // M4-S16: the row's write-amplification disposition, derived from
        // the same scrape and cross-checked against the server's derived
        // fields. On these memory-mode rows the honest answer is "no
        // tiered namespace" — and `disposition` proves that structurally
        // (no namespace line *and* no tiered table) instead of assuming it
        // because the row is called memory-mode.
        let disposition = writeamp::disposition(&m4_scrape)?;
        if let Some(value) = disposition.gate_value() {
            worst_write_amp = worst_write_amp.max(value); // worst row binds
        }
        // M4-S18 (ADR-0061 D8): the blob leg renders beside the record
        // leg, never inside it — same scrape, same pair assertions. The
        // record gate above is untouched; a blended figure would let a
        // quiet blob leg dilute a runaway record leg (or vice versa).
        let blob = writeamp::blob_disposition(&m4_scrape)?;
        m.row_write_amp(&format!("{} · blob: {}", disposition.render(), blob.render()));
    }
    if worst_write_amp > 0.0 {
        m.set("wa:write_amp_max", worst_write_amp);
    }
    carriers.bind(&mut m);
    if let Some(base) = baseline_bin {
        let builds = memory::Builds { base, tip: infinityd, cells, server_extra: &server_extra };
        memory::run(&mut m, &gates_list, &builds, reference_box);
    }
    m.set("tripwire:mem_only_log_records_appended", 0.0);
    m.set("tripwire:tiering_tables", tiering_tables_seen as f64);
    m.set("tripwire:tiering_counter_total", tiering_counter_total as f64);

    finish_report(
        "m4",
        &gates_list,
        &m,
        &env,
        &nodes,
        &artifacts_root,
        &format!(
            "cells: {cells} · duration: {duration}s · replicates: {replicates} · \
             degenerate-case A/B (M4-S03; hard sub-gate, re-run at week-4 risk gate + S24)"
        ),
    )
}
