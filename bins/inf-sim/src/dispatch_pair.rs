//! `m45-dispatch-pair`: the pump's two dispatch paths held equal (ADR-0258
//! D3, D4). A seed's shapes run twice each, one path forced on every cell a
//! run: the bytes its clients wrote and read, its apply trace and its state
//! must be equal, and the short leg must have sent by the short path and
//! handed over a paced attempt, in the seed's shapes together.

use crate::dispatch_path::{DispatchPath, Left, forced};
use crate::driver::{Clause, Fold, SeedReport, SimSeconds, Verdict, Violations};
use crate::harness::{Scenario, run_scenario, scenario_mesh};
use crate::{DurableScenario, PubTarget, run_durable_scenario};

/// What a seed runs on each path.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Shape {
    /// Pipelines of a mixed and hostile vocabulary over pairs of few credits,
    /// so that short attempts are paced.
    Mixed,
    /// The same with named namespaces, node-wide commands and their audits.
    Surface,
    /// Publishers beside subscribers, whose legs share the pairs.
    Pushed,
    /// A durable node, cut and booted again.
    Durable,
    /// Documents, whose replies may be streams.
    Documents,
}

const SHAPES: [Shape; 5] =
    [Shape::Mixed, Shape::Surface, Shape::Pushed, Shape::Durable, Shape::Documents];

/// The data credits of a pair in the memory shapes: a window that the
/// pipelines below fill.
const PAIR_CREDITS: u32 = 8;

/// One run on one path.
struct Leg {
    left: Left,
    trace: u64,
    state: u64,
    commands: u64,
    violations: Violations,
    stalled: bool,
    seconds: SimSeconds,
}

impl Shape {
    fn run(self, seed: u64, path: DispatchPath) -> Leg {
        match self {
            Shape::Mixed => memory(path, &pipelined(Scenario::m0_adversarial(seed), 2_000)),
            Shape::Surface => {
                let surface = pipelined(Scenario::m0_surface(seed), 2_000);
                memory(path, &Scenario { audit_every: 500, ..surface })
            }
            Shape::Pushed => {
                let pushed = Scenario::m1_pub_cross(seed, PubTarget::Others);
                memory(path, &Scenario { commands: 2_000, ..pushed })
            }
            Shape::Durable => durable(path, &DurableScenario::m2_durable(seed)),
            Shape::Documents => durable(path, &DurableScenario::m3_document(seed)),
        }
    }
}

fn pipelined(base: Scenario, commands: u64) -> Scenario {
    let fabric = scenario_mesh(1_024, PAIR_CREDITS);
    let (connections, pipelined_every, pipeline_window) = (16, 1, 16);
    Scenario { fabric, commands, connections, pipelined_every, pipeline_window, ..base }
}

fn memory(path: DispatchPath, scenario: &Scenario) -> Leg {
    let (report, left) = forced(path, || run_scenario(scenario));
    let seconds = report.sim_seconds().expect("a memory run is timed");
    Leg {
        left,
        trace: report.trace_hash,
        state: report.state_hash,
        commands: report.commands_done,
        stalled: report.stalled,
        violations: report.oracle_violations,
        seconds,
    }
}

fn durable(path: DispatchPath, scenario: &DurableScenario) -> Leg {
    let (report, left) = forced(path, || run_durable_scenario(scenario));
    let seconds = report.sim_seconds().expect("a durable run is timed");
    Leg {
        left,
        trace: report.trace_hash,
        state: report.state_hash,
        commands: report.commands_done,
        stalled: report.stalled,
        violations: report.violations,
        seconds,
    }
}

/// One seed's pairs.
#[derive(Debug)]
pub struct DispatchPairReport {
    trace_hash: u64,
    state_hash: u64,
    violations: Violations,
    seconds: SimSeconds,
    /// Commands the clients of one leg of each pair were answered.
    pub commands: u64,
    pub client_bytes: u64,
    /// The short legs' commands sent by the short path, and attempts that
    /// were paced and handed over to the long one.
    pub sent: u64,
    pub paced: u64,
}

impl SeedReport for DispatchPairReport {
    type Readings = [u64; 4];

