//! The fault points the ambient life arms: each point's odds, what it does and
//! the commands it must strike under, the one table; every other point with
//! its reason; and the strikes, counted by point and by the commands in
//! flight, over every arming and every boot.
//!
//! A point fires by its own stream, seeded at each arming from the run's
//! seed, the point and the arming's number, so a seed's faults are its own.

use std::collections::{BTreeMap, BTreeSet};

use inf_foundation::fault::{self, FaultSpec};
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_log::fault as log;
use inf_server::fault as server;
use inf_store::fault as store;

/// What is in flight when a point strikes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Command {
    Write,
    /// A verb, and its walks until the last one ends.
    Create,
    Rebuild,
    Drop,
    Query,
    Boot,
}

/// What a strike of a point does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Does {
    /// Refuses a write or a verb, or fails a page: a line, nothing else; or
    /// closes a connection past its queue.
    Refuses,
    /// Refuses a write; or, where a building index's share alone meets it,
    /// parks that build and lets the write go on.
    RefusesOrParksBuild,
    /// Stops an index on its cell; it may refuse a write too.
    Degrades,
    /// Ends the node where the catalog's writer meets it.
    Stops,
    /// Nothing a client sees.
    Nothing,
}

/// An armed point: its odds an occurrence, `num` in `den`; what a strike
/// does; whether it refuses a boot, beside the stopping points, which all
/// do; and the commands it must strike under in a shard.
pub(crate) struct Point {
    pub(crate) name: &'static str,
    odds: (u32, u32),
    pub(crate) does: Does,
    refuses_boot: bool,
    pub(crate) under: &'static [Command],
}

const fn point(name: &'static str, den: u32, does: Does, under: &'static [Command]) -> Point {
    Point { name, odds: (1, den), does, refuses_boot: false, under }
}

const fn at_boot(point: Point) -> Point {
    Point { refuses_boot: true, ..point }
}

const WALKED: &[Command] = &[Command::Create, Command::Rebuild];
const VERBS: &[Command] = &[Command::Create, Command::Rebuild, Command::Drop];

pub(crate) const POINTS: &[Point] = &[
    point(store::IDX_RESERVE_REFUSE, 200, Does::RefusesOrParksBuild, &[Command::Write]),
    point(store::IDX_SCRATCH_REFUSE, 150, Does::Degrades, &[Command::Write]),
    point(store::IDX_BACKING_REFUSE, 400, Does::Degrades, &[Command::Write]),
    point(store::IDX_HEAP_FULL, 5_000, Does::Degrades, &[Command::Write]),
    point(store::IDX_NEW_SIDE_BUILD_REFUSE, 1, Does::Degrades, &[Command::Write]),
    point(store::IDX_ADMIT_BUILD_REFUSE, 1, Does::Degrades, &[Command::Write]),
    point(store::IDX_APPLY_TRIP, 400, Does::Degrades, &[Command::Write]),
    point(store::IDX_BACKFILL_TRIP, 25_000, Does::Degrades, WALKED),
    point(store::IDX_VALIDATE_REFUSE, 16, Does::Refuses, WALKED),
    point(server::QL_STREAM_ABANDONED, 6, Does::Refuses, &[Command::Query]),
    point(server::REPLY_RECEIVER_REFUSED, 12, Does::Refuses, &[Command::Query]),
    point(server::CONN_STASH_RESERVE_FAIL, 2, Does::Refuses, &[Command::Query]),
    point(server::CATALOG_CUT_BEFORE_SWAP, 80, Does::Stops, VERBS),
    point(log::MANIFEST_RENAME_FAIL, 80, Does::Stops, VERBS),
    point(server::CATALOG_CUT_AFTER_SWAP, 80, Does::Stops, VERBS),
    point(server::CATALOG_CUT_AFTER_ANSWER, 80, Does::Stops, VERBS),
    point(log::DIR_FSYNC_FAIL, 60, Does::Stops, VERBS),
    at_boot(point(log::DIR_LISTING_OPEN_FAIL, 16, Does::Nothing, &[Command::Boot])),
    at_boot(point(log::DIR_LISTING_NEXT_FAIL, 60, Does::Nothing, &[Command::Boot])),
    at_boot(point(log::PREALLOC_NO_SPACE, 12, Does::Nothing, &[Command::Boot])),
    point(log::CKPT_CREATE_FAIL, 4, Does::Nothing, &[]),
];

