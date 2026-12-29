//! What the ambient life reads after every scheduler step: the strikes, each
//! cell's copy of each index, and the counters a sound node leaves at 0. A
//! line is legal, and a copy may stop, only by what this saw: a cell's own stop
//! by a strike of the steps that read holds, a mark's park by the park of the
//! cell the mark names.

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

    /// Parked by its own `cause`.
    fn parked_for(self, cause: StopCause) -> bool {
        self.state == Some(AttachState::Parked(ParkedBy::Stop(cause)))
    }

    /// Whether it is `before`, in its state then.
    fn stands(self, before: Option<IndexCopy>) -> bool {
        before.is_some_and(|b| {
            (b.id, b.generation, b.state) == (self.id, self.generation, self.state)
        })
    }
}

/// A copy that stopped since the read before.
type Stop = (usize, &'static str, IndexCopy);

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
    /// The last step read: a strike of a later one is a cause in the next read.
    read_at: u64,
    /// The builds a cell parked for its own measure or shortage since the
    /// node booted: a stop mark names its cell and one of them.
    parks: Vec<(usize, IndexId, u64)>,
    /// The names of which some cell may have asked its own rebuild since the
    /// round began: a copy of each was vetoed.
    vetoed: BTreeSet<&'static str>,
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
            read_at: 0,
            parks: Vec::new(),
            vetoed: BTreeSet::new(),
            struck: BTreeSet::new(),
            counted: false,
        }
    }

    /// A round begins: nothing before it is a cause in it.
    pub(super) fn begin_round(&mut self) {
        self.strikes.begin_round();
        self.vetoed.clear();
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
        self.read(step, node, violations);
        stopped.is_some()
    }

    /// The first read of a node that booted in the steps `(since, step]`,
    /// which nothing read: a strike of any is a cause here. What it vetoed may
    /// have been rebuilt since.
    pub(super) fn booted(
        &mut self,
        (since, step): (u64, u64),
        node: &Node,
        violations: &mut Violations,
    ) {
        self.read_at = since;
        if self.strikes.degraded_after(since) {
            self.vetoed.extend(NAMES);
        }
        self.read(step, node, violations);
    }

    fn read(&mut self, step: u64, node: &Node, violations: &mut Violations) {
        if let Some(point) = self.strikes.take_outlived() {
            violations.push_named("amb-line", format!("{point} struck, and the node goes on"));
        }
        let mut stops = Vec::new();
        for cell in 0..node.nets.len() {
            self.cell(step, cell, node, &mut stops);
            self.counters(cell, node, violations);
        }
        let after = std::mem::replace(&mut self.read_at, step);
        self.causes(after, &stops, violations);
    }

    /// One cell's copies, those that stopped since the last read into `stops`.
    fn cell(&mut self, step: u64, cell: usize, node: &Node, stops: &mut Vec<Stop>) {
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
            if copy.stopped() && !copy.stands(before) {
                stops.push((cell, name, copy));
            }
        }
    }

    /// `amb-cause`: each stop has its cause. One cell's own stops spend a
    /// strike that fell after step `after`; a mark's park needs the park of the
    /// cell the mark names, of that generation.
    fn causes(&mut self, after: u64, stops: &[Stop], violations: &mut Violations) {
        for &(cell, name, copy) in stops {
            if copy.parked_for(StopCause::OwnMeasure) || copy.parked_for(StopCause::Shortage) {
                self.parks.push((cell, copy.id, copy.generation));
            }
            if matches!(copy.state, Some(AttachState::Vetoed(_))) {
                self.vetoed.insert(name);
            }
        }
        let mut own: BTreeMap<usize, Vec<(&str, IndexCopy)>> = BTreeMap::new();
        for &(cell, name, copy) in stops {
            let Some(AttachState::Parked(ParkedBy::Mark(by))) = copy.state else {
                own.entry(cell).or_default().push((name, copy));
                continue;
            };
            let named = (usize::from(by.0), copy.id, copy.generation);
            if !self.parks.contains(&named) {
                let text = format!("cell {cell}'s {name} is parked by a mark of no park: {copy:?}");
                violations.push_named("amb-cause", text);
            }
        }
        for (cell, copies) in own {
            let builds = copies.iter().all(|(_, copy)| copy.parked_for(StopCause::Shortage));
            if !self.strikes.stops(builds, after) {
                let text =
                    format!("cell {cell} stopped with no strike left of its step: {copies:?}");
                violations.push_named("amb-cause", text);
            }
        }
    }

    /// `amb-cause` where a counter of a defect moved.
    fn counters(&mut self, cell: usize, node: &Node, violations: &mut Violations) {
        let counters = node.plane(cell).keyspace().idx_counters_total();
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

    /// Whether some cell may have asked `name`'s rebuild itself in this round.
    pub(super) fn rebuilds_itself(&self, name: &str) -> bool {
        self.vetoed.contains(name)
    }

    pub(super) fn met_refusal(&self, cell: usize, name: &'static str) -> bool {
        self.struck.contains(&(cell, name))
    }

    /// The node is gone: no copy stands, and none that a boot reads was seen
    /// to move by a verb.
    pub(super) fn node_gone(&mut self) {
        self.copies.clear();
        self.struck.clear();
        self.parks.clear();
        self.stopped = None;
    }
}
