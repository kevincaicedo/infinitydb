//! `m45-dispatch-pair`: the pump's two dispatch paths held equal (ADR-0258
//! D3, D4). A seed's shapes run twice each, one path forced on every cell a
//! run: the bytes its clients wrote and read, its apply trace and its state
//! must be equal. Each short leg must have sent by the short path, and each
//! whose pairs run out of credits must have handed over a paced attempt.

use crate::dispatch_path::{DispatchPath, Left, forced};
use crate::driver::{Fold, SeedReport, SimSeconds, Verdict, Violations};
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
    /// Whether its pairs run out of credits under commands of the short path. A
    /// durable node's fill none: most of its commands are a named namespace's,
    /// which the long path sends.
    fn paces(self) -> bool {
        match self {
            Shape::Mixed | Shape::Surface | Shape::Pushed | Shape::Streams => true,
            Shape::Durable => false,
        }
    }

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
    /// What the clients of one leg of each pair read.
    pub bytes_read: u64,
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
        [self.bytes_read, self.sent, self.paced]
    }
}

/// What a pair adds to its seed's report. [`judge`] alone gives one, so a
/// pair that is counted was judged.
struct Judged {
    /// What the clients left, and the short leg's dispatches.
    left: Left,
    trace: u64,
    state: u64,
}

/// Names each reading in which a pair's legs differ, and each that shows
/// nothing, beside what the legs' own oracles found.
fn judge(shape: Shape, long: Leg, short: Leg, violations: &mut Violations) -> Judged {
    for (what, long, short) in [
        ("pair.clients", long.left.clients.value(), short.left.clients.value()),
        ("pair.bytes_read", long.left.bytes_read, short.left.bytes_read),
        ("pair.trace", long.trace, short.trace),
        ("pair.state", long.state, short.state),
        ("pair.long_leg_took_the_short_path", long.left.short.sent, 0),
    ] {
        if long != short {
            let rest = format!("{shape:?}: {long:#x} on the long path, {short:#x} on the short");
            violations.push_named(what, rest);
        }
    }
    for (what, count, owed) in [
        ("byte read by a client", long.left.bytes_read, true),
        ("command sent by the short path", short.left.short.sent, true),
        ("short attempt paced", short.left.short.paced, shape.paces()),
    ] {
        if owed && count == 0 {
            violations.push_named("pair.VACUOUS", format!("{shape:?}: no {what}"));
        }
    }
    let left = Left { short: short.left.short, ..long.left };
    let judged = Judged { left, trace: long.trace, state: long.state };
    for leg in [long, short] {
        if leg.left.astray > 0 {
            let astray = leg.left.astray;
            violations.push_named("pair.astray", format!("{shape:?}: {astray} planes of a leg"));
        }
        if leg.stalled {
            violations.push_named("pair.stalled", format!("{shape:?}: a leg stalled"));
        }
        violations.extend(leg.violations);
    }
    judged
}

/// Runs each shape of `seed` on both paths and holds the legs equal.
pub fn run_dispatch_pair_scenario(seed: u64) -> DispatchPairReport {
    let (mut trace, mut state) = (StateHash::default(), StateHash::default());
    let mut violations = Violations::new();
    let (mut bytes_read, mut sent, mut paced) = (0, 0, 0);
    for shape in SHAPES {
        let [long, short] = [DispatchPath::Long, DispatchPath::Short].map(|p| shape.run(seed, p));
        let pair = judge(shape, long, short, &mut violations);
        trace.number(b"clients", pair.left.clients.value());
        trace.number(b"trace", pair.trace);
        state.number(b"state", pair.state);
        bytes_read += pair.left.bytes_read;
        sent += pair.left.short.sent;
        paced += pair.left.short.paced;
    }
    let (trace_hash, state_hash) = (trace.value(), state.value());
    DispatchPairReport { trace_hash, state_hash, violations, bytes_read, sent, paced }
}

/// A shard's coverage.
#[derive(Default)]
pub struct DispatchPairFold {
    seeds: u64,
    bytes_read: u64,
    sent: u64,
    paced: u64,
}

impl Fold for DispatchPairFold {
    type Report = DispatchPairReport;

    fn absorb(&mut self, report: &DispatchPairReport) {
        self.seeds += 1;
        self.bytes_read += report.bytes_read;
        self.sent += report.sent;
        self.paced += report.paced;
    }

    fn coverage(&self) -> String {
        let Self { seeds, bytes_read, sent, paced } = self;
        format!(
            "{} pairs of {seeds} seeds, {bytes_read} bytes read a leg, {sent} commands sent \
             by the short path, {paced} paced and handed over",
            seeds * SHAPES.len() as u64
        )
    }

