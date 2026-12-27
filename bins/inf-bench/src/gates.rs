//! Reader for `docs/milestones/m0-gates.toml` — a hand-rolled parser for
//! exactly the schema that file uses (`[[gate]]` tables of scalar fields).
//! No TOML dependency: the format is fixed and a real parser would be the
//! only consumer of the crate.

#[derive(Clone, Debug, Default)]
pub struct Gate {
    pub id: String,
    pub name: String,
    pub threshold: f64,
    pub comparator: String,
    pub unit: String,
    pub tier: String,
    pub source: String,
    pub informational: bool,
}

impl Gate {
    /// Applies the gate inequality to a measured value.
    pub fn passes(&self, measured: f64) -> bool {
        match self.comparator.as_str() {
            ">=" => measured >= self.threshold,
            "<=" => measured <= self.threshold,
            ">" => measured > self.threshold,
            "<" => measured < self.threshold,
            other => panic!("gates file has unknown comparator {other:?}"),
        }
    }
}

/// Parses the gates file.
///
/// # Errors
/// Malformed lines or a missing file.
pub fn load(path: &str) -> Result<Vec<Gate>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let mut gates: Vec<Gate> = Vec::new();
    let mut current: Option<Gate> = None;
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "[[gate]]" {
            if let Some(gate) = current.take() {
                gates.push(gate);
            }
            current = Some(Gate::default());
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("{path}:{}: expected `key = value`", lineno + 1));
        };
        let key = key.trim();
        let value = value.trim().trim_matches('"');
        let Some(gate) = current.as_mut() else {
            continue; // top-level schema/milestone keys
        };
        match key {
            "id" => gate.id = value.into(),
            "name" => gate.name = value.into(),
            "threshold" => {
                gate.threshold =
                    value.parse().map_err(|e| format!("{path}:{}: threshold: {e}", lineno + 1))?;
            }
            "comparator" => gate.comparator = value.into(),
            "unit" => gate.unit = value.into(),
            "tier" => gate.tier = value.into(),
            "source" => gate.source = value.into(),
            "informational" => gate.informational = value == "true",
            "measured_by" => {}
            other => {
                return Err(format!("{path}:{}: unknown gate field {other}", lineno + 1));
            }
        }
    }
    if let Some(gate) = current.take() {
        gates.push(gate);
    }
    if gates.is_empty() {
        return Err(format!("{path}: no [[gate]] entries"));
    }
    Ok(gates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_checked_in_gates_file() {
        // bins/inf-bench → bins → repo root → docs/milestones/.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m0-gates.toml");
        let gates = load(path).expect("gates file parses");
        assert_eq!(gates.len(), 10, "all ten §6 gates present (ADR-0006 added the comparator row)");
        let sqes = gates.iter().find(|g| g.id == "sqes_per_submit").expect("sqes gate");
        assert!(sqes.passes(16.0) && !sqes.passes(15.9));
        let p999 = gates.iter().find(|g| g.id == "p999_latency").expect("p999 gate");
        assert!(p999.passes(2999.0) && !p999.passes(3000.0));
        assert!(gates.iter().any(|g| g.informational), "flamegraph row is informational");
        // ADR-0006: the comparator row is the STOP gate; the penalty row is
        // demoted to an informational tripwire.
        let comparator =
            gates.iter().find(|g| g.id == "cross_cell_vs_comparator").expect("comparator gate");
        assert!(comparator.passes(1.25) && !comparator.passes(1.24));
        let penalty = gates.iter().find(|g| g.id == "cross_cell_penalty").expect("penalty row");
        assert!(penalty.informational, "penalty is informational post-ADR-0006");
    }

    #[test]
    fn parses_the_m2_gates_file() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m2-gates.toml");
        let gates = load(path).expect("m2 gates file parses");
        assert_eq!(
            gates.len(),
            19,
            "S09 A/B + counter rows, §6 STOP gates, S12 ckpt-RSS row, tripwires"
        );
        let zero = gates.iter().find(|g| g.id == "mem_only_log_records").expect("counter tripwire");
        assert!(zero.passes(0.0) && !zero.passes(1.0));
        assert_eq!(zero.tier, "any", "the counter tripwire binds on every box");
        let ab = gates.iter().find(|g| g.id == "mem_ab_pipelined_ops").expect("A/B gate");
        assert!(ab.passes(1.0) && !ab.passes(1.01), "the ≤1% zero-cost bar");
        let always = gates.iter().find(|g| g.id == "always_grouped_wps").expect("always gate");
        assert!(always.passes(300_000.0) && !always.passes(299_999.0));
        let ckpt =
            gates.iter().find(|g| g.id == "ckpt_under_load_p999").expect("anti-BGREWRITEAOF");
        assert!(ckpt.passes(1999.0) && !ckpt.passes(2000.0));
        assert!(
            gates.iter().find(|g| g.id == "grouping_ratio").expect("ratio row").informational,
            "grouping floor is informational until S21 fixes the value"
        );
    }

    /// M3 §7: the three gates the first public tag turns on — read
    /// latency, write throughput, document memory — plus the two `any`-tier
    /// zero rows. Added with the file's move in-tree (ADR-0065 D1): the m4
    /// test below is the one that caught the escaping path, and every
    /// milestone's encoding deserves the same guard.
    #[test]
    fn parses_the_m3_gates_file() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m3-gates.toml");
        let gates = load(path).expect("m3 gates file parses");
        assert_eq!(gates.len(), 11, "all M3 §7 rows present");
        // The one gate with a real chance of failing: dev tier reads
        // 0.6985–0.7252 against a `>= 0.70` bar. It must not drift.
        let write = gates.iter().find(|g| g.id == "doc_write_throughput_ratio").expect("write row");
        assert!(write.passes(0.70) && !write.passes(0.6999), "the §7 bar is `>= 0.70`");
        assert_eq!(write.tier, "linux-reference-box", "the write gate binds on the reference box");
        let redisjson = gates.iter().find(|g| g.id == "doc_rss_vs_redisjson").expect("memory row");
        assert!(redisjson.passes(0.70) && !redisjson.passes(0.7001), "`<= 0.70x` is inclusive");
        for id in ["doc_compat_oracle", "doc_replay_equivalence"] {
            let zero = gates.iter().find(|g| g.id == id).expect("zero row");
            assert!(zero.passes(0.0) && !zero.passes(1.0));
            assert_eq!(zero.tier, "any", "{id} binds on every box");
        }
        assert!(!gates.iter().any(|g| g.informational), "no M3 §7 row is a dashboard");
    }

    /// M4-S16: the write-amplification row exists, bites at exactly 3×,
    /// and binds on every box (a counter ratio has no box dependence — the
    /// reference box settles the workload, not the arithmetic).
    #[test]
    fn parses_the_m4_gates_file() {
        // In-tree, like every other milestone above: `bins/inf-bench` →
        // `bins` → workspace root → `docs/milestones/`. A path that left
        // the checkout (`../../../docs/`) resolved only on a box where
        // this repo sits inside the planning repo — it is absent on any CI
        // runner, and it forked the gate values into two copies that
        // silently drifted.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m4-gates.toml");
        let gates = load(path).expect("m4 gates file parses");
        let wa = gates.iter().find(|g| g.id == "write_amplification").expect("WA row");
        assert!(wa.passes(2.999), "under the gate passes");
        assert!(!wa.passes(3.0), "the §7 bar is `< 3×`, not `≤`");
        assert_eq!(wa.tier, "any", "a counter ratio binds on every box");
        assert!(!wa.informational, "write amplification is a STOP gate, not a dashboard");
        let zero = gates.iter().find(|g| g.id == "tiering_counters_zero").expect("zero tripwire");
        assert!(zero.passes(0.0) && !zero.passes(1.0));
    }

    #[test]
    fn parses_the_m1_gates_file() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m1-gates.toml");
        let gates = load(path).expect("m1 gates file parses");
        assert_eq!(gates.len(), 21, "the M1 rows plus the four empty-node rows");
        let shipped = gates.iter().find(|g| g.id == "shipped_speed").expect("shipped speed gate");
        assert!(shipped.passes(0.90) && !shipped.passes(0.899), "a lower bound, at least 0.90");
        assert!(!shipped.informational, "a release stops on it");
        let storm = gates.iter().find(|g| g.id == "expiry_storm_p999").expect("storm gate");
        assert!(storm.passes(1999.0) && !storm.passes(2000.0));
        let mem = gates.iter().find(|g| g.id == "memory_1x").expect("memory gate");
        assert!(mem.passes(1.0) && !mem.passes(1.01), "hardened to ≤ 1.0×");
        let fan = gates.iter().find(|g| g.id == "pubsub_fanout_p99").expect("fan-out gate");
        assert!(fan.passes(4.9) && !fan.passes(5.0));
        assert!(
            gates.iter().filter(|g| g.source.starts_with("loadgen:")).count() >= 7,
            "gate-run m1 measures the pressure rows natively"
        );
        // The empty-node rows: each threshold is the design's own bill, the
        // row a measured baseline (`informational`), never an achieved target.
        for (id, threshold, step, source) in [
            ("empty_idle_rss", 159.172, 1.0 / 256.0, "loadgen:empty_idle_rss_mib"),
            ("empty_data_dir_bytes", 128.0, 4.0, "loadgen:empty_data_dir_kib"),
            ("empty_warm_boot", 200.0, 1.0, "loadgen:empty_warm_boot_ms"),
            ("empty_idle_cpu", 5.0, 0.1, "loadgen:empty_idle_cpu_pct"),
        ] {
            let row = gates.iter().find(|g| g.id == id).unwrap_or_else(|| panic!("{id} row"));
            assert!(row.informational, "{id} starts as a measured baseline");
            assert_eq!(row.comparator, "<=", "{id}");
            assert_eq!(row.tier, "linux-reference-box", "{id}");
            assert_eq!(row.source, source, "{id}");
            assert!(row.passes(threshold), "{id} passes at its bill");
            assert!(!row.passes(threshold + step), "{id} fails one resolution step over");
        }
    }

    /// The 50 ms bar binds once, at the offered rate; the closed loop's
    /// figure is shown beside it and judges nothing (ADR-0088 D9). The other
    /// two rows of the same leg-set still bind.
    #[test]
    fn the_everysec_latency_bar_binds_at_the_offered_rate_alone() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m4.5-gates.toml");
        let gates = load(path).expect("m4.5 gates file parses");
        let row = |id: &str| gates.iter().find(|g| g.id == id).unwrap_or_else(|| panic!("{id}"));
        let bar = row("s36_max_latency_ms_offered_rate");
        assert!(!bar.informational && bar.passes(50.0) && !bar.passes(50.1));
        assert_eq!(bar.source, "s36:max_ms_offered_rate");
        assert!(row("s27_max_latency_ms").informational, "a saturated loop is disclosed");
        for id in ["s27_busy_refusals_pct", "s27_write_repeat_decay"] {
            assert!(!row(id).informational, "{id} binds");
        }
    }
}
