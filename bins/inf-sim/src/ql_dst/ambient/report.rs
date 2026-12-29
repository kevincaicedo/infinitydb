//! What a life of `m45-ambient` reports, its shard's fold and the CLI's arm.

use std::collections::BTreeMap;

use inf_foundation::rng::{Entropy, SplitMix64};

use super::points::{Command, POINTS};

/// Seeds of a shard past which each point must have struck.
const SHARD_SEEDS_JUDGED: u64 = 100;
/// Seeds of a shard past which each must have struck under each command of its
/// row: a stopping point under one verb is the rarest, once in 100 lives. So the
/// sweep runs in shards no smaller than this.
const COMMAND_SEEDS_JUDGED: u64 = 1_000;

/// What a life met beside its strikes: how its storms ended, and what its
/// checks read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub(super) ended_budget: u64,
    pub(super) ended_cut: u64,
    pub(super) ended_stop: u64,
    pub(super) boots_refused: u64,
    /// Strikes that fell while a node booted.
    boot_strikes: u64,
    /// Pages served in a round a fault had struck.
    pub(super) pages_struck: u64,
    /// Trees compared, and those that had met a refused write since their
    /// last walk.
    pub(super) trees: u64,
    pub(super) trees_struck: u64,
    /// Parked indexes an operator rebuilt.
    pub(super) repaired: u64,
}

impl Counts {
    fn rows(&self) -> [(&'static str, u64); 9] {
        [
            count!(self.ended_budget),
            count!(self.ended_cut),
            count!(self.ended_stop),
            count!(self.boots_refused),
            count!(self.boot_strikes),
            count!(self.pages_struck),
            count!(self.trees),
            count!(self.trees_struck),
            count!(self.repaired),
        ]
    }

    fn absorb(&mut self, other: &Counts) {
        self.ended_budget += other.ended_budget;
        self.ended_cut += other.ended_cut;
        self.ended_stop += other.ended_stop;
        self.boots_refused += other.boots_refused;
        self.boot_strikes += other.boot_strikes;
        self.pages_struck += other.pages_struck;
        self.trees += other.trees;
        self.trees_struck += other.trees_struck;
        self.repaired += other.repaired;
    }

    fn line(&self) -> String {
        self.rows().map(|(name, count)| format!("{name}={count}")).join(" ")
    }
}

/// One life's report.
#[derive(Debug, Default)]
pub struct AmbientReport {
    pub ql: super::QlReport,
    pub(super) counts: Counts,
    /// Each point's strikes, in the table's order.
    pub(super) total: Vec<u64>,
    pub(super) under: Vec<BTreeMap<Command, u64>>,
    /// The last round's strikes, each at its step.
    last: Vec<(u64, &'static str)>,
}

impl AmbientReport {
    /// A life that ended before its first storm.
    pub(super) fn unarmed(ql: super::QlReport) -> AmbientReport {
        AmbientReport { ql, ..AmbientReport::default() }
    }

