//! User instructions an operation, by `perf stat` over a child process: the
//! difference of a run of 2N operations and one of N, so the fixture, the
//! loader and the exit cancel.

use std::process::{Command, ExitCode};

use inf_doc::path::EntryMeter;

use crate::points::{Point, Spec, specs};
use crate::reading::{PLANT_EVERY, Plant, Reading, Unit, Work, judge};

pub const CHILD: &str = "child";
const REPLICATES: usize = 3;
/// A performance core: a hybrid box counts its two core types apart.
const CORE: &str = "2";
/// What N operations are sized to: large against the few thousand
/// instructions by which two runs of a process differ.
const BATCH_INSTRUCTIONS: u64 = 30_000_000;

#[derive(Copy, Clone, PartialEq, Eq)]
enum Leg {
    Shipped,
    /// One operation more for each [`PLANT_EVERY`] counted.
    Slower,
    /// Counts its operations and does none.
    Idle,
}

impl Leg {
    fn name(self) -> &'static str {
        match self {
            Leg::Shipped => "shipped",
            Leg::Slower => "slower",
            Leg::Idle => "idle",
        }
    }
}

/// `child <spec index> <operations> <leg>`: exits 1 when the operations'
/// answers do not add up, so a loop that did nothing is no reading.
pub fn child(args: &[&str]) -> Result<ExitCode, String> {
    let [index, operations, leg] = args else { return Err(format!("child: {args:?}")) };
    let index: usize = index.parse().map_err(|error| format!("child index: {error}"))?;
    let operations: u64 = operations.parse().map_err(|error| format!("child count: {error}"))?;
    let point = Point::build(specs()[index]);
    let mut sum = 0u64;
    for operation in 0..operations {
        if *leg != Leg::Idle.name() {
            sum = sum.wrapping_add(point.run(&mut EntryMeter::new()).digest);
        }
        if *leg == Leg::Slower.name() && operation % PLANT_EVERY == 0 {
            std::hint::black_box(point.run(&mut EntryMeter::new()));
        }
    }
    let whole = sum == point.expected.wrapping_mul(operations);
    Ok(ExitCode::from(u8::from(!whole)))
}

pub fn readings() -> Result<Vec<Reading>, String> {
    let read = |(index, spec): (usize, Spec)| {
        let point = Point::build(spec);
        let work = Work::of(&point);
        let (text_bytes, tape_bytes) = (point.text_bytes, point.tape_bytes);
        drop(point);
        let cost =
            legs(index, &work, Leg::Shipped).and_then(|[a, b]| judge(Unit::Instructions, &a, &b));
        Reading { spec, text_bytes, tape_bytes, work, cost }
    };
    std::process::Command::new("perf")
        .arg("--version")
        .output()
        .map_err(|error| format!("perf: {error}"))?;
    Ok(specs().into_iter().enumerate().map(read).collect())
}

/// Both plants on the cheapest point, where they are hardest to see.
pub fn plants() -> Result<Vec<Plant>, String> {
    let index = 0;
    let work = Work::of(&Point::build(specs()[index]));
    let slower = legs(index, &work, Leg::Slower).map(|[a, b]| {
        judge(Unit::Instructions, &a, &b).map_or_else(|why| why, |_| String::new())
    })?;
    let idle = instructions(index, 100, Leg::Idle).err().unwrap_or_default();
    Ok(vec![
        Plant { name: "a leg a twentieth slower", seen: !slower.is_empty(), said: slower },
        Plant { name: "a leg that does nothing", seen: !idle.is_empty(), said: idle },
    ])
}

/// Each leg's samples; the first is always the shipped work.
fn legs(index: usize, work: &Work, second: Leg) -> Result<[Vec<f64>; 2], String> {
    let operations = (BATCH_INSTRUCTIONS / work.rough_instructions()).max(4);
    let mut samples = [Vec::new(), Vec::new()];
    for _ in 0..REPLICATES {
        for (samples, leg) in samples.iter_mut().zip([Leg::Shipped, second]) {
            let one = instructions(index, operations, leg)?;
            let two = instructions(index, operations * 2, leg)?;
            samples.push(two.saturating_sub(one) as f64 / operations as f64);
        }
    }
    Ok(samples)
}

fn instructions(index: usize, operations: u64, leg: Leg) -> Result<u64, String> {
    let program = std::env::current_exe().map_err(|error| format!("this program: {error}"))?;
    let output = Command::new("taskset")
        .args(["-c", CORE, "perf", "stat", "-x,", "-e", "instructions:u", "--"])
        .arg(program)
        .args([CHILD, &index.to_string(), &operations.to_string(), leg.name()])
        .env("LC_ALL", "C")
        .output()
        .map_err(|error| format!("taskset perf: {error}"))?;
    let said = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(format!("UNREAD: the child ended {}", output.status));
    }
    counted(&said).ok_or_else(|| format!("UNREAD: perf counted no whole run: {}", said.trim()))
}

/// The one counter that ran, and ran all the time: `perf stat -x,` prints a
/// line per core type, its value first and the share of time counted fifth.
fn counted(said: &str) -> Option<u64> {
    let mut whole = said.lines().filter_map(|line| {
        let fields: Vec<&str> = line.split(',').collect();
        let instructions = fields.get(2)?.contains("instructions");
        let value: u64 = fields[0].parse().ok()?;
        (instructions && *fields.get(4)? == "100.00").then_some(value)
    });
    let value = whole.next()?;
    whole.next().is_none().then_some(value)
}
