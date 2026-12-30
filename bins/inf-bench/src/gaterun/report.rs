//! Diagnostic reports preserve missing measurements and operational failures.
use std::time::SystemTime;

use super::{EnvFacts, EnvGate, Measurements, gates};
use crate::envcheck::ProbeResult;
use crate::node::RunNodes;

struct Verdicts {
    table: String,
    missing: Vec<String>,
    failed: Vec<String>,
    /// Rows that other commands read and that this run has no value of.
    others: usize,
    /// Rows this run owes and has no value of, that bind nothing.
    told_short: usize,
}

impl Verdicts {
    fn error(&self, failures: &[String]) -> Option<String> {
        let mut errors = Vec::new();
        if !self.missing.is_empty() {
            errors.push(format!("unmeasured STOP gate(s): {}", self.missing.join(", ")));
        }
        if !self.failed.is_empty() {
            errors.push(format!("binding gate(s) FAILED: {}", self.failed.join(", ")));
        }
        errors.extend_from_slice(failures);
        if errors.is_empty() { None } else { Some(errors.join("; ")) }
    }
}

fn gate_verdicts(gates: &[gates::Gate], m: &Measurements, reference_box: bool) -> Verdicts {
    let mut result = Verdicts {
        table: "\n| gate | threshold | measured | verdict |\n|---|---|---|---|\n".into(),
        missing: Vec::new(),
        failed: Vec::new(),
        others: 0,
        told_short: 0,
    };
    println!("\n== gate verdicts ==");
    for gate in gates {
        let measured = m.measured(gate.source.as_str()).filter(|v| v.is_finite());
        let (value, verdict) = match measured {
            None if !m.owes(gate) => {
                result.others += 1;
                ("—".into(), format!("not this verb's ({})", gate.reader.command()))
            }
            None if gate.informational => {
                result.told_short += 1;
                ("—".into(), "UNMEASURED (informational)".into())
            }
            None => {
                result.missing.push(format!("{} ({})", gate.id, gate.source));
                ("—".into(), "UNMEASURED STOP — INCOMPLETE".into())
            }
            Some(value) => {
                let pass = gate.passes(value);
                let tag = if pass { "PASS" } else { "FAIL" };
                let verdict = if gate.informational {
                    format!("{tag} (informational)")
                } else if gate.tier == "linux-reference-box" && !reference_box {
                    format!("{tag} (DEV-TIER, non-binding)")
                } else {
                    if !pass {
                        result.failed.push(gate.id.clone());
                    }
                    tag.into()
                };
                (format!("{value:.2}"), verdict)
            }
        };
        println!("  {:<38} {}", gate.name, verdict);
        result.table.push_str(&format!(
            "| {} | {} {} {} | {} | {} |\n",
            gate.name, gate.comparator, gate.threshold, gate.unit, value, verdict
        ));
    }
    result
}

/// A row that this run owes and did not measure, and an operational failure,
/// fail it in every tier; another command's row moves nothing (ADR-0132 A1).
/// Missing write-amplification dispositions refuse before writing any file.
pub(crate) fn finish_report(
    milestone: &str,
    gates: &[gates::Gate],
    m: &Measurements,
    env: &EnvGate,
    nodes: &RunNodes,
    artifacts_root: &str,
    header_facts: &str,
) -> Result<(), String> {
    let env = env.after_rows();
    finish(milestone, gates, m, &env, nodes, artifacts_root, header_facts)
}

/// Others beside the node after the rows fail the run; its figures are
/// written all the same. A run with `--unsafe-env` only says so.
pub(super) fn finish(
    milestone: &str,
    gates: &[gates::Gate],
    m: &Measurements,
    env: &EnvFacts,
    nodes: &RunNodes,
    artifacts_root: &str,
    header_facts: &str,
) -> Result<(), String> {
    let unreported: Vec<&str> =
        m.rows.iter().filter(|r| r.disposition.is_none()).map(|r| r.name.as_str()).collect();
    if !unreported.is_empty() {
        return Err(format!(
            "row(s) [{}] finished without a write-amplification disposition — an M4 report row \
             without WA is an invalid row (M4-S16); measure it or name why there is none",
            unreported.join(", ")
        ));
    }
    let verdicts = gate_verdicts(gates, m, nodes.reference_box);
    let (generator_report, generator_error) = m.generator_verdict(milestone);
    let mut failures = m.failures.clone();
    failures.extend(generator_error);
    let after = match &env.foreign_load_after.result {
        ProbeResult::Pass => env.foreign_load_after.detail().to_owned(),
        ProbeResult::Skipped(why) => format!("not read ({why})"),
        ProbeResult::Fail(why) => {
            if env.strict {
                failures.push(format!("the box was shared as the rows ended: {why}"));
            }
            why.clone()
        }
    };
    let error = verdicts.error(&failures);
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|e| format!("report timestamp: {e}"))?
        .as_secs();
    let mut report = format!(
        "# {} gate-run report\n\ndate: {stamp} (unix) · {header_facts}\n\
         env-check: {}\nforeign load after the rows: {after}\n{}\n\n",
        milestone.to_uppercase(),
        if env.ok { "OK" } else { "FAILED (overridden — NOT citation-grade)" },
        nodes.tier("reference-box (binding thresholds)", "dev (non-binding)"),
    );
    report.push_str(&generator_report);
    if let Some(reason) = &error {
        report.push_str(&format!("**INCOMPLETE / FAILED — NOT citation-grade**\n\n{reason}\n\n"));
    } else {
        report.push_str(&format!(
            "status: COMPLETE — every binding row this run owes is measured, {} that bind nothing \
             are not; {} of the file's {} rows are other commands' and are judged by none of \
             this\n\n",
            verdicts.told_short,
            verdicts.others,
            gates.len()
        ));
    }
    report.push_str("notes:\n");
    for note in &m.notes {
        report.push_str(&format!("- {note}\n"));
    }
    report.push_str(&verdicts.table);
    append_rows(&mut report, m);
    write_report(artifacts_root, stamp, &report, m)?;
    error.map_or(Ok(()), Err)
}

fn append_rows(report: &mut String, m: &Measurements) {
    if !m.rows.is_empty() {
        report.push_str(
            "\n## write amplification by row\n\n\
             Per namespace, worst first — never a node-wide blend (M4-S16).\n\n\
             | row | write amplification |\n|---|---|\n",
        );
        for row in &m.rows {
            let disposition = row.disposition.as_deref().unwrap_or("MISSING");
            report.push_str(&format!("| {} | {} |\n", row.name, disposition));
        }
    }
    report.push_str(&m.raw);
}

fn write_report(root: &str, stamp: u64, report: &str, m: &Measurements) -> Result<(), String> {
    let dir = format!("{root}/{stamp}-gate-run");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{dir}: {e}"))?;
    let path = format!("{dir}/report.md");
    std::fs::write(&path, report).map_err(|e| format!("{path}: {e}"))?;
    println!("\ngate-run: report written to {path}");
    for (name, body) in &m.sidecars {
        let path = format!("{dir}/{name}");
        std::fs::write(&path, body).map_err(|e| format!("{path}: {e}"))?;
        println!("gate-run: sidecar written to {path}");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
