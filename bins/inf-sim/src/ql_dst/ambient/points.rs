//! The fault points the ambient storm arms: each point's odds and the
//! commands it must strike under, the one table; and the strikes, counted by
//! point and by the commands in flight, over every arming and every boot.
//!
//! A point fires by its own stream, seeded at each arming from the run's
//! seed, the point and the arming's number, so a seed's faults are its own.

use std::collections::BTreeMap;

use inf_foundation::fault::{self, FaultSpec};
use inf_foundation::rng::{Entropy, SplitMix64};

/// What a client of the storm has in flight when a point strikes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Command {
    Rebuild,
}

/// An armed point: its odds an occurrence, `num` in `den`, and the commands
/// it must strike under in a shard.
pub(crate) struct Point {
    pub(crate) name: &'static str,
    odds: (u32, u32),
    pub(crate) under: &'static [Command],
}

pub(crate) const POINTS: &[Point] = &[Point {
    name: inf_store::fault::IDX_VALIDATE_REFUSE,
    odds: (1, 6),
    under: &[Command::Rebuild],
}];

/// The points' strikes over a life, and the last step each struck in.
#[derive(Debug)]
pub(crate) struct Strikes {
    seed: u64,
    arms: u64,
    armed: bool,
    /// Each point's strikes since it was last armed, as last read.
    read: Vec<u64>,
    /// The step of each point's last strike.
    last: Vec<Option<u64>>,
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
            last: vec![None; n],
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
            let seed = stream.next_u64();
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

    /// Reads each point's strikes of `step`, with what was in flight in it.
    pub(crate) fn after_step(&mut self, step: u64, in_flight: &[Command]) {
        if !self.armed {
            return;
        }
        for (at, point) in POINTS.iter().enumerate() {
            let fired = fault::fired(point.name);
            let new = fired - self.read[at];
            if new == 0 {
                continue;
            }
            self.read[at] = fired;
            self.total[at] += new;
            self.last[at] = Some(step);
            for &command in in_flight {
                *self.under[at].entry(command).or_default() += new;
            }
        }
    }

    /// Whether `point` struck in a step after `sent`.
    pub(crate) fn since(&self, point: &str, sent: u64) -> bool {
        let at = POINTS.iter().position(|p| p.name == point).expect("an armed point");
        // The plant: a strike is credited to no span.
        !cfg!(inf_canary_ambient_blames_nothing) && self.last[at].is_some_and(|step| step > sent)
    }
}

/// Every point disarmed however a life ends: the armed table is its thread's,
/// and the next seed runs on it.
impl Drop for Strikes {
    fn drop(&mut self) {
        fault::disarm_all();
    }
}
