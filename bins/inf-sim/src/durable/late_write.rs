//! Why an `everysec` write was answered late, read from the engine's own
//! state. Such a write is answered when it is applied, so past
//! [`EVERYSEC_ACK_BOUND`] something held it. One hold is known and stands: a
//! crossed write waits in its origin's queue at the owner, and an inline write
//! ahead of it that finds no staging room parks that queue's pump until a
//! frame drains (ADR-0083 D1, which ADR-0255 keeps). A late write is that
//! hold's when it is in time without the steps its pump stood parked so before
//! the write was applied, and no late write is another's: any other cause is
//! red at once.
//!
//! [`STAGING_PARK`] names it. A sweep that a row of `docs/sweep-allowances.tsv`
//! allows counts and prints those (`--allow`); without it they are red, as
//! they are from the day after the row's (`scripts/run-sweep.sh`).

use inf_foundation::CellId;
use inf_foundation::time::Nanos;
use inf_store::SlotRouter;

use super::{Applied, EVERYSEC_ACK_BOUND, Node, NsClass, Writer};
use crate::driver::Clause;
use crate::durable::Violations;

/// The name a late write behind a staging park is counted under.
pub const STAGING_PARK: &str = "APPLY-STAGING-PARK";

/// How long the pump that a writer's command waits on stood parked for staging
/// room while it waited, sampled once a step.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PumpWatch {
    parked_since: Option<Nanos>,
    parked: Nanos,
    /// The command was applied: what its pump waits for now holds others.
    applied: bool,
}

impl PumpWatch {
    /// The pump as the step that ended at `now` left it.
    fn sample(&mut self, parked: bool, now: Nanos) {
        if let Some(since) = self.parked_since {
            self.parked = Nanos(self.parked.0 + now.saturating_sub(since).0);
        }
        self.parked_since = (parked && !self.applied).then_some(now);
    }

    /// How long it stood parked while the command waited to be applied.
    pub(crate) fn parked(self) -> Nanos {
        self.parked
    }
}

/// The late writes of a run that a staging park made late.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StagingParks {
    /// Whether they are counted, not red (`--allow`).
    pub allowed: bool,
    /// One line each.
    pub lates: Vec<String>,
}

impl StagingParks {
    /// Judges one `everysec` write, answered `latency` after it was sent.
    fn judge(&mut self, what: &str, latency: Nanos, parked: Nanos, red: &mut Violations) {
        if latency <= EVERYSEC_ACK_BOUND {
            return;
        }
        let bound = EVERYSEC_ACK_BOUND.as_millis();
        if latency.saturating_sub(parked) > EVERYSEC_ACK_BOUND {
            red.push(
                Clause::here(),
                format!(
                    "EVERYSEC DEFERRAL VIOLATION {what}: ack latency {} ms exceeds {bound} ms, \
                     {} ms of it behind a staging park: everysec acked behind the device",
                    latency.as_millis(),
                    parked.as_millis(),
                ),
            );
            return;
        }
        let late = format!(
            "{STAGING_PARK} {what}: ack latency {} ms exceeds {bound} ms, its pump parked for \
             staging room for {} ms of it",
            latency.as_millis(),
            parked.as_millis(),
        );
        if !self.allowed {
            red.push(Clause::here(), late.clone());
        }
        self.lates.push(late);
    }
}

/// Whether the pump at `key`'s owner that applies what cell `from` sends stands
/// parked for staging room. A key of `from` itself waits on no pump.
pub(crate) fn pump_stands_for_room(node: &Node, from: usize, key: &[u8]) -> bool {
    let cells = u16::try_from(node.cells.len()).expect("a node's cells are a u16");
    let owner = SlotRouter::new_contiguous(cells).cell_of(SlotRouter::slot_of(key));
    let from = CellId(u16::try_from(from).expect("a node's cells are a u16"));
    owner != from && node.plane(usize::from(owner.0)).ns_pump_waits_for_room_for_sim(from)
}

impl Writer {
    /// Reads the pump that this writer's command waits on, once a step and
    /// before its reply is. `applied` is what the cells applied in the step.
    pub(crate) fn watch_pump(&mut self, node: &Node, now: Nanos, applied: &[Applied]) {
        let Some(pending) = self.inflight.as_ref().filter(|_| self.class == NsClass::Everysec)
        else {
            self.pump = PumpWatch::default();
            return;
        };
        // One command of this writer is out, and no other writes its keys.
        self.pump.applied |= applied.iter().any(|one| one.argv.get(1) == Some(&pending.key));
        self.pump.sample(pump_stands_for_room(node, self.cell, &pending.key), now);
    }

    /// Judges the time the write just answered took, `parked` of it at its pump
    /// (the group-commit class's bound: an `everysec` answer is deferred, never
    /// the device's).
    pub(crate) fn judge_everysec(
        &self,
        seed: u64,
        key: &[u8],
        (latency, parked): (Nanos, Nanos),
        parks: &mut StagingParks,
        red: &mut Violations,
    ) {
        let what = format!("seed {seed:#x} writer {} key {}", self.id, key.escape_ascii());
        parks.judge(&what, latency, parked, red);
    }
}

/// The sweep's total: the writes, and the first lines of them.
#[derive(Default)]
pub struct StagingParkFold {
    lates: u64,
    seeds: u64,
    first: Vec<String>,
}

impl StagingParkFold {
    /// Lines a shard prints whole.
    const PRINTED_MAX: usize = 8;

