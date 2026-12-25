//! `m45-dispatch-pair`: the pump's two dispatch paths held equal (ADR-0258
//! D3, D4). A seed's shapes run twice each, one path forced on every cell a
//! run: the bytes its clients wrote and read, its apply trace and its state
//! must be equal. Each short leg must have sent by the short path, and one of
//! a seed's must have handed over a paced attempt.

use crate::dispatch_path::{DispatchPath, Left, forced};
use crate::driver::{Clause, Fold, SeedReport, SimSeconds, Verdict, Violations};
use crate::harness::{Scenario, run_scenario, scenario_mesh};
use crate::state::StateHash;
use crate::{DurableScenario, run_durable_scenario, run_reply_keep_scenario};

/// What a seed runs on each path.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Shape {
    /// Pipelines of a mixed and hostile vocabulary over pairs of few credits,
    /// so that short attempts are paced.
    Mixed,
    /// The same with named namespaces, node-wide commands and their audits.
    Surface,
    /// The same beside subscribers and publishers, whose legs share the pairs.
    Pushed,
    /// A durable node, cut and booted again.
    Durable,
    /// Pipelines of documents that stream, each taking a stream entry.
    Streams,
}

const SHAPES: [Shape; 5] =
    [Shape::Mixed, Shape::Surface, Shape::Pushed, Shape::Durable, Shape::Streams];

/// The data credits of a pair in the memory shapes: a window that the
/// pipelines below fill.
const PAIR_CREDITS: u32 = 8;

/// One run on one path.
struct Leg {
    left: Left,
    trace: u64,
    state: u64,
    violations: Violations,
    stalled: bool,
}

impl Shape {
    fn run(self, seed: u64, path: DispatchPath) -> Leg {
        match self {
            Shape::Mixed => memory(path, Scenario::m0_adversarial(seed)),
            Shape::Surface => {
                memory(path, Scenario { audit_every: 500, ..Scenario::m0_surface(seed) })
            }
            Shape::Pushed => memory(path, Scenario::m1_cache(seed)),
            Shape::Durable => {
                let scenario = DurableScenario::m2_durable(seed);
                let (report, left) = forced(path, || run_durable_scenario(&scenario));
                let (trace, state) = (report.trace_hash, report.state_hash);
                Leg { left, trace, state, violations: report.violations, stalled: report.stalled }
            }
            Shape::Streams => {
                let (report, left) = forced(path, || run_reply_keep_scenario(seed));
                let (trace, state) = (report.trace_hash, report.state_hash);
                Leg { left, trace, state, violations: report.violations, stalled: false }
            }
        }
    }
}

/// `base` at 2,000 commands of 16 connections, each a pipeline, over narrow
/// pairs.
fn memory(path: DispatchPath, base: Scenario) -> Leg {
    let fabric = scenario_mesh(1_024, PAIR_CREDITS);
    let (commands, connections) = (2_000, 16);
    let (pipelined_every, pipeline_window) = (1, 16);
    let scenario =
        Scenario { fabric, commands, connections, pipelined_every, pipeline_window, ..base };
    let (report, left) = forced(path, || run_scenario(&scenario));
    let (trace, state) = (report.trace_hash, report.state_hash);
    Leg { left, trace, state, violations: report.oracle_violations, stalled: report.stalled }
}

/// One seed's pairs.
#[derive(Debug)]
pub struct DispatchPairReport {
    trace_hash: u64,
    state_hash: u64,
    violations: Violations,
    /// What the clients of one leg of each pair wrote and read.
    pub client_bytes: u64,
    /// The short legs' commands sent by the short path, and attempts that
    /// were paced and handed over to the long one.
    pub sent: u64,
    pub paced: u64,
}

impl SeedReport for DispatchPairReport {
    type Readings = [u64; 3];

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
        None
    }
    fn readings(&self) -> [u64; 3] {
        [self.client_bytes, self.sent, self.paced]
    }
}

/// Runs each shape of `seed` on both paths and holds the legs equal.
pub fn run_dispatch_pair_scenario(seed: u64) -> DispatchPairReport {
    let (mut trace, mut state) = (StateHash::default(), StateHash::default());
    let mut violations = Violations::new();
    let (mut client_bytes, mut sent, mut paced) = (0, 0, 0);
    for shape in SHAPES {
        let [long, short] = [DispatchPath::Long, DispatchPath::Short].map(|p| shape.run(seed, p));
        for (what, long, short) in [
            ("pair.clients", long.left.clients.value(), short.left.clients.value()),
            ("pair.client_bytes", long.left.client_bytes, short.left.client_bytes),
            ("pair.trace", long.trace, short.trace),
            ("pair.state", long.state, short.state),
            ("pair.long_leg_took_the_short_path", long.left.short.sent, 0),
        ] {
            if long != short {
                let rest =
                    format!(": {shape:?}: {long:#x} on the long path, {short:#x} on the short");
                violations.push_named(what, rest);
            }
        }
        for (what, count) in [
            ("byte of a client", long.left.client_bytes),
            ("command sent by the short path", short.left.short.sent),
        ] {
            if count == 0 {
                violations.push_named("pair.VACUOUS", format!(": {shape:?}: no {what}"));
            }
        }
        trace.number(b"clients", long.left.clients.value());
        trace.number(b"trace", long.trace);
        state.number(b"state", long.state);
        client_bytes += long.left.client_bytes;
        sent += short.left.short.sent;
        paced += short.left.short.paced;
        for leg in [long, short] {
            if leg.stalled {
                violations.push(Clause::here(), format!("{shape:?}: a leg stalled"));
            }
            violations.extend(leg.violations);
        }
    }
    if paced == 0 {
        violations.push_named("pair.VACUOUS", ": no short attempt was paced".to_owned());
    }
    let (trace_hash, state_hash) = (trace.value(), state.value());
    DispatchPairReport { trace_hash, state_hash, violations, client_bytes, sent, paced }
}

/// A shard's coverage.
#[derive(Default)]
pub struct DispatchPairFold {
    seeds: u64,
    client_bytes: u64,
    sent: u64,
    paced: u64,
}

impl Fold for DispatchPairFold {
    type Report = DispatchPairReport;

    fn absorb(&mut self, report: &DispatchPairReport) {
        self.seeds += 1;
        self.client_bytes += report.client_bytes;
        self.sent += report.sent;
        self.paced += report.paced;
    }

    fn coverage(&self) -> String {
        let Self { seeds, client_bytes, sent, paced } = self;
        format!(
            "{} pairs of {seeds} seeds, {client_bytes} client bytes a leg, {sent} commands sent \
             by the short path, {paced} paced and handed over",
            seeds * SHAPES.len() as u64
        )
    }

    fn manifest_tail(&self) -> String {
        let Self { client_bytes, sent, paced, .. } = self;
        format!("client_bytes={client_bytes} short_sent={sent} short_paced={paced}")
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
