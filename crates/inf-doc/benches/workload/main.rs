#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "benchmark: clocks, processes and files outside cell code (ADR-0144 D5)"
)]
//! What a document's bytes, keys and elements cost one command: four curves,
//! each point with a control, and the verdict drawn from them.
//!
//! ```text
//! cargo bench -p inf-doc --bench workload -- counts [--out <new directory>]
//! cargo bench -p inf-doc --bench workload -- times <ns of one command> [--out <new directory>]
//! ```
//!
//! `counts` reads user instructions under `perf stat`, entries charged,
//! allocations and bytes written: a busy box does not move them. `times`
//! reads nanoseconds and wants a quiet one. Each point is read as two legs of
//! the same work, interleaved; legs that disagree leave the point `UNREAD`,
//! and a plant that does a twentieth more in one leg must be seen to.
//!
//! Exit: 0 every point read, 1 a plant was not seen, 2 a point is unread, the
//! box was too loud to show a plant, or the run could not start. With no mode, as under
//! `cargo test --benches`, each point answers once and nothing is measured.

mod counts;
mod points;
mod reading;
mod times;
mod verdict;

#[allow(dead_code, unused_imports)] // shared generator also contains its CLI and witness tests
#[path = "../../../../bins/inf-bench/src/doc_corpus.rs"]
mod doc_corpus;

use std::path::PathBuf;
use std::process::ExitCode;

use inf_alloc::CountingAllocator;
use inf_doc::path::EntryMeter;

use points::{Point, specs};
use reading::{Reading, Seen, Unit};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator::new();

fn main() -> ExitCode {
    // Cargo adds `--bench` to every bench it runs.
    let args: Vec<String> = std::env::args().skip(1).filter(|arg| arg != "--bench").collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let ran = match args[..] {
        [] => answers_hold(),
        [counts::CHILD, ref rest @ ..] => counts::child(rest),
        ["counts", ref rest @ ..] => {
            measured(Unit::Instructions, verdict::COMMAND_INSTRUCTIONS, rest)
        }
        ["times", command_ns, ref rest @ ..] => match command_ns.parse::<f64>() {
            Ok(command_ns) if command_ns > 0.0 => measured(Unit::Nanoseconds, command_ns, rest),
            _ => Err(format!("times: {command_ns:?} is no command's nanoseconds")),
        },
        _ => Err(format!("{args:?} is neither counts nor times <ns of one command>")),
    };
    match ran {
        Ok(code) => code,
        Err(message) => {
            eprintln!("workload: {message}");
            ExitCode::from(2)
        }
    }
}

fn answers_hold() -> Result<ExitCode, String> {
    for spec in specs() {
        let point = Point::build(spec);
        let answer = point.run(&mut EntryMeter::new());
        assert_eq!(answer.digest, point.expected, "{spec:?}");
    }
    println!("workload: {} points answer as serde_json does; nothing measured", specs().len());
    Ok(ExitCode::SUCCESS)
}

fn measured(unit: Unit, command: f64, rest: &[&str]) -> Result<ExitCode, String> {
    let out = match rest {
        [] => None,
        ["--out", directory] => Some(PathBuf::from(directory)),
        _ => return Err(format!("unknown arguments {rest:?} (--out <new directory>)")),
    };
    // Written once: a second run never overwrites the first one's evidence.
    if let Some(directory) = &out {
        std::fs::create_dir(directory)
            .map_err(|error| format!("--out {}: {error}", directory.display()))?;
    }
    let (planted, readings) = match unit {
        Unit::Instructions => (counts::plants()?, counts::readings()),
        Unit::Nanoseconds => (times::plants(), times::readings()),
    };
    let report = report(unit, command, &planted, &readings);
    print!("{report}");
    if let Some(directory) = &out {
        let path = directory.join(format!("{}.md", unit.name()));
        std::fs::write(&path, &report).map_err(|error| format!("{}: {error}", path.display()))?;
    }
    let showed = |seen| planted.iter().any(|plant| plant.seen == seen);
    let unread = readings.iter().any(|reading| reading.cost.is_err());
    Ok(ExitCode::from(if showed(Seen::No) {
        1
    } else if showed(Seen::Loud) || unread {
        2
    } else {
        0
    }))
}

fn report(unit: Unit, command: f64, planted: &[reading::Plant], readings: &[Reading]) -> String {
    let mut out = format!("# What a document's shape costs one command: {}\n\n", unit.name());
    out.push_str(&environment());
    for plant in planted {
        let seen = match plant.seen {
            Seen::Yes => "seen",
            Seen::Loud => "unread, the box is loud: no figure below is evidence",
            Seen::No => "NOT SEEN: no figure below is evidence",
        };
        out.push_str(&format!("- plant, {}: {seen} ({})\n", plant.name, plant.said));
    }
    out.push('\n');
    out.push_str(&reading::table(unit, readings));
    out.push('\n');
    out.push_str(&verdict::table(unit, command, readings));
    out
}

fn environment() -> String {
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let cpuinfo = read("/proc/cpuinfo");
    let model = cpuinfo.lines().find(|line| line.starts_with("model name")).unwrap_or("unknown");
    let governor = read("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor");
    format!(
        "- box: {}; kernel {}; governor {}; load {}\n",
        model.trim_start_matches(|c: char| c != ':').trim_start_matches([':', ' ']),
        read("/proc/sys/kernel/osrelease").trim(),
        governor.trim(),
        read("/proc/loadavg").trim(),
    )
}