    pub fn absorb(&mut self, parks: &StagingParks) {
        self.lates += parks.lates.len() as u64;
        self.seeds += u64::from(!parks.lates.is_empty());
        let room = Self::PRINTED_MAX - self.first.len();
        self.first.extend(parks.lates.iter().take(room).cloned());
    }

    /// The shard's lines for its reader.
    pub fn coverage(&self) -> String {
        if self.lates == 0 {
            return String::new();
        }
        let lines = self.first.join("; ");
        format!(", {STAGING_PARK} [lates:{} seeds:{}: {lines}]", self.lates, self.seeds)
    }

    pub fn manifest(&self) -> String {
        format!("staging_park_lates={} staging_park_seeds={}", self.lates, self.seeds)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{DurableReport, Pending};
    use super::*;

    const MS: u64 = 1_000_000;

    /// `latency_ms` after a pump that stood parked as `samples` says, one a
    /// millisecond, judged under the allowance or not: the red lines and the
    /// counted ones.
    fn judged(latency_ms: u64, samples: &[bool], allowed: bool) -> (Vec<String>, usize) {
        let mut watch = PumpWatch::default();
        for (at, &parked) in samples.iter().enumerate() {
            watch.sample(parked, Nanos(at as u64 * MS));
        }
        let (mut parks, mut red) = (StagingParks { allowed, lates: Vec::new() }, Violations::new());
        parks.judge("one", Nanos(latency_ms * MS), watch.parked, &mut red);
        (red.iter().map(ToString::to_string).collect(), parks.lates.len())
    }

    /// A plant of each kind. A write late by its pump's staging park is counted
    /// under the park's name, and is red by that name with no allowance; one
    /// late by anything else is red under the allowance too, a park that does
    /// not explain it beside it or not.
    #[test]
    fn a_late_write_is_its_pumps_staging_park_or_red_at_once() {
        let parked: Vec<bool> = [vec![false; 5], vec![true; 40], vec![false; 5]].concat();
        assert_eq!(judged(50, &parked, true), (vec![], 1));
        let (red, _) = judged(50, &parked, false);
        assert!(red.len() == 1 && red[0].contains(STAGING_PARK), "{red:?}");
        for (latency, samples) in [(50, &[false; 50][..]), (90, &parked), (31, &[])] {
            let (red, counted) = judged(latency, samples, true);
            assert!(red.len() == 1 && counted == 0, "{red:?}");
            assert!(red[0].contains("EVERYSEC DEFERRAL VIOLATION"), "{red:?}");
        }
        for allowed in [false, true] {
            assert_eq!(judged(30, &parked, allowed), (vec![], 0), "in time is no late write");
        }
    }

    /// A write is held by its pump until it is applied. One applied in the
    /// fifth millisecond and answered in the fiftieth waited for something else,
    /// though the pump stood parked for another command all that while.
    #[test]
    fn a_park_excuses_no_write_that_was_applied() {
        let mut watch = PumpWatch::default();
        for at in 0..50 {
            watch.applied = at >= 5;
            watch.sample(true, Nanos(at * MS));
        }
        let (mut parks, mut red) =
            (StagingParks { allowed: true, lates: Vec::new() }, Violations::new());
        parks.judge("one", Nanos(50 * MS), watch.parked, &mut red);
        let red: Vec<String> = red.iter().map(ToString::to_string).collect();
        assert!(parks.lates.is_empty(), "park-excused-an-applied-write: {:?}", parks.lates);
        assert!(red.len() == 1 && red[0].contains("EVERYSEC DEFERRAL VIOLATION"), "{red:?}");
    }

    /// The watch is of one command. A read answered from behind a parked pump
    /// leaves nothing of it, neither its parked time nor its apply, to the
    /// write its writer sends next.
    #[test]
    fn a_reads_watch_ends_with_its_reply() {
        let mut writer = Writer::new(0, 1, 3, NsClass::Everysec, 1, 1, false, 0);
        let expect = b"$-1\r\n".to_vec();
        let key = b"k:0:0".to_vec();
        writer.inflight =
            Some(Pending { key, state_after: None, expect, mutates: false, taints: false });
        let (parked_since, parked) = (Some(Nanos(40 * MS)), Nanos(40 * MS));
        writer.pump = PumpWatch { parked_since, parked, applied: true };
        let mut report = DurableReport::default();
        writer.absorb_reply(b"$-1\r\n".to_vec(), Nanos(41 * MS), 1, &mut report);
        assert!(report.violations.is_empty() && report.commands_done == 1);
        assert_eq!(writer.pump, PumpWatch::default(), "watch-carried-over");
    }

    /// The bound itself on both sides: 40 ms of park excuse 70 ms, no more.
    #[test]
    fn a_park_excuses_the_time_it_took_and_no_more() {
        let mut parked = vec![true; 40];
        parked.push(false);
        assert_eq!(judged(70, &parked, true), (vec![], 1));
        assert_eq!(judged(71, &parked, true).1, 0);
    }

    #[test]
    fn a_shard_prints_each_late_write_under_its_name() {
        let mut fold = StagingParkFold::default();
        assert_eq!(fold.coverage(), "");
        let lates = (0..9).map(|n| format!("{STAGING_PARK} {n}")).collect();
        fold.absorb(&StagingParks { allowed: true, lates });
        fold.absorb(&StagingParks::default());
        assert_eq!(fold.manifest(), "staging_park_lates=9 staging_park_seeds=1");
        assert_eq!(fold.coverage().matches(STAGING_PARK).count(), 1 + StagingParkFold::PRINTED_MAX);
    }
}
