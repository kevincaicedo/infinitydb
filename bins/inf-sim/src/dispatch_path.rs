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
    /// The bytes they read.
    pub(crate) bytes_read: u64,
    /// The planes it built that ended on the other path.
    pub(crate) astray: u64,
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

/// The stream's own salt. The smoke and canary lanes run every scenario at one
/// seed, where all scenarios draw alike, so it is one that draws both paths
/// for a node of two cells there (`a_lane_s_node_runs_both_paths`).
const SALT: u64 = 0xD15A_7C40_0001;

fn drawn(seed: u64, booted: Nanos, cell: u16) -> DispatchPath {
    if drawn_bit(SALT, seed, booted, cell) { DispatchPath::Short } else { DispatchPath::Long }
}

/// One bit for `cell` at the boot that stands at `booted`, of the stream that
/// `salt` names.
pub(crate) fn drawn_bit(salt: u64, seed: u64, booted: Nanos, cell: u16) -> bool {
    let boot = SplitMix64::new(seed ^ salt).next_u64() ^ booted.0;
    SplitMix64::new(boot ^ u64::from(cell) << 48).next_u64() & 1 == 1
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
        let Some(Forced { path, left }) = forced else { return };
        for net in nets {
            let Some(history) = net.borrow_mut().take_history() else { continue };
            left.clients.number(b"net", history.hash.value());
            left.bytes_read += history.bytes_read;
        }
        for plane in planes {
            left.astray += u64::from(plane.deasync_dispatch() != (*path == DispatchPath::Short));
            let ShortDispatches { sent, paced } = plane.short_dispatches_for_sim();
            left.short.sent += sent;
            left.short.paced += paced;
        }
    });
}

#[cfg(test)]
mod tests {
    use inf_fabric::{Mesh, MeshConfig};
    use inf_foundation::CellId;
    use inf_server::{NodeInfo, NoopObserver, StdSegmentFs};
    use inf_store::{KeyspaceSeed, StoreConfig};

    use super::*;

    type Plane = ServerPlane<NoopObserver, StdSegmentFs>;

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

    /// At the lanes' one seed a node of two cells or more runs both paths, the one the server
    /// ships at cell 0, where the rigs of one client's cell put it: else a merge's lane runs one
    /// path alone, whatever its scenario. Every scenario's first boot stands at 1 ns. A row of
    /// such a rig at seed 1 runs its client's cell on the short path.
    #[test]
    fn a_lane_s_node_runs_both_paths() {
        use DispatchPath::{Long, Short};
        let paths = |seed| [0, 1, 2].map(|cell| drawn(seed, Nanos(1), cell));
        assert_eq!(paths(0xC0FFEE), [Long, Short, Long]);
        assert_eq!(paths(0x1), [Short, Short, Short]);
    }

    /// What a run leaves is every net's history, in the cells' order.
    #[test]
    fn a_run_leaves_the_history_of_every_net() {
        let planes = || core::iter::empty::<&Plane>();
        let left = |wrote: [&[u8]; 2]| {
            let run = || {
                let nets = [0, 1].map(|cell| CellNet::new(cell, 1, crate::net::Plant::None));
                for (net, bytes) in nets.iter().zip(wrote) {
                    let mut net = net.borrow_mut();
                    let fd = net.connect();
                    net.client_send(fd, bytes);
                }
                absorb(&nets, planes());
            };
            forced(DispatchPath::Long, run).1.clients
        };
        let same = left([b"a", b"b"]);
        assert_eq!(left([b"a", b"b"]), same);
        for other in [[b"c", b"b"], [b"a", b"c"], [b"b", b"a"]] {
            assert_ne!(left(other.map(|bytes| &bytes[..])), same, "{other:?} reads as another run");
        }
    }

    /// A plane that did not end on its leg's path is counted, on either leg.
    #[test]
    fn a_plane_on_the_other_path_is_counted() {
        for (path, other) in [(DispatchPath::Long, true), (DispatchPath::Short, false)] {
            for astray in [0, 1, 2] {
                let run = || {
                    let mesh = Mesh::new(2, MeshConfig::default()).into_iter().enumerate();
                    let built = mesh.map(|(index, fabric)| {
                        let cell = u16::try_from(index).expect("a u16 cell");
                        let (node, admission) = NodeInfo::try_default().expect("a node");
                        let (mut plane, ..) = Plane::new(
                            CellId(cell),
                            2,
                            crate::net::listener_fd(cell),
                            KeyspaceSeed::Uncataloged {
                                cfg: StoreConfig::default(),
                                specs: Vec::new(),
                            },
                            fabric,
                            Rc::new(node),
                            admission,
                            NoopObserver,
                            false,
                        )
                        .unwrap_or_else(|refused| panic!("cell {cell}: {refused}"));
                        crate::dispatch_path::arm(&mut plane, 1, Nanos(1), cell);
                        if index < astray {
                            plane.set_deasync_dispatch(other);
                        }
                        plane
                    });
                    let planes: Vec<Plane> = built.collect();
                    absorb([], &planes);
                };
                let ((), left) = forced(path, run);
                assert_eq!(left.astray, astray as u64, "{path:?}");
            }
        }
    }

    /// Each plane a simulated node boots draws its path: one `arm` follows each build, in the
    /// sources of this crate, anywhere in its line (a mutant's tree wraps the call).
    #[test]
    #[allow(clippy::disallowed_methods, reason = "reads this crate's sources, not a node's files")]
    fn each_plane_built_draws_its_path() {
        let mut built = 0;
        let mut folders = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).expect("a folder of this crate") {
                let path = entry.expect("its entry").path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.extension().is_some_and(|name| name == "rs") {
                    let text = std::fs::read_to_string(&path).expect("a source file");
                    let mut unarmed = 0;
                    for line in text.lines().map(str::trim).filter(|line| !line.starts_with("//")) {
                        // Spelled in two, so that these lines are no build and no draw.
                        if line.ends_with(concat!("Plane::", "new("))
                            || line.ends_with(concat!("StdSegmentFs>::", "new("))
                        {
                            (unarmed, built) = (unarmed + 1, built + 1);
                        }
                        unarmed -=
                            i32::from(line.contains(concat!("crate::dispatch_path::", "arm(")));
                        assert!((0..=1).contains(&unarmed), "{}: {line}", path.display());
                    }
                    assert_eq!(unarmed, 0, "{}: a plane draws no path", path.display());
                }
            }
        }
        assert!(built >= 10, "VACUOUS: {built} builds read");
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
