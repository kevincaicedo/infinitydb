//! The node's supervisor: `main`'s last call, the process gauges' owner and
//! the holder of the stop's bound (ADR-0231 D3).
//!
//! A cell reads `--shutdown-timeout-ms` in its own loop, so a cell blocked
//! outside it, or drained and blocked, never ends the node. The supervisor
//! does: it counts the timeout and `STOP_GRACE_MS` from its own read of the
//! stop, then ends the process.
//!
//! [`supervise`] takes the cells' spawns and returns `!`: no statement of
//! `main` stands between a spawn and the poll, and one after it is
//! unreachable code. No step of it waits on a cell, on a destructor, or on a
//! lock a cell can hold but the allocator's: its last line is the writer
//! thread's (`inf_runtime::lines`), waited for and given up.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use inf_foundation::CellId;
use inf_runtime::lines::{self, LINE_WAIT};
use inf_server::limits::STOP_GRACE_MS;
use inf_server::{ProcessSampler, StopPhase};

use crate::CleanStop;

/// The time between two polls: how late the bound, and the end of a drained
/// node, can be seen.
const POLL: Duration = Duration::from_millis(100);

/// Polls between two samples of the process gauges: one a second.
const SAMPLE_POLLS: u64 = 10;

/// The stop as the supervisor reads it.
pub(crate) struct Stop<'node, R> {
    /// The signal's flag.
    pub(crate) asked: &'node AtomicBool,
    /// `--shutdown-timeout-ms`.
    pub(crate) timeout_ms: u64,
    /// A cell's last report: a read alone, so nothing here reaches a cell.
    pub(crate) last_report: R,
}

/// Spawns every cell of `cells`, a cell a `next`, then watches them until the
/// node ends: status 0 once every cell's thread has returned its
/// [`CleanStop`], 1 past the node's bound.
pub(crate) fn supervise<R: Fn(CellId) -> Option<StopPhase>>(
    mut sampler: ProcessSampler,
    stop: Stop<'_, R>,
    cells: impl Iterator<Item = JoinHandle<CleanStop>>,
) -> ! {
    let cells: Vec<JoinHandle<CleanStop>> = cells.collect();
    let timeout = Duration::from_millis(stop.timeout_ms);
    let mut watch = Watch::Watching;
    let mut polls: u64 = 0;
    let mut left: Vec<CellId> = Vec::with_capacity(cells.len());
    loop {
        // One reading of the threads is the verdict and the list: a cell that
        // ends after it is still named. No join: a finished thread's join still
        // waits for its thread-local destructors, and its value says nothing
        // its type does not.
        left.clear();
        left.extend(
            (0..).zip(&cells).filter(|(_, thread)| !thread.is_finished()).map(|(n, _)| CellId(n)),
        );
        let poll = Poll {
            cells_ended: left.is_empty(),
            stop_asked: stop.asked.load(Ordering::Acquire),
            now: now(),
        };
        match watch.step(poll, timeout) {
            Next::Keep(next) => watch = next,
            Next::Clean { bound } => {
                // What is left of the node's bound: a loaded box loses no line.
                let within =
                    bound.map_or(LINE_WAIT, |bound| bound.saturating_duration_since(poll.now));
                let line = format!("infinityd: clean stop ({} cells)", cells.len());
                lines::end(0, line, within.max(LINE_WAIT));
            }
            Next::BoundPassed { waited } => {
                let left = left.iter().map(|&cell| (cell, (stop.last_report)(cell)));
                lines::end(1, bound_line(stop.timeout_ms, waited, left), LINE_WAIT);
            }
        }
        if watch == Watch::Watching && polls.is_multiple_of(SAMPLE_POLLS) {
            sampler.sample();
        }
        polls += 1;
        #[allow(clippy::disallowed_methods, reason = "control-thread: process supervisor wait")]
        std::thread::sleep(POLL);
    }
}

/// Where the supervisor is. Ended is no state: [`lines::end`] does not return.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Watch {
    /// No stop read.
    Watching,
    /// The stop was read at `asked`. `bound` is the node's: the timeout and
    /// the grace from that read, `None` where the instant overflows, a stop
    /// the operator gave no end.
    Stopping { asked: Instant, bound: Option<Instant> },
}

/// What one poll reads.
#[derive(Clone, Copy, Debug)]
struct Poll {
    cells_ended: bool,
    stop_asked: bool,
    now: Instant,
}

/// What a poll asks of the supervisor.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    Keep(Watch),
    /// Every cell's thread has ended, which only a drained stop does.
    Clean {
        bound: Option<Instant>,
    },
    /// The bound passed with a cell's thread alive, `waited` after the stop
    /// was read.
    BoundPassed {
        waited: Duration,
    },
}

impl Watch {
    /// One poll. A stop read and an end in the same poll are both taken, and
    /// an end and the bound in the same poll are an end.
    fn step(self, poll: Poll, timeout: Duration) -> Next {
        let watch = match self {
            Watch::Watching if poll.stop_asked => {
                let grace = Duration::from_millis(STOP_GRACE_MS);
                let due = poll.now.checked_add(timeout);
                let bound = due.and_then(|due| due.checked_add(grace));
                Watch::Stopping { asked: poll.now, bound }
            }
            Watch::Watching | Watch::Stopping { .. } => self,
        };
        let (asked, bound) = match watch {
            Watch::Watching => (poll.now, None),
            Watch::Stopping { asked, bound } => (asked, bound),
        };
        if poll.cells_ended {
            return Next::Clean { bound };
        }
        // Canary `inf_canary_stop_bound_never`: the bound ends nothing.
        if bound.is_some_and(|bound| poll.now > bound) && !cfg!(inf_canary_stop_bound_never) {
            return Next::BoundPassed { waited: poll.now.duration_since(asked) };
        }
        Next::Keep(watch)
    }
}

