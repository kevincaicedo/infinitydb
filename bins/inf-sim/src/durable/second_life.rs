//! The documents' second life: the node that came back from the cut patches
//! what it recovered and is cut again. Only then can a log hold a delta of a
//! later life than its document's image, which this build must not write
//! behind a dated one (ADR-0043 A1.2): every replay's findings are none.

use super::*;
use crate::document::{EquivalenceStats, equivalence_check};
use crate::driver::Clause;

/// Patches a document takes in its second life: the first logs an image of a
/// dated one, so the second is a delta behind it.
const PATCHES: usize = 3;

/// One `JSON.GET` a second life ended on, in the class that promised it.
type Acked = BTreeMap<Vec<u8>, Vec<u8>>;

/// The simulator's hands on a node, and the rng its steps draw from.
pub(super) struct Hands<'a> {
    pub(super) scenario: &'a DurableScenario,
    pub(super) rng: &'a mut SplitMix64,
    pub(super) clock: &'a Rc<VirtualClock>,
    pub(super) disk: &'a SimDisk,
    pub(super) observer: &'a TraceObserver,
}

impl Hands<'_> {
    fn call(
        &mut self,
        client: &mut MiniClient,
        node: &mut Node,
        argv: &[&[u8]],
    ) -> Result<Vec<u8>, String> {
        let step_ns_max = self.scenario.step_ns_max;
        match client.call(node, self.rng, self.clock, self.disk, step_ns_max, argv) {
            Ok(Some(reply)) => Ok(reply),
            other => Err(format!("second life: {} answered {other:?}", argv[0].escape_ascii())),
        }
    }

    /// Patches each writer's document and reads it back; `dated` counts the
    /// patches acknowledged on a document that came back with its deadline.
    fn patch(
        &mut self,
        node: &mut Node,
        writers: &[Writer],
        dated: &mut u64,
    ) -> Result<Acked, String> {
        let mut acked = Acked::new();
        let mut client = MiniClient::connect(node, 0);
        for class in [NsClass::Everysec, NsClass::Always] {
            self.call(&mut client, node, &[b"INF.NS", b"USE", class.name()])?;
            for writer in writers.iter().filter(|w| w.class == class) {
                for key in writer.ledger.keys() {
                    let ttl = self.call(&mut client, node, &[b"PTTL", key])?;
                    let has_deadline = ttl.starts_with(b":") && !ttl.starts_with(b":-");
                    for _ in 0..PATCHES {
                        let patch: [&[u8]; 4] = [b"JSON.NUMINCRBY", key, b"$.values[*]", b"1"];
                        let reply = self.call(&mut client, node, &patch)?;
                        *dated += u64::from(has_deadline && !reply.starts_with(b"-"));
                    }
                    let reply = self.call(&mut client, node, &[b"JSON.GET", key])?;
                    if class == NsClass::Always {
                        acked.insert(key.clone(), reply);
                    }
                }
            }
        }
        Ok(acked)
    }

    /// Every acknowledged document, read from the node after the second cut.
    fn audit(&mut self, node: &mut Node, acked: &Acked) -> Result<(), String> {
        let mut client = MiniClient::connect(node, 0);
        self.call(&mut client, node, &[b"INF.NS", b"USE", NsClass::Always.name()])?;
        for (key, want) in acked {
            let got = self.call(&mut client, node, &[b"JSON.GET", key])?;
            if got != *want {
                return Err(format!(
                    "DURABILITY VIOLATION seed {:#x} second life key {:?}: recovered {:?}, \
                     acknowledged {:?}",
                    self.scenario.seed,
                    key.escape_ascii().to_string(),
                    String::from_utf8_lossy(&got),
                    String::from_utf8_lossy(want)
                ));
            }
        }
        Ok(())
    }

    fn boot(&mut self) -> Result<Node, String> {
        let mut node =
            boot(self.scenario, PathBuf::from("node"), self.disk, self.clock, self.observer)
                .map_err(|err| format!("second life: the boot refused: {err}"))?;
        for _ in 0..STALL_STEPS {
            if node.ready() {
                return Ok(node);
            }
            node.step(self.rng, self.clock, self.disk, self.scenario.step_ns_max)
                .map_err(|err| format!("second life: recovery failed: {err}"))?;
        }
        Err("second life: recovery stalled".to_string())
    }

    /// The deltas the node says its images held (`INFO persistence`, ADR-0043
    /// A1.5).
    fn stale_said(&mut self, node: &mut Node) -> Result<u64, String> {
        let mut client = MiniClient::connect(node, 0);
        let info = self.call(&mut client, node, &[b"INFO", b"persistence"])?;
        let info = String::from_utf8_lossy(&info);
        let field = info.lines().find_map(|line| line.strip_prefix("doc_deltas_skipped_stale:"));
        field
            .and_then(|count| count.trim().parse().ok())
            .ok_or_else(|| format!("second life: INFO persistence without the count: {info}"))
    }

    /// What a boot's replay met that no log of this build holds.
    fn findings(&self, node: &Node, after: &str) -> Result<(), String> {
        for cell in 0..usize::from(self.scenario.cells) {
            let findings = node.plane(cell).keyspace().replay_findings().clone();
            if !findings.is_empty() {
                return Err(format!(
                    "REPLAY-FINDINGS VIOLATION seed {:#x} cell {cell} after {after}: {findings:?}",
                    self.scenario.seed
                ));
            }
        }
        Ok(())
    }

    /// The whole of it, on the node the first cut left.
    pub(super) fn run(
        &mut self,
        mut node: Node,
        writers: &[Writer],
        equivalence: &mut EquivalenceStats,
        violations: &mut Violations,
    ) -> Result<(), (Clause, String)> {
        self.findings(&node, "the first cut").map_err(|what| (Clause::here(), what))?;
        equivalence.stale_deltas_said +=
            self.stale_said(&mut node).map_err(|what| (Clause::here(), what))?;
        let dated = &mut equivalence.second_life_dated;
        let acked = self.patch(&mut node, writers, dated).map_err(|what| (Clause::here(), what))?;
        drop(node);
        self.observer.power_cut(self.disk, self.clock.now(), self.scenario.seed ^ 0x0FF5_EED3);
        let mut node = self.boot().map_err(|what| (Clause::here(), what))?;
        self.findings(&node, "the second cut").map_err(|what| (Clause::here(), what))?;
        let now = self.clock.now();
        let label = "second-life";
        equivalence_check(self.scenario, label, &node, self.disk, now, equivalence, violations);
        self.audit(&mut node, &acked).map_err(|what| (Clause::here(), what))
    }
}
