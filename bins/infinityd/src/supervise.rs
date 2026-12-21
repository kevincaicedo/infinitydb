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
//! lock a cell can hold but the allocator's.

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use inf_foundation::CellId;
use inf_server::limits::{STOP_GRACE_MS, STOP_LINE_WAIT_MS};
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
    loop {
        // No join: a finished thread's join still waits for its thread-local
        // destructors, and its value says nothing its type does not.
        let poll = Poll {
            cells_ended: cells.iter().all(JoinHandle::is_finished),
            stop_asked: stop.asked.load(Ordering::Acquire),
            now: now(),
        };
        let line_wait = poll.now + Duration::from_millis(STOP_LINE_WAIT_MS);
        match watch.step(poll, timeout) {
            Next::Keep(next) => watch = next,
            Next::Clean { bound } => {
                let line = format!("infinityd: clean stop ({} cells)", cells.len());
                let until = bound.map_or(line_wait, |bound| bound.max(line_wait));
                end_node(0, line, until);
            }
            Next::BoundPassed => {
                let left = (0..).zip(&cells).filter(|(_, thread)| !thread.is_finished());
                let left = left.map(|(cell, _)| (cell, (stop.last_report)(CellId(cell))));
                end_node(1, bound_line(stop.timeout_ms, left), line_wait);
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

/// Where the supervisor is. Ended is no state: [`end_node`] does not return.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Watch {
    /// No stop read.
    Watching,
    /// The stop was read. `bound` is the node's: the timeout and the grace
    /// from that read, `None` where the instant overflows, a stop the
    /// operator gave no end.
    Stopping { bound: Option<Instant> },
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
    /// The bound passed with a cell's thread alive.
    BoundPassed,
}

impl Watch {
    /// One poll. A stop read and an end in the same poll are both taken, and
    /// an end and the bound in the same poll are an end.
    fn step(self, poll: Poll, timeout: Duration) -> Next {
        let watch = match self {
            Watch::Watching if poll.stop_asked => {
                let grace = Duration::from_millis(STOP_GRACE_MS);
                let due = poll.now.checked_add(timeout);
                Watch::Stopping { bound: due.and_then(|due| due.checked_add(grace)) }
            }
            Watch::Watching | Watch::Stopping { .. } => self,
        };
        let bound = match watch {
            Watch::Watching => None,
            Watch::Stopping { bound } => bound,
        };
        if poll.cells_ended {
            return Next::Clean { bound };
        }
        // Canary `inf_canary_stop_bound_never`: the bound ends nothing.
        if bound.is_some_and(|bound| poll.now > bound) && !cfg!(inf_canary_stop_bound_never) {
            return Next::BoundPassed;
        }
        Next::Keep(watch)
    }
}

/// The line of a node its bound ends: each cell not ended, with its last
/// report. A cell's hold is not in it: a cell that still runs names its own.
fn bound_line(timeout_ms: u64, left: impl Iterator<Item = (u16, Option<StopPhase>)>) -> String {
    let mut line = format!(
        "infinityd: stop bound passed: {timeout_ms} ms and {STOP_GRACE_MS} ms of grace; not ended:"
    );
    let mut separator = "";
    for (cell, last) in left {
        let _ = match last {
            None => write!(line, "{separator} cell {cell} (has not read the stop)"),
            Some(phase) => write!(line, "{separator} cell {cell} (last reported {phase:?})"),
        };
        separator = ",";
    }
    line
}

/// Ends the node with `status`, whatever its other threads do. `line` is
/// written by a thread of its own, since standard error can be a pipe nobody
/// reads, under a lock a blocked thread holds: it is waited for until `until`,
/// then given up. A refused thread loses the line, never the exit.
fn end_node(status: i32, mut line: String, until: Instant) -> ! {
    line.push('\n');
    let print = move || {
        let _ = std::io::stderr().write_all(line.as_bytes());
    };
    // Canary: the line is written here, so a full pipe holds the exit.
    if cfg!(inf_canary_stop_line_on_main) {
        print();
        inf_runtime::signal::end_process(status);
    }
    let (said, heard) = std::sync::mpsc::sync_channel(1);
    let spawned = std::thread::Builder::new().name("stop-line".to_owned()).spawn(move || {
        print();
        let _ = said.send(());
    });
    if spawned.is_ok() {
        let _ = heard.recv_timeout(until.saturating_duration_since(now()));
    }
    inf_runtime::signal::end_process(status)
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
        let stopping = Watch::Stopping { bound };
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
        assert_eq!(stopping.step(poll(asked, past, true, false), TIMEOUT), Next::BoundPassed);
        // An end wins over the bound in the same poll.
        for after in [Duration::ZERO, past] {
            let ended = poll(asked, after, true, true);
            assert_eq!(stopping.step(ended, TIMEOUT), Next::Clean { bound }, "{after:?}");
        }

        // A timeout of 0 has the grace; one past the clock's range has no
        // bound, and its stop still ends with its cells.
        let grace_alone = Watch::Stopping { bound: Some(asked + GRACE) };
        assert_eq!(Watch::Watching.step(read, Duration::ZERO), Next::Keep(grace_alone));
        let unbounded = Watch::Stopping { bound: None };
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
        let left = [(0, None), (3, Some(StopPhase::Drained))];
        let line = bound_line(10_000, left.into_iter());
        assert_eq!(
            line,
            "infinityd: stop bound passed: 10000 ms and 5000 ms of grace; not ended: cell 0 (has \
             not read the stop), cell 3 (last reported Drained)"
        );
        assert!(!line.contains("stop drain timed out"));
        assert!(!line.contains("held by"));
    }
}
