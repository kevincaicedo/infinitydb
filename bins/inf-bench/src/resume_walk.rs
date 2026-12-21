//! `inf-bench resume-walk`: what a resume pass's walk of the connection slab costs the cell's
//! iterations (ADR-0229 D7), the reading that decides whether a list of the resuming readers is
//! worth building.
//!
//! Workload: a node of two cells. On one cell a client pipelines `SET`s of 1 MiB to keys the other
//! owns, 64 a round without reading, then reads every reply: each meets its queue's byte mark, so
//! each is a stop, a resume and a pass, whose lap visits every slot. Beside it on that cell sit
//! 2,500 idle connections, or none. Estimator and scope: that cell's iteration p99.9, in µs, from
//! its `INFO loophist`, two snapshots subtracted around the window; one cell, one population.
//! Resolution: one bucket of the cell's histogram. Legs: the candidate beside the idle connections
//! (`walk`), the candidate beside none (`bare`) and the base beside them (`base`), each round in
//! another order, one node at a time, every sample kept; an arm's legs are its same-binary control,
//! whose p99.9 lie within 5 % of their median, else the run is invalid. Verdict: fired when the
//! walk's median passes the bare's by more than the largest arm's spread and one bucket; the base's
//! reading is printed beside it and decides nothing. Liveness, checked before the verdict: the
//! candidate's whole laps in the window, the base's queue at its mark, every idle connection's
//! `PING` answered after it, and the generator under 70 % of a CPU.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::cli::Flags;
use crate::gaterun::loop_scrape::LoopScraper;
use crate::gaterun::{CLOCK_TICKS_PER_S, env_gate, median, read_proc, spawn_infinityd};
use crate::loop_histogram::{Snapshot, window_quantile};
use crate::resp::{connect, encode_command, parse_info, request};

const CELLS: u16 = 2;
const IDLE: usize = 2_500;
/// Whole laps a candidate's window holds at least, else its passes were no population.
const LAPS_MIN: u64 = 1_000;
/// The queue's byte mark, which the base's queue meets though it counts no lap.
const MARK_BYTES: u64 = 1 << 20;
/// The most an arm's p99.9 may spread, a fraction of its median, and the most of one CPU the
/// generator may take.
const SPREAD_MAX: f64 = 0.05;
const GENERATOR_MAX: f64 = 0.70;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arm {
    Walk,
    Bare,
    Base,
}

const ARMS: [Arm; 3] = [Arm::Walk, Arm::Bare, Arm::Base];

impl Arm {
    fn name(self) -> &'static str {
        match self {
            Arm::Walk => "walk",
            Arm::Bare => "bare",
            Arm::Base => "base",
        }
    }

    fn idle(self) -> usize {
        match self {
            Arm::Walk | Arm::Base => IDLE,
            Arm::Bare => 0,
        }
    }
}

/// One leg's reading.
#[derive(Clone, Copy, Debug)]
struct Leg {
    arm: Arm,
    samples: u64,
    p50_us: u64,
    p99_us: u64,
    p999_us: u64,
    /// The width of the p99.9's bucket.
    bucket_us: u64,
    passes: u64,
    laps: u64,
    queue_bytes_max: u64,
    generator: f64,
}

impl Leg {
    /// The leg's sample as the run keeps it: every reading, the verdict's or not.
    fn line(&self) -> String {
        format!(
            "{} iterations {} p50_us {} p99_us {} p999_us {} passes {} laps {} queue_bytes_max {} \
             generator {:.2}",
            self.arm.name(),
            self.samples,
            self.p50_us,
            self.p99_us,
            self.p999_us,
            self.passes,
            self.laps,
            self.queue_bytes_max,
            self.generator
        )
    }
}

struct Options {
    base: String,
    candidate: String,
    pin_start: Option<String>,
    rounds: usize,
    window: Duration,
    warmup: Duration,
    value_bytes: usize,
    in_flight: usize,
}

/// 0 the walk is under, 1 it fired, 2 no verdict.
pub(crate) fn cmd_resume_walk(args: &[String]) -> u8 {
    run(args).unwrap_or_else(|why| {
        println!("RESUME-WALK NO VERDICT: {why}");
        2
    })
}