/// Every other point of the three crates' lists, by the reason no life arms
/// it. The union of the two tables is held by a test.
#[cfg(test)]
const LEFT: &[(&str, &[&str])] = &[
    (
        "it ends the process by design, the simulator's too",
        &[server::DURABLE_FSYNC_EIO, log::CKPT_COMMIT_SEAL_CUT],
    ),
    (
        "the synchronous rotor's: no cell loop reaches it",
        &[log::LOG_APPEND_SHORT_WRITE, log::TORN_FRAME, log::FSYNC_ERR, log::POWER_CUT_AFTER_SEAL],
    ),
    (
        "a tree-form record's alone, and no command makes one: a document stays a tape",
        &[store::IDX_LEG_FREEZE_FAIL],
    ),
    ("a log segment's turn: a life writes one segment", &[log::RECYCLE_OPEN_FAIL]),
    (
        "a tiered namespace's, which refuses an index",
        &[
            log::TIER_SHORT_WRITE,
            log::TIER_TORN_FRAME,
            log::TIER_FSYNC_ERR,
            log::TIER_FOOTER_TORN,
            log::TIER_UNLINK_FAIL,
            log::TIER_DIR_OPEN_FAIL,
            log::TIER_CREATE_FAIL,
            log::TIER_CREATE_POST_FAIL,
            log::TIER_OPEN_FAIL,
            log::TIER_DIR_SYNC_FAIL,
            log::TIER_CLOSE_FAIL,
            log::BLOB_SHORT_WRITE,
            log::BLOB_FSYNC_ERR,
            log::BLOB_UNLINK_FAIL,
            log::TIER_WRITE_NOSPACE,
            log::BLOB_WRITE_NOSPACE,
            log::REPLAY_SETTLE_READ_FAIL,
            server::SHADOW_TWIN_READ_FAIL,
            server::SHADOW_RECONCILE_READ_FAIL,
            server::COLD_ENQUEUE_FULL,
            server::COLD_ENQUEUE_UNADDRESSABLE,
        ],
    ),
    (
        "not an index command's",
        &[
            server::MSET_MIDWAY_OOM,
            server::NS_DROP_BEFORE_META,
            server::NS_DROP_AFTER_META,
            server::NS_DROP_AFTER_APPLY,
            server::NS_DROP_APPLY_REFUSED,
            server::NS_DROP_LEG_REFUSED,
            server::NS_LEG_READ_REFUSED,
            server::NS_CREATE_AFTER_META,
            server::NS_CREATE_FAN_REFUSED,
            server::NS_CREATE_ORIGIN_REFUSED,
        ],
    ),
    (
        "it blocks a thread, and the simulator has one",
        &[server::DDL_REQUEST_HELD, server::NS_CREATE_LEG_HELD],
    ),
];

/// A strike read after a step, one refusal's cause at most.
#[derive(Clone, Copy, Debug)]
struct Strike {
    point: usize,
    step: u64,
    spent: bool,
}

/// The points' strikes over a life.
#[derive(Debug)]
pub(crate) struct Strikes {
    seed: u64,
    arms: u64,
    armed: bool,
    /// Each point's strikes since it was last armed, as last read.
    read: Vec<u64>,
    /// The round's strikes, in step order.
    round: Vec<Strike>,
    pub(crate) total: Vec<u64>,
    /// Each point's strikes with a command in flight.
    pub(crate) under: Vec<BTreeMap<Command, u64>>,
}

impl Strikes {
    pub(crate) fn new(seed: u64) -> Strikes {
        let n = POINTS.len();
        Strikes {
            seed,
            arms: 0,
            armed: false,
            read: vec![0; n],
            round: Vec::new(),
            total: vec![0; n],
            under: vec![BTreeMap::new(); n],
        }
    }

