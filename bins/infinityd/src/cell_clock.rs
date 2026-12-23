//! A cell's clock and its wall anchor, made together (ADR-0111 D2): the one
//! place the server reads the system clock for a cell. The loop, the
//! recovery and the anchor all take this clock, so what the setup spends
//! between any two of them moves no wall time.

use inf_foundation::time::{Clock, Nanos, StdClock};

/// A cell's monotonic clock with the Unix time of its origin, internal
/// millisecond 0. A clone shares the origin.
#[derive(Clone, Debug)]
pub(crate) struct CellClock<C = StdClock> {
    clock: C,
    origin_unix_ms: u64,
}

impl CellClock {
    /// Starts the clock and reads the system clock beside it.
    pub(crate) fn start() -> CellClock {
        CellClock::anchored(StdClock::new(), || {
            #[allow(
                clippy::disallowed_methods,
                reason = "the cell's setup: the wall-clock anchor, never oracle input"
            )]
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_millis() as u64)
        })
    }
}

impl<C: Clock> CellClock<C> {
    /// Anchors `clock`'s origin: the Unix time read now, less what the clock
    /// has run since, so a wait between its start and the read is counted.
    /// The planted canary `inf_canary_anchor_wait_uncounted` takes the read
    /// for the origin's, and wall time runs ahead by the wait.
    fn anchored(clock: C, unix_now_ms: impl FnOnce() -> u64) -> CellClock<C> {
        let read_ms = unix_now_ms();
        let run_ms =
            if cfg!(inf_canary_anchor_wait_uncounted) { 0 } else { clock.now().as_millis() };
        CellClock { clock, origin_unix_ms: read_ms.saturating_sub(run_ms) }
    }

    /// The anchor `(internal ms, Unix ms)` of the clock's origin.
    pub(crate) fn wall_anchor(&self) -> (u64, u64) {
        (0, self.origin_unix_ms)
    }
}

impl<C: Clock> Clock for CellClock<C> {
    #[inline]
    fn now(&self) -> Nanos {
        self.clock.now()
    }
}

#[cfg(test)]
mod tests {
    use inf_foundation::time::VirtualClock;

    use super::*;

    /// The clock has run 7 s when the Unix time is read, as when a setup
    /// stands between the two: the anchor maps the clock's instant to the
    /// Unix time read at it, and so every later one.
    #[test]
    fn a_wait_between_the_clock_and_its_anchor_moves_no_wall_time() {
        const WAIT_MS: u64 = 7_000;
        const UNIX_MS: u64 = 1_757_000_000_000;
        let started = VirtualClock::new(Nanos::from_millis(WAIT_MS));
        let cell = CellClock::anchored(started, || UNIX_MS);
        let (internal_ms, unix_ms) = cell.wall_anchor();
        let wall_ms = cell.now().as_millis() - internal_ms + unix_ms;
        assert_eq!(wall_ms, UNIX_MS, "a cell's wall time is Unix time, whatever the wait");
        assert_eq!(internal_ms, 0, "the anchor sits at the clock's origin");
    }
}