fn run(args: &[String]) -> Result<u8, String> {
    if !cfg!(target_os = "linux") {
        return Err("the walk reads a Linux node".into());
    }
    let known = [
        "base",
        "candidate",
        "pin-start",
        "rounds",
        "duration-s",
        "warmup-s",
        "value-bytes",
        "in-flight",
        "allow-dirty",
        "unsafe-env",
    ];
    let flags = Flags::parse(args, &["allow-dirty", "unsafe-env"], &known)?;
    let options = Options {
        base: flags.require("base")?.into(),
        candidate: flags.require("candidate")?.into(),
        pin_start: flags.get("pin-start").map(str::to_owned),
        rounds: flags.usize_or("rounds", 4)?,
        window: Duration::from_secs(flags.u64_or("duration-s", 30)?),
        warmup: Duration::from_secs(flags.u64_or("warmup-s", 5)?),
        value_bytes: flags.usize_or("value-bytes", 1 << 20)?,
        in_flight: flags.usize_or("in-flight", 64)?,
    };
    if options.rounds == 0 || options.in_flight == 0 || options.window.is_zero() {
        return Err("--rounds, --in-flight and --duration-s are 1 or more".into());
    }
    let quiet = env_gate(&flags)?;
    let mut legs = Vec::new();
    for round in 0..options.rounds {
        for at in 0..ARMS.len() {
            let leg = leg(&options, ARMS[(round + at) % ARMS.len()])?;
            println!("resume-walk: round {round} {}", leg.line());
            legs.push(leg);
        }
    }
    let (line, code) = verdict(&legs);
    println!("{line}{}", if quiet { "" } else { " (the box was not admitted: no claim)" });
    Ok(code)
}

/// The run's one line and its exit code, from the legs alone.
fn verdict(legs: &[Leg]) -> (String, u8) {
    for leg in legs {
        let name = leg.arm.name();
        let engaged = match leg.arm {
            Arm::Walk | Arm::Bare => leg.laps >= LAPS_MIN,
            Arm::Base => leg.queue_bytes_max >= MARK_BYTES,
        };
        if !engaged {
            let (laps, bytes) = (leg.laps, leg.queue_bytes_max);
            let read = format!("{laps} whole laps, a queue of {bytes} B at most");
            return (format!("VACUOUS resume-walk-unengaged: a {name} leg read {read}"), 2);
        }
        if leg.generator >= GENERATOR_MAX {
            let share = leg.generator * 100.0;
            return (format!("INVALID generator: {share:.0} % of a CPU on a {name} leg"), 2);
        }
    }
    let mut medians = [0.0; 3];
    let mut spread_max = 0.0f64;
    for (arm, middle) in ARMS.into_iter().zip(&mut medians) {
        let mut read: Vec<f64> =
            legs.iter().filter(|leg| leg.arm == arm).map(|leg| leg.p999_us as f64).collect();
        read.sort_by(f64::total_cmp);
        let (Some(least), Some(most)) = (read.first().copied(), read.last().copied()) else {
            return (format!("INVALID legs: no {} leg", arm.name()), 2);
        };
        *middle = median(&mut read);
        let spread = most - least;
        if spread > SPREAD_MAX * *middle {
            let name = arm.name();
            return (format!("INVALID spread: the {name} arm read {least} to {most} us"), 2);
        }
        spread_max = spread_max.max(spread);
    }
    let bucket = legs.iter().map(|leg| leg.bucket_us).max().unwrap_or(0) as f64;
    let [walk, bare, base] = medians;
    let over = walk - bare;
    let figures = format!(
        "p99.9 {walk} us beside {IDLE} idle connections, {bare} us beside none, over by {over} us \
         against a spread of {spread_max} and a bucket of {bucket}; the base {base} us"
    );
    if over > spread_max + bucket {
        (format!("RESUME-WALK-FIRED: {figures}"), 1)
    } else {
        (format!("RESUME-WALK-UNDER: {figures}"), 0)
    }
}

fn cell_of(stream: &mut TcpStream) -> Result<u16, String> {
    let info = parse_info(&request(stream, &[b"INFO", b"server"])?);
    let cell = info.get("cell").and_then(|cell| cell.parse().ok()).filter(|&cell| cell < CELLS);
    cell.ok_or_else(|| "INFO names no cell".into())
}

