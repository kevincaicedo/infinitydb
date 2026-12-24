//! MAINTAIN's lap of the connection slab: every slot visited once in [`CONN_LAP_PERIOD`], a
//! slice a turn, for what no client waits on and no event brings. A turn that visited every open
//! connection for it would cost each command what is open, not what it does.

use inf_foundation::time::Nanos;

use crate::limits::{CONN_LAP_PERIOD, CONN_LAP_SLICE_MIN};

/// One slot the lap reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LapVisit {
    pub(super) index: usize,
    /// The lap ends with this visit: every slot was read since the last that did.
    pub(super) last: bool,
}

/// Where the lap stands. A turn pays in the time since the last one, for each slot; a visit costs
/// one period. So `n` slots are visited in a period whatever a turn's length, and what a turn did
/// not spend is the next one's.
#[derive(Debug, Default)]
pub(super) struct Lap {
    /// The slot the next visit reads, 0 on an empty slab.
    next: usize,
    /// What is paid in and not spent, in slot-nanoseconds: at most one lap's worth.
    credit: u64,
    /// The clock at the last turn, which paid in all of the time before it.
    paid_at: Nanos,
}

impl Lap {
    /// The turn's visits at `now` over a slab of `slots` slots, which never shrinks: those the
    /// credit pays for, at most a slice. A slab with no slot pays for none.
    pub(super) fn turn(&mut self, now: Nanos, slots: usize, mut visit: impl FnMut(LapVisit)) {
        // Neither product overflows: a period under 2^27 ns, over at most 2^24 slots.
        let since = now.0.saturating_sub(self.paid_at.0).min(CONN_LAP_PERIOD.0);
        self.paid_at = now;
        let paid = self.credit + since * slots as u64;
        self.credit = paid.min(CONN_LAP_PERIOD.0 * slots as u64);
        if self.credit < CONN_LAP_PERIOD.0 {
            return;
        }
        let slice = slots.div_ceil(8).max(CONN_LAP_SLICE_MIN);
        let visits = (self.credit / CONN_LAP_PERIOD.0).min(slice as u64);
        self.credit -= visits * CONN_LAP_PERIOD.0;
        // Canary: each turn's slice begins at the slab's first slot, so the slots past it are
        // never read, and no lap ends.
        if cfg!(inf_canary_conn_lap_restarts) {
            self.next = 0;
        }
        for _ in 0..visits {
            let index = self.next;
            debug_assert!(index < slots, "the slab shrank under its lap: {index} of {slots}");
            let last = index + 1 == slots;
            self.next = if last { 0 } else { index + 1 };
            visit(LapVisit { index, last });
        }
    }
}

#[cfg(test)]
#[path = "lap_tests.rs"]
mod lap_tests;
