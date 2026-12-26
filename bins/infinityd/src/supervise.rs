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
//! unreachable code. No step of it waits on another thread, on a destructor,
//! or on a lock a thread can hold, wherever that thread stopped: its last line
//! is the writer thread's (`inf_runtime::lines`), waited for and given up. The
//! allocator's lock is one of those, so from the first poll on nothing here
//! allocates or frees: the buffers of both last lines are made before it.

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
    sampler: ProcessSampler,
    stop: Stop<'_, R>,
    cells: impl Iterator<Item = JoinHandle<CleanStop>>,
) -> ! {
    let mut supervisor = Supervisor::new(sampler, stop, cells.collect());
    loop {
        if let Some(End { status, line, within }) = supervisor.poll(now()) {
            lines::end(status, line, within);
        }
        #[allow(clippy::disallowed_methods, reason = "control-thread: process supervisor wait")]
        std::thread::sleep(POLL);
    }
}

/// How the node ends: what [`lines::end`] takes.
#[derive(Debug)]
struct End {
    status: i32,
    line: String,
    within: Duration,
}

/// The supervisor between two polls, with what each of them writes into.
struct Supervisor<'node, R> {
    sampler: ProcessSampler,
    stop: Stop<'node, R>,
    cells: Vec<JoinHandle<CleanStop>>,
    watch: Watch,
    polls: u64,
    /// The cells whose thread has not ended, as this poll read them.
    left: Vec<CellId>,
    /// The line of a clean stop.
    clean: String,
    /// The buffer of [`bound_line`].
    passed: String,
}