/// `count` connections on `cell`, each kept once `INFO` places it there.
fn on_cell(port: u16, cell: u16, count: usize) -> Result<Vec<TcpStream>, String> {
    let mut kept = Vec::with_capacity(count);
    for _ in 0..512 + 16 * count {
        if kept.len() == count {
            return Ok(kept);
        }
        let mut stream = connect("127.0.0.1", port)?;
        if cell_of(&mut stream)? == cell {
            kept.push(stream);
        }
    }
    Err(format!("{} of {count} connections reached cell {cell}", kept.len()))
}

fn answers(stream: &mut TcpStream) -> Result<(), String> {
    match request(stream, &[b"PING"])?.as_slice() {
        b"+PONG\r\n" => Ok(()),
        other => Err(format!("a PING read {:?}", String::from_utf8_lossy(other))),
    }
}

/// `key`'s slot, as Redis names it: CRC-16/XMODEM of the key, over 16,384 slots.
fn slot_of(key: &[u8]) -> u16 {
    let step = |crc: u16| if crc & 0x8000 == 0 { crc << 1 } else { (crc << 1) ^ 0x1021 };
    let crc = key
        .iter()
        .fold(0u16, |crc, &byte| (0..8).fold(crc ^ (u16::from(byte) << 8), |crc, _| step(crc)));
    crc % 16_384
}

/// A round of `SET`s whose keys `cell` does not own: a node of two cells splits the slots in half.
fn round_of_sets(cell: u16, options: &Options) -> Vec<u8> {
    let value = vec![b'v'; options.value_bytes];
    let (mut round, mut sets, mut number) = (Vec::new(), 0, 0);
    while sets < options.in_flight {
        let key = format!("walk:{number}");
        number += 1;
        if u32::from(slot_of(key.as_bytes())) * u32::from(CELLS) / 16_384 != u32::from(cell) {
            round.extend(encode_command(&[b"SET", key.as_bytes(), &value]));
            sets += 1;
        }
    }
    round
}

/// The pipeliner: a round written without a read, then its replies, until `done`.
fn pipeline(
    stream: &mut TcpStream,
    round: &[u8],
    sets: usize,
    done: &AtomicBool,
) -> Result<(), String> {
    let owed = b"+OK\r\n".repeat(sets);
    let mut read = vec![0u8; owed.len()];
    while !done.load(Ordering::Relaxed) {
        stream.write_all(round).map_err(|e| format!("a round's write: {e}"))?;
        stream.read_exact(&mut read).map_err(|e| format!("a round's replies: {e}"))?;
        if read != owed {
            return Err("a SET was not answered +OK".into());
        }
    }
    Ok(())
}

/// The cell's counters `names`, read on `stream`; one a build does not count reads 0.
fn counters<const N: usize>(s: &mut TcpStream, names: [&str; N]) -> Result<[u64; N], String> {
    let info = parse_info(&request(s, &[b"INFO", b"tripwires"])?);
    Ok(names.map(|name| info.get(name).and_then(|value| value.parse().ok()).unwrap_or(0)))
}

fn snapshot(scraper: &mut LoopScraper) -> Result<Snapshot, String> {
    scraper.fresh()?.pop().ok_or_else(|| "no loop histogram".into())
}

