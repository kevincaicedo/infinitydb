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

use super::super::DIR;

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
    /// Stops an index on its cell, or refuses a write.
    Degrades,
    /// Ends the node: the catalog's writer alone meets it.
    Ends,
    /// Ends the node where the catalog's writer meets it; elsewhere its work
    /// is tried again.
    Stops,
    /// Nothing a client sees.
    Nothing,
}

impl Does {
    /// It ends the node, wherever it is met or at the catalog's writer.
    fn stops(self) -> bool {
        matches!(self, Does::Ends | Does::Stops)
    }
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
    point(server::CATALOG_CUT_BEFORE_SWAP, 80, Does::Ends, VERBS),
    point(log::MANIFEST_RENAME_FAIL, 80, Does::Stops, VERBS),
    point(server::CATALOG_CUT_AFTER_SWAP, 80, Does::Ends, VERBS),
    point(server::CATALOG_CUT_AFTER_ANSWER, 80, Does::Ends, VERBS),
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

/// A strike read after a step: the cause of one effect at most.
#[derive(Clone, Copy, Debug)]
struct Strike {
    point: usize,
    step: u64,
    /// The effect credited to it, by its place in [`Strikes::effects`].
    effect: Option<usize>,
}

/// What a strike caused: a refusal, a line, or one cell's stops in one read.
/// Its strike is one of `points`, in the steps `(after, upto]`.
#[derive(Debug)]
struct Effect {
    points: Vec<&'static str>,
    after: u64,
    upto: u64,
}

/// The points' strikes over a life.
#[derive(Debug)]
pub(crate) struct Strikes {
    seed: u64,
    arms: u64,
    armed: bool,
    /// Each point's strikes since it was last armed, as last read.
    read: Vec<u64>,
    /// The last step read.
    now: u64,
    /// The round's strikes, in step order, and the effects credited to them.
    round: Vec<Strike>,
    effects: Vec<Effect>,
    /// A point that ends the node wherever it is met, and did not.
    outlived: Option<&'static str>,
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
            now: 0,
            round: Vec::new(),
            effects: Vec::new(),
            outlived: None,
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
            let mut seed = stream.next_u64();
            // The plant: a count of the process is in the seed, so a seed's
            // second run draws other strikes.
            if cfg!(inf_canary_ambient_reseeds) {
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
        self.effects.clear();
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
        self.now = step;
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
            if point.does == Does::Ends && !ended {
                self.outlived = Some(point.name);
            }
            if point.does.stops() && !ended {
                continue;
            }
            if point.does.stops() {
                stopped = Some(point.name);
            }
            self.total[at] += new;
            // The plant: a trip is read one step early, so the stop it caused
            // has a cause in the round and none in its own step.
            let early =
                cfg!(inf_canary_ambient_cause_outlives) && point.name == store::IDX_APPLY_TRIP;
            let strike = Strike { point: at, step: step - u64::from(early), effect: None };
            self.round.extend((0..new).map(|_| strike));
            for &command in in_flight {
                *self.under[at].entry(command).or_default() += new;
            }
        }
        stopped
    }