    pub(super) fn of(ql: super::QlReport, rig: super::Rig) -> AmbientReport {
        let strikes = &rig.watch.strikes;
        let (total, under) = (strikes.total.clone(), strikes.under.clone());
        let boot_strikes = under.iter().filter_map(|under| under.get(&Command::Boot)).sum();
        AmbientReport {
            ql,
            counts: Counts { boot_strikes, ..rig.counts },
            total,
            under,
            last: strikes.listed(),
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
    counts: Counts,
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
        self.steps_max = self.steps_max.max(report.ql.scheduler_steps);
        self.counts.absorb(&report.counts);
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
        let (counts, strikes) = (self.counts.line(), self.strikes());
        format!("{seeds} seeds, most steps a life {most}, {counts}, strikes/lives {strikes}")
    }

    fn manifest_tail(&self) -> String {
        format!("{} {} steps_max={}", self.counts.line(), self.strikes(), self.steps_max)
    }

    /// A point that never struck, or never under one of its commands; and a
    /// count no life met. A point's clause has a name the coverage line, which
    /// counts each point by its own, does not print.
    fn shard_end_clauses(&self) -> Vec<String> {
        if self.seeds < SHARD_SEEDS_JUDGED {
            return Vec::new();
        }
        let unmet = self.counts.rows().into_iter().filter(|&(_, count)| count == 0);
        let of = |(name, _)| format!("VACUOUS {name}: none in {} seeds", self.seeds);
        let mut owed: Vec<String> = unmet.map(of).collect();
        for (at, point) in POINTS.iter().enumerate() {
            let clause = format!("VACUOUS amb-struck-{}", point.name);
            if self.total.get(at).is_none_or(|&strikes| strikes == 0) {
                owed.push(format!("{clause}: no strike in {} seeds", self.seeds));
                continue;
            }
            for command in point.under {
                if self.seeds >= COMMAND_SEEDS_JUDGED && !self.under[at].contains_key(command) {
                    owed.push(format!("{clause}: no strike under {command:?}"));
                }
            }
        }
        owed
    }
}

const NAME: &str = "m45-ambient";
/// The seed's own stream for its cell count; the value keeps the corpus's
/// seeds at the cells they were found at.
const CELLS_STREAM: u64 = 0x5F << 56;

/// Two cells or four, drawn and not read off the seed's low bits: a shard takes
/// every second seed, or eighth, and some points strike at one count alone.
fn cells_of(seed: u64) -> u16 {
    if SplitMix64::new(seed ^ CELLS_STREAM).next_u64() & 1 == 0 { 2 } else { 4 }
}

/// The life of `seed`, at the cells it draws: the sweep's and the corpus's.
#[must_use]
pub fn run_ambient_single(seed: u64) -> AmbientReport {
    super::run(seed, cells_of(seed))
}

/// The CLI's arm: a single life, or a sweep whose shard judges the strikes.
pub(in crate::ql_dst) fn run_cli(
    seed: u64,
    verify: crate::driver::Verify,
    sweep: Option<&crate::driver::Sweep>,
    cells: Option<u16>,
) -> crate::driver::Exit {
    let run_one = |seed: u64| match cells {
        Some(cells) => super::run(seed, cells),
        None => run_ambient_single(seed),
    };
    if let Some(sweep) = sweep {
        return crate::driver::run_sweep(NAME, sweep, AmbientFold::default(), run_one);
    }
    crate::driver::run_single(seed, verify, run_one, |report| {
        let mut fold = AmbientFold::default();
        crate::driver::Fold::absorb(&mut fold, report);
        println!(
            "inf-sim: scenario {NAME} seed {seed:#x}: {} cells, {}, strikes {}, {} steps, hash \
             {:#018x}",
            report.ql.cells,
            report.counts.line(),
            fold.strikes(),
            report.ql.scheduler_steps,
            report.ql.trace_hash
        );
        println!("inf-sim: the last round's strikes, by step: {:?}", report.last);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::Fold;

    fn struck(under: &[Command]) -> AmbientReport {
        let counts: BTreeMap<Command, u64> = under.iter().map(|&command| (command, 1)).collect();
        let met = Counts {
            ended_budget: 1,
            ended_cut: 1,
            ended_stop: 1,
            boots_refused: 1,
            boot_strikes: 1,
            pages_struck: 1,
            trees: 1,
            trees_struck: 1,
            repaired: 1,
        };
        AmbientReport {
            counts: met,
            total: vec![1; POINTS.len()],
            under: vec![counts; POINTS.len()],
            ..AmbientReport::default()
        }
    }

    fn shard(seeds: u64, last: &AmbientReport) -> Vec<String> {
        let mut fold = AmbientFold::default();
        for _ in 1..seeds {
            fold.absorb(&AmbientReport::default());
        }
        fold.absorb(last);
        fold.shard_end_clauses()
    }

    /// Every shard of a split sweep holds both cell counts, near half each.
    #[test]
    fn a_shard_holds_both_cell_counts() {
        for shards in [1, 2, 4, 8_usize] {
            for first in 0..shards {
                let seeds = (0xA3B1_0000..0xA3B1_07D0_u64).skip(first).step_by(shards);
                let (of, two) = seeds
                    .fold((0, 0), |(of, two), seed| (of + 1, two + u32::from(cells_of(seed) == 2)));
                assert!(
                    (of * 2 / 5..=of * 3 / 5).contains(&two),
                    "{first}/{shards}: {two} of {of}"
                );
            }
        }
    }

    /// The coverage line counts strikes and the lives that had one, and keeps
    /// the longest life's steps.
    #[test]
    fn the_coverage_line_counts_strikes_and_lives() {
        let mut fold = AmbientFold::default();
        for steps in [3, 9, 5] {
            let mut report = if steps == 9 { AmbientReport::default() } else { struck(&[]) };
            report.ql.scheduler_steps = steps;
            fold.absorb(&report);
        }
        let line = fold.coverage();
        assert!(line.starts_with("3 seeds, most steps a life 9, ended_budget=2 "), "{line}");
        assert!(line.contains(&format!(" {}=2/2{{}}", POINTS[0].name)), "{line}");
    }

    /// A shard names each point that never struck and each count no life
    /// met; past its second bound, each command of a point's row under which
    /// it never struck. Under its first bound it judges nothing.
    #[test]
    fn a_point_that_never_struck_under_its_command_is_named() {
        let none = AmbientReport::default();
        assert_eq!(shard(SHARD_SEEDS_JUDGED - 1, &none), Vec::<String>::new());
        let counts = Counts::default().rows().len();
        assert_eq!(shard(SHARD_SEEDS_JUDGED, &none).len(), POINTS.len() + counts);
        assert_eq!(shard(SHARD_SEEDS_JUDGED, &struck(&[])), Vec::<String>::new());
        let owed: usize = POINTS.iter().map(|point| point.under.len()).sum();
        assert_eq!(shard(COMMAND_SEEDS_JUDGED, &struck(&[])).len(), owed);
        // A point that never struck is named once, not again by its commands.
        assert_eq!(shard(COMMAND_SEEDS_JUDGED, &none).len(), POINTS.len() + counts);
        let every: Vec<Command> = POINTS.iter().flat_map(|p| p.under).copied().collect();
        assert_eq!(shard(COMMAND_SEEDS_JUDGED, &struck(&every)), Vec::<String>::new());
    }
}