    fn manifest_tail(&self) -> String {
        let Self { bytes_read, sent, paced, .. } = self;
        format!("bytes_read={bytes_read} short_sent={sent} short_paced={paced}")
    }

    /// Each seed judges its own liveness.
    fn shard_end_clauses(&self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use inf_server::ShortDispatches;

    use super::*;

    /// A leg that read, and on the short path sent by it.
    fn leg(path: DispatchPath) -> Leg {
        let (sent, paced) = if path == DispatchPath::Short { (3, 1) } else { (0, 0) };
        let short = ShortDispatches { sent, paced };
        let left = Left { clients: StateHash::default(), bytes_read: 5, astray: 0, short };
        Leg { left, trace: 1, state: 2, violations: Violations::new(), stalled: false }
    }

    /// Each reading of a pair is judged by its own name, so a pair whose legs differ in one goes
    /// red by it alone.
    #[test]
    fn each_difference_of_a_pair_is_named() {
        type Change = fn(&mut Leg, &mut Leg);
        let changes: [(&str, Change); 13] = [
            ("", |_, _| {}),
            ("pair.clients: ", |_, short| short.left.clients.number(b"net", 1)),
            ("pair.bytes_read: ", |_, short| short.left.bytes_read = 4),
            ("pair.trace: ", |_, short| short.trace = 0),
            ("pair.state: ", |_, short| short.state = 0),
            ("pair.long_leg_took_the_short_path: ", |long, _| long.left.short.sent = 1),
            ("pair.VACUOUS: Mixed: no byte", |long, short| {
                (long.left.bytes_read, short.left.bytes_read) = (0, 0);
            }),
            ("pair.VACUOUS: Mixed: no command", |_, short| short.left.short.sent = 0),
            ("pair.VACUOUS: Mixed: no short attempt", |_, short| short.left.short.paced = 0),
            ("pair.astray: ", |long, _| long.left.astray = 1),
            ("pair.astray: ", |_, short| short.left.astray = 2),
            ("pair.stalled: ", |_, short| short.stalled = true),
            ("own: ", |long, _| long.violations.push_named("own", String::new())),
        ];
        for (name, change) in changes {
            let [mut long, mut short] = [leg(DispatchPath::Long), leg(DispatchPath::Short)];
            change(&mut long, &mut short);
            let mut violations = Violations::new();
            let counted = (short.left.short.sent, long.trace, long.state);
            let judged = judge(Shape::Mixed, long, short, &mut violations);
            assert_eq!((judged.left.short.sent, judged.trace, judged.state), counted, "{name}");
            let named = violations.join("\n");
            assert!(named.starts_with(name) && !named.contains('\n'), "{name}: {named}");
            assert_eq!(named.is_empty(), name.is_empty(), "{name}");
        }
    }

    /// Each shape whose pairs run out of credits owes a paced attempt of its own, so that no
    /// other's stands for it.
    #[test]
    fn each_shape_owes_its_own_paced_attempt() {
        let green = SHAPES.map(|shape| {
            let [long, mut short] = [leg(DispatchPath::Long), leg(DispatchPath::Short)];
            short.left.short.paced = 0;
            let mut violations = Violations::new();
            let _ = judge(shape, long, short, &mut violations);
            (shape, violations.is_empty())
        });
        assert_eq!(green, SHAPES.map(|shape| (shape, shape == Shape::Durable)));
    }

    /// A shard's line adds its seeds up.
    #[test]
    fn a_shard_adds_its_seeds_up() {
        let mut fold = DispatchPairFold::default();
        for (bytes_read, sent, paced) in [(1, 20, 300), (4, 50, 600)] {
            let (trace_hash, state_hash, violations) = (0, 0, Violations::new());
            fold.absorb(&DispatchPairReport {
                trace_hash,
                state_hash,
                violations,
                bytes_read,
                sent,
                paced,
            });
        }
        assert_eq!(
            fold.coverage(),
            "10 pairs of 2 seeds, 5 bytes read a leg, 70 commands sent by the short path, 900 \
             paced and handed over"
        );
    }

    /// Both paths leave the same histories, each engaged (ADR-0258 D3).
    #[test]
    fn a_seed_s_two_paths_leave_one_history() {
        for seed in [0xC0FFEE, 7] {
            let report = run_dispatch_pair_scenario(seed);
            assert!(report.violations.is_empty(), "{seed:#x}: {}", report.violations.join("\n"));
            assert!(report.readings().iter().all(|&count| count > 0), "VACUOUS: {seed:#x}");
        }
    }
}
