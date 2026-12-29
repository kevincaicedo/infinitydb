//! What a life of `m45-ambient` reports, its shard's fold and the CLI's arm.

use std::collections::BTreeMap;

use super::points::{Command, POINTS, Strikes};
use crate::driver::Violations;

/// Seeds of a shard past which each point must have struck, and under each of
/// its commands: the rarest strikes about one life in five, so a shard of 100
/// misses it about once in 10⁹.
const SHARD_SEEDS_JUDGED: u64 = 100;

/// One life's report.
#[derive(Debug, Default)]
pub struct AmbientReport {
    pub seed: u64,
    pub cells: u16,
    pub violations: Violations,
    /// Each point's strikes, in the table's order.
    pub(super) total: Vec<u64>,
    pub(super) under: Vec<BTreeMap<Command, u64>>,
    pub scheduler_steps: u64,
    pub trace_hash: u64,
    pub state_hash: u64,
}

impl AmbientReport {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.violations.is_empty()
    }

    pub(super) fn of(ql: super::QlReport, strikes: &Strikes) -> AmbientReport {
        AmbientReport {
            seed: ql.seed,
            cells: ql.cells,
            violations: ql.violations,
            total: strikes.total.clone(),
            under: strikes.under.clone(),
            scheduler_steps: ql.scheduler_steps,
            trace_hash: ql.trace_hash,
            state_hash: ql.state_hash,
        }
    }
}

/// A shard: the strikes of its lives by point and by command.
#[derive(Default)]
pub struct AmbientFold {
    seeds: u64,
    /// Lives in which each point struck.
    lives: Vec<u64>,
    total: Vec<u64>,
    under: Vec<BTreeMap<Command, u64>>,
    steps_max: u64,
}

impl AmbientFold {
    /// `<point>=<strikes>/<lives>`, each with its strikes by command.
    fn strikes(&self) -> String {
        let of = |(at, point): (usize, &super::points::Point)| {
            let count = |counts: &[u64]| counts.get(at).copied().unwrap_or(0);
            let under = self.under.get(at).cloned().unwrap_or_default();
            format!("{}={}/{}{under:?}", point.name, count(&self.total), count(&self.lives))
        };
        POINTS.iter().enumerate().map(of).collect::<Vec<_>>().join(" ")
    }
}

impl crate::driver::Fold for AmbientFold {
    type Report = AmbientReport;

    fn absorb(&mut self, report: &AmbientReport) {
        self.seeds += 1;
        self.steps_max = self.steps_max.max(report.scheduler_steps);
        self.lives.resize(POINTS.len(), 0);
        self.total.resize(POINTS.len(), 0);
        self.under.resize(POINTS.len(), BTreeMap::new());
        for (at, &strikes) in report.total.iter().enumerate() {
            self.lives[at] += u64::from(strikes > 0);
            self.total[at] += strikes;
        }
        for (at, counts) in report.under.iter().enumerate() {
            for (&command, &strikes) in counts {
                *self.under[at].entry(command).or_default() += strikes;
            }
        }
    }

    fn coverage(&self) -> String {
        let (seeds, most) = (self.seeds, self.steps_max);
        format!("{seeds} seeds, most steps a life {most}, strikes/lives {}", self.strikes())
    }

    fn manifest_tail(&self) -> String {
        format!("{} steps_max={}", self.strikes(), self.steps_max)
    }

    /// A point that never struck, or never under one of its commands.
    fn shard_end_clauses(&self) -> Vec<String> {
        if self.seeds < SHARD_SEEDS_JUDGED {
            return Vec::new();
        }
        let mut owed = Vec::new();
        for (at, point) in POINTS.iter().enumerate() {
            if self.total.get(at).is_none_or(|&strikes| strikes == 0) {
                owed.push(format!("VACUOUS {}: no strike in {} seeds", point.name, self.seeds));
                continue;
            }
            for command in point.under {
                if !self.under[at].contains_key(command) {
                    let name = point.name;
                    owed.push(format!("VACUOUS {name}: no strike under {command:?}"));
                }
            }
        }
        owed
    }
}

const NAME: &str = "m45-ambient";
/// The sweep's cell counts, drawn by seed.
const SWEEP_CELLS: [u16; 2] = [2, 4];

/// The CLI's arm: a single life, or a sweep whose shard judges the strikes.
pub(in crate::ql_dst) fn run_cli(
    seed: u64,
    verify: crate::driver::Verify,
    sweep: Option<&crate::driver::Sweep>,
    cells: Option<u16>,
) -> crate::driver::Exit {
    let run_one = |seed: u64| {
        let drawn = SWEEP_CELLS[(seed % SWEEP_CELLS.len() as u64) as usize];
        super::run(seed, cells.unwrap_or(drawn))
    };
    if let Some(sweep) = sweep {
        return crate::driver::run_sweep(NAME, sweep, AmbientFold::default(), run_one);
    }
    crate::driver::run_single(seed, verify, run_one, |report| {
        let mut fold = AmbientFold::default();
        crate::driver::Fold::absorb(&mut fold, report);
        println!(
            "inf-sim: scenario {NAME} seed {seed:#x}: {} cells, strikes {}, {} steps, hash \
             {:#018x}",
            report.cells,
            fold.strikes(),
            report.scheduler_steps,
            report.trace_hash
        );
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::Fold;

    fn struck(under: &[Command]) -> AmbientReport {
        let counts: BTreeMap<Command, u64> = under.iter().map(|&command| (command, 1)).collect();
        AmbientReport {
            total: vec![1; POINTS.len()],
            under: vec![counts; POINTS.len()],
            ..AmbientReport::default()
        }
    }

    /// A shard whose points each struck under each of their commands is
    /// green; one where a point never struck, or never under a command of
    /// its row, names it; a shard under its bound judges nothing.
    #[test]
    fn a_point_that_never_struck_under_its_command_is_named() {
        let every: Vec<Command> = POINTS.iter().flat_map(|p| p.under).copied().collect();
        let mut fold = AmbientFold::default();
        for _ in 1..SHARD_SEEDS_JUDGED {
            fold.absorb(&AmbientReport::default());
        }
        assert_eq!(fold.shard_end_clauses(), Vec::<String>::new());
        fold.absorb(&AmbientReport::default());
        assert_eq!(fold.shard_end_clauses().len(), POINTS.len());
        fold.absorb(&struck(&[]));
        let owed: usize = POINTS.iter().map(|point| point.under.len()).sum();
        assert_eq!(fold.shard_end_clauses().len(), owed);
        fold.absorb(&struck(&every));
        assert_eq!(fold.shard_end_clauses(), Vec::<String>::new());
    }
}
