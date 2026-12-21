//! A failed chain's class, and the pace of a held frame.

use std::io;
use std::num::NonZeroU64;

use inf_foundation::time::Nanos;

use crate::limits::ROOT_HOLD_PROBE_MS;

/// The class of a chain that failed, by its one errno.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum RootFault {
    /// The disk or a quota is full: the lane holds the frame and sends the
    /// same bytes again, at most once a pace.
    Space,
    /// Every other errno: the node stops, and nothing is sent again.
    Stop,
}

/// `EIO` on Linux and macOS: the errno the canary classes as space.
const EIO: i32 = 5;

impl RootFault {
    /// The class of `errno`. Total: the storage-exhaustion errnos are
    /// `Space`, and every other value stops, an errno nobody listed among
    /// them.
    pub(crate) fn of(errno: i32) -> RootFault {
        let planted = cfg!(inf_canary_root_stop_class_resent) && errno == EIO;
        if planted || inf_log::fs::is_storage_exhausted(&io::Error::from_raw_os_error(errno)) {
            RootFault::Space
        } else {
            RootFault::Stop
        }
    }
}

/// A space hold: a frame's chain failed for space and the frame is owed.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) struct RootHold {
    /// The errno of the chain that failed last.
    pub(crate) cause_errno: i32,
    /// The loop clock's time at the first failure.
    pub(crate) since: Nanos,
    /// Whether a probe has failed since.
    pub(crate) probe_failed: bool,
}

impl RootHold {
    /// The hold a first failure begins.
    pub(super) fn begun(cause_errno: i32, now: Nanos) -> RootHold {
        RootHold { cause_errno, since: now, probe_failed: false }
    }

    /// The hold after a probe failed: its time stands.
    pub(super) fn probe_failed(self, cause_errno: i32) -> RootHold {
        RootHold { cause_errno, since: self.since, probe_failed: true }
    }
}

/// `Checkpoint`'s rate on one budgeted axis, unrounded: `share × numerator
/// / denominator` units a second. Each term is 1 or more, so no pace
/// divides by 0.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) struct AxisRate {
    pub(crate) share: NonZeroU64,
    pub(crate) numerator: NonZeroU64,
    pub(crate) denominator: NonZeroU64,
}

impl AxisRate {
    /// The milliseconds in which the rate grants twice `charge`, rounded
    /// up: `⌈2 × 1000 × charge × denominator / (share × numerator)⌉`.
    /// Saturating: a pace past a `u64` of milliseconds is never.
    fn twice_ms(self, charge: u32) -> u64 {
        // 2¹¹ × 2³² × 2⁶⁴ and 2⁶⁴ × 2⁶⁴ are each inside a `u128`.
        let owed = 2_000 * u128::from(charge) * u128::from(self.denominator.get());
        let rate = u128::from(self.share.get()) * u128::from(self.numerator.get());
        u64::try_from(owed.div_ceil(rate)).unwrap_or(u64::MAX)
    }
}

/// `Checkpoint`'s rate on each axis, as the budget derives it. `None`: the
/// axis meters nothing and has no term in the pace.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) struct RootRates {
    pub(crate) bytes: Option<AxisRate>,
    pub(crate) ops: Option<AxisRate>,
}

/// The ops a frame's chain is charged: its write and its linked sync.
pub(super) const FRAME_OPS: u32 = 2;

/// The pace of a held frame of `frame_bytes`: the least time between two
/// of its pushes, so a held lane takes at most half the class's rate on
/// each budgeted axis.
pub(crate) fn hold_pace(frame_bytes: u32, rates: RootRates) -> Nanos {
    let bytes = rates.bytes.map_or(0, |rate| rate.twice_ms(frame_bytes));
    let ops = rates.ops.map_or(0, |rate| rate.twice_ms(FRAME_OPS));
    let pace_ms = ROOT_HOLD_PROBE_MS.max(bytes).max(ops);
    Nanos(pace_ms.saturating_mul(1_000_000))
}