    /// Spends a strike of one of `points` that fell after step `sent`: the
    /// cause of one refusal. False where none is left.
    pub(crate) fn spend(&mut self, points: &[&'static str], sent: u64) -> bool {
        // The plant: a strike is credited to no span.
        if cfg!(inf_canary_ambient_blames_nothing) {
            return false;
        }
        self.credit(points.to_vec(), sent)
    }

    /// Spends a strike that fell after step `after`: the cause of one cell's
    /// stops, or of its builds' parks for a shortage alone. False where none
    /// is left.
    pub(crate) fn stops(&mut self, builds_alone: bool, after: u64) -> bool {
        let may = |point: &&Point| match point.does {
            Does::Degrades => true,
            Does::RefusesOrParksBuild => builds_alone,
            Does::Refuses | Does::Ends | Does::Stops | Does::Nothing => false,
        };
        self.credit(POINTS.iter().filter(may).map(|point| point.name).collect(), after)
    }

    /// Credits an effect to a strike of its own among those after step `after`
    /// that were read: one strike, one effect. False where the round's
    /// strikes cannot be given one each, whichever took which before.
    fn credit(&mut self, points: Vec<&'static str>, after: u64) -> bool {
        self.effects.push(Effect { points, after, upto: self.now });
        let mut tried = vec![false; self.round.len()];
        let placed = self.place(self.effects.len() - 1, &mut tried);
        if !placed {
            self.effects.pop();
        }
        placed
    }

    /// Gives `effect` a strike: a free one, or one whose own effect finds
    /// another. No strike is tried twice, so the depth is the round's strikes.
    fn place(&mut self, effect: usize, tried: &mut [bool]) -> bool {
        for at in 0..self.round.len() {
            let strike = self.round[at];
            let Effect { points, after, upto } = &self.effects[effect];
            let may = strike.step > *after && strike.step <= *upto;
            if tried[at] || !may || !points.contains(&POINTS[strike.point].name) {
                continue;
            }
            tried[at] = true;
            // The plant: a strike is a cause as often as it is asked.
            let free = cfg!(inf_canary_ambient_spends_nothing)
                || strike.effect.is_none_or(|other| self.place(other, tried));
            if free {
                self.round[at].effect = Some(effect);
                return true;
            }
        }
        false
    }

    /// Spends a strike that fell after step `since`: the cause of the refusal
    /// `why` of a boot begun there. The error names its point; a log directory
    /// that could not be listed keeps its path and kind alone, and is a listing
    /// point's that struck in the step that refused. False for any other, and
    /// where none is left. A stopping point is held only where its step ended
    /// the node.
    pub(crate) fn refused_boot(
        &mut self,
        (cells, since): (u16, u64),
        why: &std::io::Error,
    ) -> bool {
        // The text, and what it wraps.
        let text = format!("{why} {why:?}");
        let refuses = |point: &&Point| point.refuses_boot || point.does.stops();
        let named = POINTS.iter().filter(refuses).filter(|point| text.contains(point.name));
        let points: Vec<&'static str> = named.map(|point| point.name).collect();
        if points.is_empty() && unlisted(&why.to_string(), cells) {
            let listing = vec![log::DIR_LISTING_OPEN_FAIL, log::DIR_LISTING_NEXT_FAIL];
            return self.credit(listing, since.max(self.now - 1));
        }
        self.credit(points, since)
    }

    /// Whether a strike after step `since` may have stopped an index.
    pub(crate) fn degraded_after(&self, since: u64) -> bool {
        self.round.iter().any(|s| s.step > since && POINTS[s.point].does == Does::Degrades)
    }

    /// A point that struck and left up the node it ends, told once.
    pub(crate) fn take_outlived(&mut self) -> Option<&'static str> {
        self.outlived.take()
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

/// Whether `why` is the one refusal that names no point: a cell's own log
/// directory, not listed, for no kind the system has a name for.
fn unlisted(why: &str, cells: u16) -> bool {
    let of = |cell| format!("Io {{ path: \"{DIR}/shard-{cell}/log\", kind: Other }}");
    (0..cells).any(|cell| why == of(cell))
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

    fn struck(strikes: &mut Strikes, name: &str, step: u64) {
        let point = POINTS.iter().position(|point| point.name == name).expect("an armed point");
        strikes.round.push(Strike { point, step, effect: None });
        strikes.now = step;
    }

    /// One strike is one refusal's cause, or one cell's stops', never two.
    #[test]
    fn a_strike_is_the_cause_of_one_effect() {
        let mut strikes = Strikes::new(1);
        struck(&mut strikes, store::IDX_BACKING_REFUSE, 5);
        assert!(!strikes.spend(&[store::IDX_BACKING_REFUSE], 5), "a strike of the send's own step");
        assert!(strikes.spend(&[store::IDX_BACKING_REFUSE], 4));
        assert!(!strikes.spend(&[store::IDX_BACKING_REFUSE], 4), "a second refusal by one strike");
        assert!(!strikes.stops(false, 4), "a refusal's strike stopped an index too");
        struck(&mut strikes, store::IDX_APPLY_TRIP, 6);
        assert!(strikes.stops(false, 5));
        struck(&mut strikes, store::IDX_RESERVE_REFUSE, 7);
        assert!(!strikes.stops(false, 6), "a reserve's strike stops no index that serves");
        assert!(strikes.stops(true, 6));
    }

    /// An effect that finds its strike taken moves the first one to another
    /// strike that may be its cause, and to none read after it.
    #[test]
    fn the_effects_are_credited_whatever_their_order() {
        let mut strikes = Strikes::new(1);
        struck(&mut strikes, store::IDX_SCRATCH_REFUSE, 5);
        struck(&mut strikes, store::IDX_RESERVE_REFUSE, 5);
        assert!(strikes.spend(&[store::IDX_SCRATCH_REFUSE, store::IDX_RESERVE_REFUSE], 4));
        assert!(strikes.stops(false, 4), "the refusal keeps the one strike that stops an index");
        struck(&mut strikes, store::IDX_BACKING_REFUSE, 6);
        assert!(!strikes.spend(&[store::IDX_SCRATCH_REFUSE], 4), "a stop took a later strike");
    }

    /// A cut of the catalog's writer that left the node up is told; a rename,
    /// which a checkpoint tries again, is not.
    #[test]
    fn a_cut_that_ends_nothing_is_told() {
        let cut = server::CATALOG_CUT_AFTER_SWAP;
        let mut strikes = Strikes::new(1);
        strikes.arm();
        for (step, name, told) in [(1, log::MANIFEST_RENAME_FAIL, None), (2, cut, Some(cut))] {
            fault::arm(name, FaultSpec::Always);
            assert!(fault::fire(name));
            strikes.after_step(step, &BTreeSet::new(), false);
            assert_eq!(strikes.take_outlived(), told);
        }
    }

    /// A boot is refused by a point its error names, struck in that boot, and
    /// one strike refuses one boot.
    #[test]
    fn a_refused_boot_names_its_point() {
        let mut strikes = Strikes::new(1);
        struck(&mut strikes, log::DIR_LISTING_OPEN_FAIL, 5);
        let of = |name: &str| std::io::Error::other(format!("injected fault: {name}"));
        let named = of(log::DIR_LISTING_OPEN_FAIL);
        assert!(!strikes.refused_boot((2, 4), &of(log::PREALLOC_NO_SPACE)), "another's error");
        assert!(!strikes.refused_boot((2, 5), &named), "an earlier boot's");
        assert!(strikes.refused_boot((2, 4), &named));
        assert!(!strikes.refused_boot((2, 4), &named), "a second refusal");
    }

    /// The one error that names no point needs a listing point's strike in its
    /// own step, one a refusal; an error of another path or kind has no cause.
    #[test]
    fn an_unlisted_log_needs_a_listing_strike() {
        let of = |dir: &str, kind: &str| {
            std::io::Error::other(format!("Io {{ path: \"node/{dir}\", kind: {kind} }}"))
        };
        let mut strikes = Strikes::new(1);
        struck(&mut strikes, log::PREALLOC_NO_SPACE, 5);
        assert!(!strikes.refused_boot((2, 4), &of("shard-0/log", "Other")), "no listing strike");
        struck(&mut strikes, log::DIR_LISTING_NEXT_FAIL, 6);
        for (dir, kind) in
            [("shard-0/ckpt", "Other"), ("shard-2/log", "Other"), ("shard-0/log", "NotFound")]
        {
            assert!(!strikes.refused_boot((2, 4), &of(dir, kind)), "{dir} {kind}");
        }
        struck(&mut strikes, log::PREALLOC_NO_SPACE, 7);
        assert!(!strikes.refused_boot((2, 4), &of("shard-1/log", "Other")), "an earlier step's");
        struck(&mut strikes, log::DIR_LISTING_OPEN_FAIL, 8);
        assert!(strikes.refused_boot((2, 4), &of("shard-1/log", "Other")));
        assert!(!strikes.refused_boot((2, 4), &of("shard-1/log", "Other")), "a second refusal");
    }
}
