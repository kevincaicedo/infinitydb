//! What the ambient life reads after every scheduler step: the strikes, each
//! cell's copy of each index, and the counters a sound node leaves at 0. A
//! line is legal, and a copy may stop, only by what this saw.

use std::collections::{BTreeMap, BTreeSet};

use inf_store::{AttachState, IndexId, IndexState, NsId, ParkedBy, StopCause};

use super::points::{Command, Strikes};
use super::verbs::NAMES;
use crate::driver::Violations;
use crate::durable::Node;

/// A cell's copy of an index, as a step left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct IndexCopy {
    pub(super) id: IndexId,
    pub(super) generation: u64,
    /// Whether its catalog record reads `Ready`.
    ready: bool,
    pub(super) state: Option<AttachState>,
    served: bool,
}

impl IndexCopy {
    /// It answers a statement: `Ready`, its tree exact, its window open.
    pub(super) fn serves(self) -> bool {
        self.ready && self.served && self.state == Some(AttachState::Converged)
    }

    pub(super) fn stopped(self) -> bool {
        self.state.is_some_and(AttachState::is_vetoed)
    }

    pub(super) fn parked(self) -> bool {
        matches!(self.state, Some(AttachState::Parked(_)))
    }

    /// Parked as a build is for its own shortage, or by the mark of the cell
    /// that was.
    fn parked_for_shortage(self) -> bool {
        use ParkedBy::{Mark, Stop};
        matches!(self.state, Some(AttachState::Parked(Mark(_) | Stop(StopCause::Shortage))))
    }
}

/// The last step each held of an index's name on some cell.
#[derive(Clone, Copy, Debug, Default)]
struct Seen {
    absent: Option<u64>,
    /// A copy that did not serve.
    closed: Option<u64>,
    /// A copy whose id or generation was not the step's before.
    moved: Option<u64>,
}

