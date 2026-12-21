//! Where a cell is in its graceful stop, and the report of it that the
//! node's supervisor reads (ADR-0231 D3).

use std::sync::atomic::{AtomicU8, Ordering};

/// Where a cell is in its graceful stop (ADR-0231 D2): `Serving` until
/// [`ServerPlane::request_stop`]; `Draining` while connections flush and
/// close; `Quiet` once none is live — the cell still applies peers' hops
/// and waits for the assembly's [`ServerPlane::finish_stop`] (every cell
/// quiet: no client-driven hop is in flight anywhere); then the stop
/// checkpoint publishes and the final sync lands; `Drained` once nothing
/// durable is in motion.
///
/// [`ServerPlane::request_stop`]: super::ServerPlane::request_stop
/// [`ServerPlane::finish_stop`]: super::ServerPlane::finish_stop
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum StopPhase {
    Serving,
    Draining,
    Quiet,
    Drained,
}

/// One cell's last word on its stop: a byte the cell writes and its node's
/// supervisor reads, 0 until the cell has read the stop, then its
/// [`StopPhase`]'s code. A cell blocked for good leaves its last word behind,
/// so the supervisor names where it stands and waits on nothing of its. It
/// orders no other memory: its accesses are relaxed.
#[derive(Debug, Default)]
pub struct StopReport(AtomicU8);

impl StopReport {
    /// The cell's own: its phase at its read of the stop, then at each change.
    pub fn store(&self, phase: StopPhase) {
        self.0.store(Self::code(phase), Ordering::Relaxed);
    }

    /// The phase last stored; `None` where the cell has not read the stop.
    #[must_use]
    pub fn last(&self) -> Option<StopPhase> {
        let code = self.0.load(Ordering::Relaxed);
        [StopPhase::Serving, StopPhase::Draining, StopPhase::Quiet, StopPhase::Drained]
            .into_iter()
            .find(|&phase| Self::code(phase) == code)
    }

    const fn code(phase: StopPhase) -> u8 {
        match phase {
            StopPhase::Serving => 1,
            StopPhase::Draining => 2,
            StopPhase::Quiet => 3,
            StopPhase::Drained => 4,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The phase after `phase`: its match is exhaustive, so a phase added to
    /// the enum is a phase this walk must visit.
    fn next(phase: StopPhase) -> Option<StopPhase> {
        match phase {
            StopPhase::Serving => Some(StopPhase::Draining),
            StopPhase::Draining => Some(StopPhase::Quiet),
            StopPhase::Quiet => Some(StopPhase::Drained),
            StopPhase::Drained => None,
        }
    }

    #[test]
    fn a_report_reads_back_every_phase_and_none_before_the_first() {
        let report = StopReport::default();
        assert_eq!(report.last(), None, "no phase before the cell reads the stop");
        let mut phase = Some(StopPhase::Serving);
        while let Some(stored) = phase {
            report.store(stored);
            assert_eq!(report.last(), Some(stored));
            phase = next(stored);
        }
    }
}