    /// Arms every point, each by a stream of its own: the one arming.
    pub(crate) fn arm(&mut self) {
        self.arms += 1;
        self.armed = true;
        self.read = vec![0; POINTS.len()];
        for (at, point) in POINTS.iter().enumerate() {
            let (num, den) = point.odds;
            let mut stream = SplitMix64::new(self.seed ^ (self.arms << 32) ^ (at as u64 + 1));
            #[cfg_attr(not(inf_canary_ambient_reseeds), allow(unused_mut))]
            let mut seed = stream.next_u64();
            // The plant: a count of the process is in the seed, so a seed's
            // second run draws other strikes.
            #[cfg(inf_canary_ambient_reseeds)]
            {
                static DRAWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                seed ^= DRAWN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            // The plant: nothing is armed, and every reply and tree is right.
            if !cfg!(inf_canary_ambient_vacuous) {
                fault::arm(point.name, FaultSpec::Probability { num, den, seed });
            }
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
        fault::disarm_all();
    }

    /// A round begins: no strike before it is a cause in it.
    pub(crate) fn begin_round(&mut self) {
        self.round.clear();
    }

    /// Reads each point's strikes of `step`, with what was in flight in it;
    /// `ended` when the step ended the node. Answers the stopping point that
    /// ended it: one that struck and ended nothing (a checkpoint's rename,
    /// which is tried again) is no strike of its row.
    pub(crate) fn after_step(
        &mut self,
        step: u64,
        in_flight: &BTreeSet<Command>,
        ended: bool,
    ) -> Option<&'static str> {
        let mut stopped = None;
        if !self.armed {
            return stopped;
        }
        for (at, point) in POINTS.iter().enumerate() {
            let fired = fault::fired(point.name);
            let new = fired - self.read[at];
            if new == 0 {
                continue;
            }
            self.read[at] = fired;
            if point.does == Does::Stops && !ended {
                continue;
            }
            if point.does == Does::Stops {
                stopped = Some(point.name);
            }
            self.total[at] += new;
            let strike = Strike { point: at, step, spent: false };
            self.round.extend((0..new).map(|_| strike));
            for &command in in_flight {
                *self.under[at].entry(command).or_default() += new;
            }
        }
        stopped
    }

    /// Spends a strike of one of `points` that fell after step `sent`: the
    /// cause of one refusal. False where none is left.
    pub(crate) fn spend(&mut self, points: &[&str], sent: u64) -> bool {
        // The plant: a strike is credited to no span.
        if cfg!(inf_canary_ambient_blames_nothing) {
            return false;
        }
        let of =
            |s: &&mut Strike| !s.spent && s.step > sent && points.contains(&POINTS[s.point].name);
        self.round.iter_mut().find(of).map(|strike| strike.spent = true).is_some()
    }

    /// Whether a point that refuses a boot struck after step `since`; a
    /// stopping one is held only where its step ended the node.
    pub(crate) fn refused_boot(&self, since: u64) -> bool {
        let refuses = |point: &Point| point.refuses_boot || point.does == Does::Stops;
        self.round.iter().any(|s| s.step > since && refuses(&POINTS[s.point]))
    }

    /// Whether a strike of this round may have stopped an index.
    pub(crate) fn degraded(&self) -> bool {
        self.round.iter().any(|s| POINTS[s.point].does == Does::Degrades)
    }

    /// Whether a strike of this round may have parked a build, and no index
    /// that serves.
    pub(crate) fn parked_a_build(&self) -> bool {
        self.round.iter().any(|s| POINTS[s.point].does == Does::RefusesOrParksBuild)
    }

    /// The round's strikes in step order, for a red life's reader.
    pub(crate) fn listed(&self) -> Vec<(u64, &'static str)> {
        self.round.iter().map(|s| (s.step, POINTS[s.point].name)).collect()
    }

    /// Whether anything struck in this round.
    pub(crate) fn any(&self) -> bool {
        !self.round.is_empty()
    }
}

/// Every point disarmed however a life ends: the armed table is its thread's,
/// and the next seed runs on it.
impl Drop for Strikes {
    fn drop(&mut self) {
        fault::disarm_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every point of the three crates' lists is armed or left out with a
    /// reason, once: a point born later is red here until it is one.
    #[test]
    fn every_fault_point_is_armed_or_left_out_with_a_reason() {
        let mut held: Vec<&str> = POINTS.iter().map(|point| point.name).collect();
        held.extend(LEFT.iter().flat_map(|(_, points)| points.iter().copied()));
        held.sort_unstable();
        let mut born: Vec<&str> =
            [store::ALL, server::ALL, log::ALL].into_iter().flatten().copied().collect();
        born.sort_unstable();
        assert_eq!(held, born);
    }
}