pub(crate) struct Watch {
    pub(super) strikes: Strikes,
    pub(super) ns: NsId,
    /// What is in flight in the step about to run.
    pub(super) in_flight: BTreeSet<Command>,
    /// The stopping point whose strike ended the node.
    pub(super) stopped: Option<&'static str>,
    copies: BTreeMap<(usize, &'static str), IndexCopy>,
    seen: BTreeMap<&'static str, Seen>,
    /// Copies that met a refused write since their last walk.
    struck: BTreeSet<(usize, &'static str)>,
    /// A counter that must stay 0 was named once.
    counted: bool,
}

impl Watch {
    pub(super) fn new(seed: u64, ns: NsId) -> Watch {
        Watch {
            strikes: Strikes::new(seed),
            ns,
            in_flight: BTreeSet::new(),
            stopped: None,
            copies: BTreeMap::new(),
            seen: BTreeMap::new(),
            struck: BTreeSet::new(),
            counted: false,
        }
    }

    /// Reads what `step` left; `ended` when it ended the node. Whether the
    /// writer stopped there by a strike.
    pub(crate) fn after_step(
        &mut self,
        (step, ended): (u64, bool),
        node: &Node,
        violations: &mut Violations,
    ) -> bool {
        let stopped = self.strikes.after_step(step, &self.in_flight, ended);
        self.stopped = self.stopped.or(stopped);
        for cell in 0..node.nets.len() {
            self.cell(step, cell, node, violations);
        }
        stopped.is_some()
    }

    /// One cell's copies: `amb-cause` where one stopped with no degrading
    /// strike in the round, or where a counter of a defect moved.
    fn cell(&mut self, step: u64, cell: usize, node: &Node, violations: &mut Violations) {
        let ks = node.plane(cell).keyspace();
        let registry = ks.idx_registry();
        for name in NAMES {
            let copy = registry.get(self.ns, name.as_bytes()).map(|spec| IndexCopy {
                id: spec.id,
                generation: spec.generation,
                ready: spec.state == IndexState::Ready,
                state: ks.idx_phase(self.ns, spec.id),
                served: registry.served(spec.id).unwrap_or(false),
            });
            let before = match copy {
                Some(copy) => self.copies.insert((cell, name), copy),
                None => self.copies.remove(&(cell, name)),
            };
            let named = |copy: Option<IndexCopy>| copy.map(|c| (c.id, c.generation));
            let seen = self.seen.entry(name).or_default();
            if named(copy) != named(before) {
                seen.moved = Some(step);
            }
            let Some(copy) = copy else {
                seen.absent = Some(step);
                self.struck.remove(&(cell, name));
                continue;
            };
            if !copy.serves() {
                seen.closed = Some(step);
                self.struck.remove(&(cell, name));
            }
            let was = before.is_some_and(IndexCopy::stopped);
            let served = before.is_some_and(IndexCopy::serves);
            let build = self.strikes.parked_a_build() && !served && copy.parked_for_shortage();
            if copy.stopped() && !was && !self.strikes.degraded() && !build {
                let text = format!("cell {cell}'s {name} is {:?} with no strike", copy.state);
                violations.push_named("amb-cause", text);
            }
        }
        let counters = ks.idx_counters_total();
        let defects = [
            ("stale_reads", counters.stale_reads),
            ("bracket_lost", counters.bracket_lost),
            ("attach_defects", counters.attach_defects),
            ("alias_walk_over", counters.alias_walk_over),
        ];
        for (name, count) in defects {
            if count > 0 && !self.counted {
                self.counted = true;
                violations.push_named("amb-cause", format!("cell {cell} counts {count} {name}"));
            }
        }
    }

    pub(super) fn copy(&self, cell: usize, name: &'static str) -> Option<IndexCopy> {
        self.copies.get(&(cell, name)).copied()
    }

    /// Every cell's copy of every index.
    pub(super) fn copies(&self) -> impl Iterator<Item = (usize, &'static str, IndexCopy)> {
        self.copies.iter().map(|(&(cell, name), &copy)| (cell, name, copy))
    }

    /// Whether nothing moves `name` any more: every copy serves, or one parked
    /// and none is walked, waits for its turn or asks its own rebuild.
    pub(super) fn settled(&self, name: &str) -> bool {
        let copies = || self.copies.iter().filter(|((_, of), _)| *of == name).map(|(_, copy)| copy);
        let at_rest =
            |copy: &IndexCopy| copy.parked() || copy.state == Some(AttachState::Converged);
        copies().all(|copy| copy.serves())
            || (copies().any(|copy| copy.parked()) && copies().all(at_rest))
    }

    /// Whether some cell lacked `name` at the send or after it.
    pub(super) fn absent(&self, name: &str, sent: u64) -> bool {
        self.seen.get(name).and_then(|seen| seen.absent) >= Some(sent)
    }

    /// Whether some cell's copy of `name` did not serve at the send or after.
    pub(super) fn closed(&self, name: &str, sent: u64) -> bool {
        self.seen.get(name).and_then(|seen| seen.closed) >= Some(sent)
    }

    /// Whether some cell's copy of `name` moved after the send.
    pub(super) fn moved(&self, name: &str, sent: u64) -> bool {
        self.seen.get(name).and_then(|seen| seen.moved) >= Some(sent)
    }

    /// A write of `cell`'s was refused: each tree it serves met it.
    pub(super) fn refused_write(&mut self, cell: usize) {
        let met = self.copies.iter().filter(|((at, _), copy)| *at == cell && copy.serves());
        self.struck.extend(met.map(|(&key, _)| key));
    }

    pub(super) fn met_refusal(&self, cell: usize, name: &'static str) -> bool {
        self.struck.contains(&(cell, name))
    }

    /// The node is gone: no copy stands, and none that a boot reads was seen
    /// to move by a verb.
    pub(super) fn node_gone(&mut self) {
        self.copies.clear();
        self.struck.clear();
        self.stopped = None;
    }
}