    fn trace_hash(&self) -> u64 {
        self.trace_hash
    }
    fn state_hash(&self) -> u64 {
        self.state_hash
    }
    fn verdict(&self) -> Verdict {
        Verdict::judge(self.violations.is_empty(), false, &self.violations)
    }
    fn violations(&self) -> &Violations {
        &self.violations
    }
    fn trace(&self) -> Option<&[u8]> {
        None
    }
    fn sim_seconds(&self) -> Option<SimSeconds> {
        Some(self.seconds)
    }
    fn readings(&self) -> [u64; 4] {
        [self.commands, self.client_bytes, self.sent, self.paced]
    }
}

/// Runs each shape of `seed` on both paths and holds the legs equal.
pub fn run_dispatch_pair_scenario(seed: u64) -> DispatchPairReport {
    let mut hashes = [crate::state::StateHash::default(); 2];
    let mut report = DispatchPairReport {
        trace_hash: 0,
        state_hash: 0,
        violations: Violations::new(),
        seconds: SimSeconds { seconds: 0.0, published: 0, delivered: 0 },
        commands: 0,
        client_bytes: 0,
        sent: 0,
        paced: 0,
    };
    for shape in SHAPES {
        let [long, short] = [DispatchPath::Long, DispatchPath::Short].map(|p| shape.run(seed, p));
        for (what, long, short) in [
            ("pair.clients", long.left.clients.value(), short.left.clients.value()),
            ("pair.client_bytes", long.left.client_bytes, short.left.client_bytes),
            ("pair.trace", long.trace, short.trace),
            ("pair.state", long.state, short.state),
            ("pair.commands", long.commands, short.commands),
            ("pair.long_leg_took_the_short_path", long.left.short.sent, 0),
        ] {
            if long != short {
                let rest =
                    format!(": {shape:?}: {long:#x} on the long path, {short:#x} on the short");
                report.violations.push_named(what, rest);
            }
        }
        if long.left.client_bytes == 0 {
            report.violations.push_named("pair.vacuous", format!(": {shape:?}: no byte recorded"));
        }
        hashes[0].number(b"clients", long.left.clients.value());
        hashes[0].number(b"trace", long.trace);
        hashes[1].number(b"state", long.state);
        report.commands += long.commands;
        report.client_bytes += long.left.client_bytes;
        report.sent += short.left.short.sent;
        report.paced += short.left.short.paced;
        for leg in [long, short] {
            if leg.stalled {
                report.violations.push(Clause::here(), format!("{shape:?}: a leg stalled"));
            }
            report.violations.extend(leg.violations);
            report.seconds.seconds += leg.seconds.seconds;
            report.seconds.published += leg.seconds.published;
            report.seconds.delivered += leg.seconds.delivered;
        }
    }
    for (what, count) in [("a command sent", report.sent), ("a paced attempt", report.paced)] {
        if count == 0 {
            let text = format!("VACUOUS: the seed's short legs hold no trace of {what}");
            report.violations.push(Clause::here(), text);
        }
    }
    [report.trace_hash, report.state_hash] = hashes.map(crate::state::StateHash::value);
    report
}

/// A shard's coverage.
#[derive(Default)]
pub struct DispatchPairFold {
    seeds: u64,
    commands: u64,
    client_bytes: u64,
    sent: u64,
    paced: u64,
}

impl Fold for DispatchPairFold {
    type Report = DispatchPairReport;

    fn absorb(&mut self, report: &DispatchPairReport) {
        self.seeds += 1;
        self.commands += report.commands;
        self.client_bytes += report.client_bytes;
        self.sent += report.sent;
        self.paced += report.paced;
    }

    fn coverage(&self) -> String {
        let Self { seeds, commands, client_bytes, sent, paced } = self;
        format!(
            "{} pairs of {seeds} seeds, {commands} commands and {client_bytes} client bytes a leg, \
             {sent} sent by the short path, {paced} paced and handed over",
            seeds * SHAPES.len() as u64
        )
    }

    fn manifest_tail(&self) -> String {
        let Self { commands, client_bytes, sent, paced, .. } = self;
        format!(
            "commands={commands} client_bytes={client_bytes} short_sent={sent} short_paced={paced}"
        )
    }

    /// Each seed judges its own liveness.
    fn shard_end_clauses(&self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both paths leave the same histories, each engaged (ADR-0258 D3).
    #[test]
    fn a_seed_s_two_paths_leave_one_history() {
        for seed in [0xC0FFEE, 7] {
            let report = run_dispatch_pair_scenario(seed);
            assert!(report.violations.is_empty(), "{seed:#x}: {}", report.violations.join("\n"));
        }
    }
}