impl<'node, R: Fn(CellId) -> Option<StopPhase>> Supervisor<'node, R> {
    fn new(
        sampler: ProcessSampler,
        stop: Stop<'node, R>,
        cells: Vec<JoinHandle<CleanStop>>,
    ) -> Supervisor<'node, R> {
        Supervisor {
            sampler,
            stop,
            watch: Watch::Watching,
            polls: 0,
            left: Vec::with_capacity(cells.len()),
            clean: with_room(format!("infinityd: clean stop ({} cells)", cells.len())),
            passed: bound_line_room(cells.len()),
            cells,
        }
    }

    /// One poll, and the node's end once it has one. It allocates and frees
    /// nothing: a thread stopped inside the allocator holds a lock of it.
    fn poll(&mut self, now: Instant) -> Option<End> {
        // One reading of the threads is the verdict and the list: a cell that
        // ends after it is still named. No join: a finished thread's join still
        // waits for its thread-local destructors, and its value says nothing
        // its type does not.
        self.left.clear();
        let cells = (0..).zip(&self.cells).filter(|(_, thread)| !thread.is_finished());
        self.left.extend(cells.map(|(cell, _)| CellId(cell)));
        let poll = Poll {
            cells_ended: self.left.is_empty(),
            stop_asked: self.stop.asked.load(Ordering::Acquire),
            now,
        };
        match self.watch.step(poll, Duration::from_millis(self.stop.timeout_ms)) {
            Next::Keep(next) => self.watch = next,
            Next::Clean { bound } => {
                // What is left of the node's bound: a loaded box loses no line.
                let within = bound.map_or(LINE_WAIT, |bound| bound.saturating_duration_since(now));
                let line = std::mem::take(&mut self.clean);
                return Some(End { status: 0, line, within: within.max(LINE_WAIT) });
            }
            Next::BoundPassed { waited } => {
                let last_report = &self.stop.last_report;
                let left = self.left.iter().map(|&cell| (cell, last_report(cell)));
                bound_line(&mut self.passed, self.stop.timeout_ms, waited, left);
                let line = std::mem::take(&mut self.passed);
                return Some(End { status: 1, line, within: LINE_WAIT });
            }
        }
        if self.watch == Watch::Watching && self.polls.is_multiple_of(SAMPLE_POLLS) {
            self.sampler.sample();
        }
        self.polls += 1;
        None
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

/// `line` with room for the newline [`lines::end`] adds.
fn with_room(mut line: String) -> String {
    line.reserve(1);
    line
}

/// A line as long as [`bound_line`]'s longest for `cells` cells, and its
/// newline: the buffer the real one is written into.
fn bound_line_room(cells: usize) -> String {
    let longest = (0..).take(cells).map(|cell| (CellId(cell), Some(StopPhase::Draining)));
    let mut line = String::new();
    bound_line(&mut line, u64::MAX, Duration::MAX, longest);
    with_room(line)
}

/// The line of a node its bound ends, in the place of what `line` held: the
/// time it waited, and each cell not ended with its last report. A cell's hold
/// is not in it: a cell that still runs names its own.
fn bound_line(
    line: &mut String,
    timeout_ms: u64,
    waited: Duration,
    left: impl Iterator<Item = (CellId, Option<StopPhase>)>,
) {
    let waited_ms = waited.as_millis();
    line.clear();
    // A `String` refuses no write.
    let _ = write!(
        line,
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
    use crate::cache_boot_tests::ALLOC;
    use StopPhase::{Drained, Draining, Quiet, Serving};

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
        let mut line = "what the buffer held".to_owned();
        bound_line(&mut line, 10_000, Duration::from_millis(15_043), left.into_iter());
        assert_eq!(
            line,
            "infinityd: stop bound passed: 15043 ms from the stop, over 10000 ms and 5000 ms of \
             grace; not ended: cell 0 (has not read the stop), cell 3 (last reported Drained)"
        );
        assert!(!line.contains("stop drain timed out"));
        assert!(!line.contains("held by"));
    }

    /// From its first poll the supervisor asks the allocator for nothing and
    /// gives it nothing back, whatever the poll finds: a thread stopped inside it
    /// for good would hold the node's bound with it. A sample of the process
    /// gauges is in the first poll, one more in the tenth after it, and none in a
    /// poll that has read the stop.
    #[test]
    fn no_poll_calls_the_allocator() {
        let calls = || (ALLOC.thread_allocations(), ALLOC.thread_freed_bytes());
        let held_cell = |_| {
            let (hold, held) = std::sync::mpsc::channel::<()>();
            let cell = std::thread::spawn(move || {
                let _ = held.recv();
                CleanStop(())
            });
            (hold, cell)
        };
        let (holds, cells): (Vec<_>, Vec<_>) = (0..3).map(held_cell).unzip();
        let sampler = ProcessSampler::default();
        let gauges = sampler.board();
        let asked = AtomicBool::new(false);
        let last_report = |CellId(cell)| (cell == 1).then_some(Draining);
        let stop = || Stop { asked: &asked, timeout_ms: 7, last_report };
        let mut alive = Supervisor::new(sampler, stop(), cells);
        let mut ended = Supervisor::new(ProcessSampler::default(), stop(), Vec::new());
        let mut late = Supervisor::new(ProcessSampler::default(), stop(), Vec::new());
        let begun = now();
        let bound = begun + Duration::from_millis(7) + GRACE;
        late.watch = Watch::Stopping { asked: begun, bound: Some(bound) };

        let before = calls();
        let mut kept = alive.poll(begun).is_none();
        let first = gauges.polls();
        (1..SAMPLE_POLLS).for_each(|_| kept &= alive.poll(begun).is_none());
        let second = gauges.polls();
        kept &= alive.poll(begun).is_none();
        let third = gauges.polls();
        asked.store(true, Ordering::Release);
        (0..SAMPLE_POLLS).for_each(|_| kept &= alive.poll(begun).is_none());
        let stopping = gauges.polls();
        let passed = alive.poll(bound + ONE);
        let clean = ended.poll(begun);
        let late = late.poll(bound + ONE);
        let after = calls();

        drop(holds);
        assert_eq!(after, before, "SUPERVISOR_ALLOCATES: (requests, bytes freed) over its polls");
        assert!(kept, "no end while the cells run and the bound has not passed");
        assert_eq!([first, second, third, stopping], [1, 1, 2, 2], "samples of the gauges");
        let named = "infinityd: stop bound passed: 5007 ms from the stop, over 7 ms and 5000 ms of \
                     grace; not ended: cell 0 (has not read the stop), cell 1 (last reported \
                     Draining), cell 2 (has not read the stop)";
        let stopped = "infinityd: clean stop (0 cells)";
        for (end, status, line, within) in [
            (passed, 1, named, LINE_WAIT),
            (clean, 0, stopped, bound - begun),
            (late, 0, stopped, LINE_WAIT),
        ] {
            let end = end.expect("an end");
            assert_eq!((end.status, end.line.as_str(), end.within), (status, line, within));
            assert!(end.line.len() < end.line.capacity(), "no room for the newline");
        }
    }

    /// Every last word of every cell fits the buffer made before the first poll,
    /// the newline too: a line that grew would call the allocator.
    #[test]
    fn the_bounds_line_never_outgrows_its_buffer() {
        let full = with_room("x".to_owned());
        assert!(full.len() < full.capacity(), "no room for the newline");
        let phases = [Serving, Draining, Quiet, Drained].map(Some);
        for last in phases.into_iter().chain([None]) {
            for cells in [1, 11, 256] {
                let mut line = bound_line_room(cells);
                let room = line.capacity();
                let left = (0..).take(cells).map(|cell| (CellId(cell), last));
                bound_line(&mut line, u64::MAX, Duration::MAX, left);
                assert!(line.len() < room, "{last:?}: no room for the newline of {cells} cells");
                assert_eq!(line.capacity(), room, "{last:?}: {cells} cells");
            }
        }
    }
}