fn leg(options: &Options, arm: Arm) -> Result<Leg, String> {
    let bin = match arm {
        Arm::Walk | Arm::Bare => &options.candidate,
        Arm::Base => &options.base,
    };
    let extra: Vec<&str> = options.pin_start.iter().flat_map(|at| ["--pin-start", at]).collect();
    let guard = spawn_infinityd(bin, CELLS, &extra)?;
    let mut pipeliner = connect("127.0.0.1", guard.port)?;
    let cell = cell_of(&mut pipeliner)?;
    let mut observers = on_cell(guard.port, cell, 2)?;
    let mut scraper = LoopScraper::of(observers.pop().ok_or("no observer")?);
    let mut observer = observers.pop().ok_or("no observer")?;
    let mut idle = on_cell(guard.port, cell, arm.idle())?;
    idle.iter_mut().try_for_each(answers)?;
    let round = round_of_sets(cell, options);
    let done = AtomicBool::new(false);
    let names = ["resume_passes", "resume_laps", "conn_queue_bytes_max"];
    let ticks = || read_proc(std::process::id(), None).map(|read| read.cpu_ticks());
    let (before, after, counts, share) = std::thread::scope(|scope| {
        let client = scope.spawn(|| pipeline(&mut pipeliner, &round, options.in_flight, &done));
        let measured = (|| {
            std::thread::sleep(options.warmup);
            let begin = counters(&mut observer, names)?;
            let before = snapshot(&mut scraper)?;
            let (at, spent) = (Instant::now(), ticks().map_err(|e| format!("{e:?}"))?);
            std::thread::sleep(options.window);
            let after = snapshot(&mut scraper)?;
            let spent = ticks().map_err(|e| format!("{e:?}"))? - spent;
            let share = spent as f64 / CLOCK_TICKS_PER_S as f64 / at.elapsed().as_secs_f64();
            let end = counters(&mut observer, names)?;
            Ok::<_, String>((before, after, [end[0] - begin[0], end[1] - begin[1], end[2]], share))
        })();
        done.store(true, Ordering::Relaxed);
        client.join().map_err(|_| "the pipeliner panicked")??;
        measured
    })?;
    idle.iter_mut().try_for_each(answers).map_err(|e| format!("an idle connection: {e}"))?;
    let [p50, p99, p999] = [500, 990, 999].map(|rank| window_quantile(&before, &after, rank));
    let (p50, p99, p999) = (p50?, p99?, p999?);
    Ok(Leg {
        arm,
        samples: after.samples - before.samples,
        p50_us: p50.upper_us,
        p99_us: p99.upper_us,
        p999_us: p999.upper_us,
        bucket_us: p999.width_us,
        passes: counts[0],
        laps: counts[1],
        queue_bytes_max: counts[2],
        generator: share,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Four rounds of legs whose p99.9 are `walk`, `bare` and `base`, a bucket of 8 µs.
    fn legs(walk: [u64; 4], bare: [u64; 4], base: [u64; 4]) -> Vec<Leg> {
        let read = |arm, p999_us| Leg {
            arm,
            samples: 1_000_000,
            p50_us: 10,
            p99_us: 100,
            p999_us,
            bucket_us: 8,
            passes: 30_000,
            laps: 30_000,
            queue_bytes_max: MARK_BYTES + 100,
            generator: 0.3,
        };
        let arms = [(Arm::Walk, walk), (Arm::Bare, bare), (Arm::Base, base)];
        arms.into_iter().flat_map(|(arm, p)| p.map(|p999| read(arm, p999))).collect()
    }

    const EVEN: [u64; 4] = [300, 304, 300, 304];

    /// CRC-16/XMODEM's check value.
    #[test]
    fn a_keys_slot_is_its_crc() {
        assert_eq!(slot_of(b"123456789"), 0x31C3);
    }

    /// Past the bare's median by the spread and a bucket is under; a microsecond more fires.
    #[test]
    fn the_verdict_turns_at_the_spread_and_a_bucket() {
        let (line, code) = verdict(&legs([312, 316, 312, 316], EVEN, [900; 4]));
        assert_eq!(code, 0, "over by the 4 of spread and the 8 of a bucket: {line}");
        let (line, code) = verdict(&legs([313, 317, 313, 317], EVEN, [900; 4]));
        assert!(code == 1 && line.starts_with("RESUME-WALK-FIRED:"), "{line}");
        let (line, code) = verdict(&legs([200; 4], EVEN, EVEN));
        assert!(code == 0 && line.starts_with("RESUME-WALK-UNDER:"), "a faster walk: {line}");
    }

    /// A noisy arm, a hot generator, a missing arm and a population that never met the mark are no
    /// verdict, each named, however far the walk reads.
    #[test]
    fn a_run_that_proves_nothing_is_no_verdict() {
        let fired = || legs([600; 4], EVEN, EVEN);
        let mut cases =
            vec![(legs([600; 4], [300, 300, 300, 317], EVEN), "INVALID spread: the bare")];
        let mut hot = fired();
        hot[5].generator = GENERATOR_MAX;
        cases.push((hot, "INVALID generator"));
        cases.push((fired().split_off(4), "INVALID legs: no walk"));
        let mut still = fired();
        still[2].laps = LAPS_MIN - 1;
        cases.push((still, "VACUOUS resume-walk-unengaged: a walk"));
        let mut unmarked = fired();
        unmarked[9].queue_bytes_max = MARK_BYTES - 1;
        cases.push((unmarked, "VACUOUS resume-walk-unengaged: a base"));
        for (legs, named) in cases {
            let (line, code) = verdict(&legs);
            assert!(code == 2 && line.starts_with(named), "{named}: {line}");
        }
    }
}
