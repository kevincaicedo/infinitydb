//! Which dispatch path each simulated cell's pump tries first (ADR-0258 D3):
//! the short one or the long one alone. A node draws one bit for each cell at
//! its boot, a restart's too, from a stream of its own derived from the
//! scenario's seed, so no other draw of the scenario moves. The pair run
//! (`dispatch_pair`) forces one path on every cell its thread builds, and
//! takes from here what the run's clients wrote and read.

use std::cell::RefCell;
use std::rc::Rc;

use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::Nanos;
use inf_log::fs::SegmentFs;
use inf_server::{PlaneObserver, ServerPlane, ShortDispatches};

use crate::net::CellNet;
use crate::state::StateHash;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum DispatchPath {
    Long,
    Short,
}

/// What a run on one forced path left.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct Left {
    /// Every byte its clients wrote and read, by connection, in the order
    /// each cell's net took and gave them.
    pub(crate) clients: StateHash,
    pub(crate) client_bytes: u64,
    pub(crate) short: ShortDispatches,
}

struct Forced {
    path: DispatchPath,
    left: Left,
}

thread_local! {
    static FORCED: RefCell<Option<Forced>> = const { RefCell::new(None) };
}

/// Sets the path of `cell`, built at the boot that stands at `booted`.
pub(crate) fn arm<O, F>(plane: &mut ServerPlane<O, F>, seed: u64, booted: Nanos, cell: u16)
where
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
{
    let path = FORCED
        .with_borrow(|forced| forced.as_ref().map(|forced| forced.path))
        .unwrap_or_else(|| drawn(seed, booted, cell));
    plane.set_deasync_dispatch(path == DispatchPath::Short);
}

fn drawn(seed: u64, booted: Nanos, cell: u16) -> DispatchPath {
    let boot = SplitMix64::new(seed ^ 0xD15A_7C40_0000).next_u64() ^ booted.0;
    match SplitMix64::new(boot ^ u64::from(cell) << 48).next_u64() & 1 {
        0 => DispatchPath::Long,
        _ => DispatchPath::Short,
    }
}

/// Whether this thread's run is one of a pair, so its nets keep a history.
pub(crate) fn is_forced() -> bool {
    FORCED.with_borrow(Option::is_some)
}

/// Runs `run` with `path` on every cell this thread builds in it.
pub(crate) fn forced<T>(path: DispatchPath, run: impl FnOnce() -> T) -> (T, Left) {
    /// Ends the forcing on an unwind too: the next seed draws its paths.
    struct Ends;
    impl Drop for Ends {
        fn drop(&mut self) {
            FORCED.set(None);
        }
    }
    let ends = Ends;
    FORCED.set(Some(Forced { path, left: Left::default() }));
    let report = run();
    let left = FORCED.with_borrow(|forced| forced.as_ref().map(|forced| forced.left));
    drop(ends);
    (report, left.expect("forced above"))
}

/// The end of a life: what its clients wrote and read, and what its planes'
/// short path did, join the pair run's.
pub(crate) fn absorb<'p, O, F>(
    nets: impl IntoIterator<Item = &'p Rc<RefCell<CellNet>>>,
    planes: impl IntoIterator<Item = &'p ServerPlane<O, F>>,
) where
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
{
    FORCED.with_borrow_mut(|forced| {
        let Some(Forced { left, .. }) = forced else { return };
        for net in nets {
            let Some(history) = net.borrow_mut().take_history() else { continue };
            left.clients.number(b"net", history.hash.value());
            left.client_bytes += history.bytes;
        }
        for plane in planes {
            let ShortDispatches { sent, paced } = plane.short_dispatches_for_sim();
            left.short.sent += sent;
            left.short.paced += paced;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Half of the cells draw each path, by the cell, the seed and the boot.
    #[test]
    fn a_boot_draws_a_path_for_each_cell() {
        let short = |seed, booted, cell| drawn(seed, Nanos(booted), cell) == DispatchPath::Short;
        let count = |draws: &mut dyn Iterator<Item = bool>| draws.filter(|&short| short).count();
        for fixed in 0..8 {
            let cells = count(&mut (0..1_000).map(|cell| short(fixed, 1, cell)));
            let seeds = count(&mut (0..1_000).map(|seed| short(seed, 1, fixed as u16)));
            let boots = count(&mut (0..1_000).map(|booted| short(fixed, booted, 0)));
            for (what, drawn) in [("cells", cells), ("seeds", seeds), ("boots", boots)] {
                assert!((400..=600).contains(&drawn), "{drawn} of 1000 {what} drew the short path");
            }
        }
        assert_eq!(short(7, 9, 2), short(7, 9, 2), "a boot's draw is its seed's");
    }

    /// A forced path ends with its run, on an unwind too.
    #[test]
    fn a_forced_path_ends_with_its_run() {
        let (forced_in, _) = forced(DispatchPath::Short, is_forced);
        assert!(forced_in && !is_forced());
        let unwound = std::panic::catch_unwind(|| forced(DispatchPath::Long, || panic!("a run")));
        assert!(unwound.is_err() && !is_forced());
    }
}