/// The line of a node its bound ends: the time it waited, and each cell not
/// ended with its last report. A cell's hold is not in it: a cell that still
/// runs names its own.
fn bound_line(
    timeout_ms: u64,
    waited: Duration,
    left: impl Iterator<Item = (CellId, Option<StopPhase>)>,
) -> String {
    let waited_ms = waited.as_millis();
    let mut line = format!(
        "infinityd: stop bound passed: {waited_ms} ms from the stop, over {timeout_ms} ms and \
         {STOP_GRACE_MS} ms of grace; not ended:"
    );
    let mut separator = "";
    for (CellId(cell), last) in left {
        let _ = match last {
            None => write!(line, "{separator} cell {cell} (has not read the stop)"),
            Some(phase) => write!(line, "{separator} cell {cell} (last reported {phase:?})"),
        };
        separator = ",";
    }
    line
}

fn now() -> Instant {
    #[allow(
        clippy::disallowed_methods,
        reason = "the operator's wall-clock stop bound, never oracle input"
    )]
    let now = Instant::now();
    now
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_millis(10_000);
    const GRACE: Duration = Duration::from_millis(STOP_GRACE_MS);
    const ONE: Duration = Duration::from_nanos(1);

    /// A poll `after` the instant `from`.
    fn poll(from: Instant, after: Duration, stop_asked: bool, cells_ended: bool) -> Poll {
        Poll { cells_ended, stop_asked, now: from + after }
    }

    /// The table as it is drawn: state × event → next, and the edges of the
    /// bound. Every instant is injected; the first is only an origin.
    #[test]
    fn every_state_has_one_end() {
        let asked = now();
        let bound = Some(asked + TIMEOUT + GRACE);
        let stopping = Watch::Stopping { asked, bound };
        let past = TIMEOUT + GRACE + ONE;

        // Watching: nothing; the stop read; an end with and without it.
        let quiet = poll(asked, past, false, false);
        assert_eq!(Watch::Watching.step(quiet, TIMEOUT), Next::Keep(Watch::Watching));
        let read = poll(asked, Duration::ZERO, true, false);
        assert_eq!(Watch::Watching.step(read, TIMEOUT), Next::Keep(stopping));
        let read_and_ended = poll(asked, Duration::ZERO, true, true);
        assert_eq!(Watch::Watching.step(read_and_ended, TIMEOUT), Next::Clean { bound });
        let ended = poll(asked, Duration::ZERO, false, true);
        assert_eq!(Watch::Watching.step(ended, TIMEOUT), Next::Clean { bound: None });

        // Stopping: under the bound, at it, one past it. A later poll never
        // moves it.
        for after in [Duration::ZERO, TIMEOUT, TIMEOUT + ONE, TIMEOUT + GRACE] {
            let alive = poll(asked, after, true, false);
            assert_eq!(stopping.step(alive, TIMEOUT), Next::Keep(stopping), "{after:?}");
        }
        let passed = Next::BoundPassed { waited: past };
        assert_eq!(stopping.step(poll(asked, past, true, false), TIMEOUT), passed);
        // An end wins over the bound in the same poll.
        for after in [Duration::ZERO, past] {
            let ended = poll(asked, after, true, true);
            assert_eq!(stopping.step(ended, TIMEOUT), Next::Clean { bound }, "{after:?}");
        }

        // A timeout of 0 has the grace; one past the clock's range has no
        // bound, and its stop still ends with its cells.
        let grace_alone = Watch::Stopping { asked, bound: Some(asked + GRACE) };
        assert_eq!(Watch::Watching.step(read, Duration::ZERO), Next::Keep(grace_alone));
        let unbounded = Watch::Stopping { asked, bound: None };
        assert_eq!(Watch::Watching.step(read, Duration::MAX), Next::Keep(unbounded));
        let alive = poll(asked, past, true, false);
        assert_eq!(unbounded.step(alive, Duration::MAX), Next::Keep(unbounded));
        let ended = poll(asked, past, true, true);
        assert_eq!(unbounded.step(ended, Duration::MAX), Next::Clean { bound: None });
    }

    /// The line names each cell left with its last word, and neither of a
    /// cell's own words, so a reader can tell who spoke.
    #[test]
    fn the_bounds_line_names_each_cell_left() {
        let left = [(CellId(0), None), (CellId(3), Some(StopPhase::Drained))];
        let line = bound_line(10_000, Duration::from_millis(15_043), left.into_iter());
        assert_eq!(
            line,
            "infinityd: stop bound passed: 15043 ms from the stop, over 10000 ms and 5000 ms of \
             grace; not ended: cell 0 (has not read the stop), cell 3 (last reported Drained)"
        );
        assert!(!line.contains("stop drain timed out"));
        assert!(!line.contains("held by"));
    }
}
