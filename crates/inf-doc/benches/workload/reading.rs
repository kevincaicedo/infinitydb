//! One point's reading: two legs of the same work, and whether they agree.

use inf_doc::limits::PATH_WALK_ENTRIES_MAX;
use inf_doc::path::EntryMeter;

use crate::points::{Point, Spec};
use crate::{ALLOC, verdict};

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Unit {
    Instructions,
    Nanoseconds,
}

impl Unit {
    pub fn name(self) -> &'static str {
        match self {
            Unit::Instructions => "instructions",
            Unit::Nanoseconds => "nanoseconds",
        }
    }

    /// How far apart the two legs' medians may stand, and how wide one
    /// point's samples may spread, as a fraction of the cost. Both are under
    /// half of what a plant adds ([`PLANT_EVERY`]).
    fn budget(self) -> Budget {
        match self {
            Unit::Instructions => Budget { control: 0.005, spread: 0.01 },
            Unit::Nanoseconds => Budget { control: 0.02, spread: 0.05 },
        }
    }
}

#[derive(Copy, Clone)]
struct Budget {
    control: f64,
    spread: f64,
}

/// A planted leg does one operation more for each of these it counts.
pub const PLANT_EVERY: u64 = 20;

/// A violation put in on purpose, and whether the instrument went red on it.
pub struct Plant {
    pub name: &'static str,
    pub seen: Seen,
    pub said: String,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Seen {
    Yes,
    /// A leg is wider than the budget with no other beside it: the box was
    /// loud, and the run says nothing of the instrument.
    Loud,
    No,
}

impl Plant {
    /// Leg `b` a twentieth slower than `a` is seen by the control alone: the
    /// check of the spread of both would refuse it too, and vouches for
    /// nothing here.
    pub fn slower(unit: Unit, a: &[f64], b: &[f64]) -> Plant {
        let read = judge(unit, a, b);
        let loud = |leg| matches!(judge(unit, leg, leg), Err(Unread::Spread { .. }));
        let seen = if matches!(read, Err(Unread::Legs { .. })) {
            Seen::Yes
        } else if loud(a) || loud(b) {
            Seen::Loud
        } else {
            Seen::No
        };
        let said = read.map_or_else(|why| why.to_string(), |cost| format!("read as {cost:?}"));
        Plant { name: "a leg a twentieth slower", seen, said }
    }
}

#[derive(Copy, Clone, Debug)]
pub struct Cost {
    pub value: f64,
    pub control: f64,
    pub spread: f64,
}

/// What one operation counts, whatever the box does.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Work {
    pub entries: u64,
    pub allocations: u64,
    pub requested_bytes: u64,
    pub written_bytes: u64,
}

impl Work {
    pub fn of(point: &Point) -> Work {
        let mut meter = EntryMeter::new();
        let (allocations, bytes) = (ALLOC.thread_allocations(), ALLOC.thread_bytes());
        let answer = point.run(&mut meter);
        let work = Work {
            entries: PATH_WALK_ENTRIES_MAX - meter.left(),
            allocations: ALLOC.thread_allocations() - allocations,
            requested_bytes: ALLOC.thread_bytes() - bytes,
            written_bytes: answer.written_bytes,
        };
        assert_eq!(answer.digest, point.expected, "a point answers as serde_json does");
        work
    }

    /// About how many instructions one operation is: what sizes a batch, and
    /// nothing else.
    pub fn rough_instructions(&self) -> u64 {
        500 + 15 * self.entries + self.written_bytes / 16
    }
}

/// Why a point has no cost: which check refused it.
#[derive(Clone, PartialEq, Debug)]
pub enum Unread {
    NoCost,
    /// The legs' medians stand this far apart, over the bar.
    Legs {
        apart: f64,
        most: f64,
    },
    /// The middle half of the samples is this wide, over the bar.
    Spread {
        wide: f64,
        most: f64,
    },
    /// The operations' answers did not add up.
    Answers,
    /// The counter or the child did not run whole.
    Run(String),
}

impl std::fmt::Display for Unread {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let percent = |share: f64| share * 100.0;
        match self {
            Unread::NoCost => write!(out, "UNREAD: no cost"),
            Unread::Legs { apart, most } => {
                write!(
                    out,
                    "UNREAD: legs {:.2} % apart, {} at most",
                    percent(*apart),
                    percent(*most)
                )
            }
            Unread::Spread { wide, most } => {
                write!(
                    out,
                    "UNREAD: samples spread {:.2} %, {} at most",
                    percent(*wide),
                    percent(*most)
                )
            }
            Unread::Answers => write!(out, "UNREAD: the answers do not add up"),
            Unread::Run(why) => write!(out, "UNREAD: {why}"),
        }
    }
}

pub struct Reading {
    pub spec: Spec,
    pub text_bytes: u64,
    pub tape_bytes: u64,
    pub work: Work,
    /// The cost, or why there is none.
    pub cost: Result<Cost, Unread>,
}

/// The two legs' samples as one cost, or the budget they broke.
pub fn judge(unit: Unit, a: &[f64], b: &[f64]) -> Result<Cost, Unread> {
    let budget = unit.budget();
    let mut all = [a, b].concat();
    let value = median(&mut all);
    if value <= 0.0 {
        return Err(Unread::NoCost);
    }
    let control = (median(&mut a.to_vec()) - median(&mut b.to_vec())).abs() / value;
    // `all` is sorted: the middle half's width.
    let spread = (all[all.len() * 3 / 4] - all[all.len() / 4]) / value;
    if control > budget.control {
        return Err(Unread::Legs { apart: control, most: budget.control });
    }
    if spread > budget.spread {
        return Err(Unread::Spread { wide: spread, most: budget.spread });
    }
    Ok(Cost { value, control, spread })
}

/// What a run ends with: 1 a plant was not seen, so no figure of it counts; 2
/// a plant or a point was not read, so the run is taken again.
pub fn exit_code(planted: &[Plant], readings: &[Reading]) -> u8 {
    let showed = |seen| planted.iter().any(|plant| plant.seen == seen);
    if showed(Seen::No) {
        1
    } else if showed(Seen::Loud) || readings.iter().any(|reading| reading.cost.is_err()) {
        2
    } else {
        0
    }
}

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(f64::total_cmp);
    let middle = samples.len() / 2;
    if samples.len() % 2 == 1 {
        samples[middle]
    } else {
        f64::midpoint(samples[middle - 1], samples[middle])
    }
}

pub fn table(unit: Unit, readings: &[Reading]) -> String {
    let mut out = format!(
        "| point | text B | tape B | entries | allocations | requested B | written B | {} | \
         control | spread |\n|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|\n",
        unit.name()
    );
    for reading in readings {
        let Work { entries, allocations, requested_bytes, written_bytes } = reading.work;
        let cost = match &reading.cost {
            Ok(Cost { value, control, spread }) => {
                format!("{value:.0} | {:.2} % | {:.2} %", control * 100.0, spread * 100.0)
            }
            Err(why) => format!("{why} | | "),
        };
        out.push_str(&format!(
            "| {} | {} | {} | {entries} | {allocations} | {requested_bytes} | {written_bytes} | \
             {cost} |\n",
            verdict::label(reading.spec),
            reading.text_bytes,
            reading.tape_bytes,
        ));
    }
    out
}
