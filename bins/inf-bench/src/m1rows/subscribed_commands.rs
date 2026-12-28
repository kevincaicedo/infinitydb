//! The commands and the deliveries of one cell, read apart: subscribers of
//! one channel that each keep commands out, under one publisher. What a
//! command pays its connection's reply account is in the first rate, and what
//! a message pays as it is charged and judged in the second (ADR-0249 D8,
//! D10).
//!
//! The instrument is specified before it measures:
//!
//! - **Estimator and scope.** Replies a second to the commands of
//!   [`SUBSCRIBERS`] RESP3 connections, [`COMMANDS_OUT`] of each out at a
//!   time, a `GET` and a `SET` of [`VALUE_BYTES`] in turn, and the messages
//!   a second they read, over [`WINDOW_S`] seconds after a warm-up its counts
//!   exclude. The publisher has one `PUBLISH` of as many bytes out at a time,
//!   so it gives way to a slower cell: a rate that falls is hidden in no sum,
//!   since neither is read for the other. One cell, a fresh node a leg.
//! - **Reading.** The candidate's median over the base's, each rate's own. A
//!   ratio under [`BAR`] is a `REJECT`.
//! - **Spread, with a same-binary control leg.** The base runs against itself
//!   first. Where either rate differs by more than [`CONTROL_SPREAD`] the row
//!   is `UNREAD`, and no leg of the candidate runs.
//! - **Interleaving.** Each replicate runs both builds, and the one that runs
//!   first alternates.
//! - **Both sides of the load.** The saturating resource is the cell's core,
//!   its CPU printed a leg. A leg whose generator kept its own CPUs over
//!   [`GENERATOR_BUSY_MAX`] busy reads the generator: `UNREAD`. So is a row
//!   with no `--pin-start`, whose node runs on the generator's CPUs.
//! - **Liveness, with its planted reds.** A leg that read no message is
//!   `VACUOUS`. A candidate built with `--cfg
//!   inf_canary_reply_reserve_allocates` is to lose on the commands, and one
//!   with `--cfg inf_canary_reply_push_allocates` on the deliveries.

use std::io::{Read as _, Write as _};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::fixed_window;
use crate::blobset::generator_cpu_ticks;
use crate::cli::Flags;
use crate::contention::PIN_STRIDE;
use crate::forkcost::{generator_affinity, placement, thread_siblings};
use crate::gaterun::{Measurements, median, spawn_serving};
use crate::node::{NodeBinary, RunNodes};
use crate::resp::{connect, encode_command, reply_len, request};

const SUBSCRIBERS: usize = 512;
const COMMANDS_OUT: usize = 16;
const VALUE_BYTES: usize = 64;
const WINDOW_S: u64 = 20;
/// The candidate's rate over the base's, at the least.
const BAR: f64 = 0.98;
/// How far the base may stand from itself.
const CONTROL_SPREAD: f64 = 0.01;
/// The share of its CPUs' time the generator may take.
const GENERATOR_BUSY_MAX: f64 = 0.90;
/// `USER_HZ`, what `/proc` counts CPU time in.
const CLOCK_TICKS_PER_S: f64 = 100.0;
const CHANNEL: &[u8] = b"fan:commands";

/// What one leg read.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Leg {
    commands_per_s: f64,
    messages_per_s: f64,
    /// Of the generator's CPUs' time.
    generator_busy: f64,
    node_cores: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Verdict {
    Pass(String),
    Reject(String),
    /// The instrument or the box is the finding.
    Unread(String),
    Vacuous(String),
}

/// A subscriber's counts, summed by the leg at its window's two ends.
#[derive(Default)]
struct Counts {
    replies: AtomicU64,
    messages: AtomicU64,
}

/// The whole frames of a stream read in pieces.
#[derive(Default)]
struct Frames {
    held: Vec<u8>,
    at: usize,
}

impl Frames {
    fn push(&mut self, bytes: &[u8]) {
        self.held.drain(..self.at);
        self.at = 0;
        self.held.extend_from_slice(bytes);
    }

    /// The next whole frame's first byte: its kind.
    fn kind(&mut self) -> Option<u8> {
        let length = reply_len(&self.held[self.at..])?;
        let kind = self.held[self.at];
        self.at += length;
        Some(kind)
    }
}

/// Subscriber `at`'s commands, in turn: a `SET` and a `GET` of each of its
/// keys, so each `GET` finds a value.
fn commands_of(at: usize) -> Vec<Vec<u8>> {
    let keys = (0..COMMANDS_OUT).map(|key| format!("subscribed:{at}:{key}").into_bytes());
    keys.flat_map(|key| {
        let set = encode_command(&[b"SET", &key, &[b'v'; VALUE_BYTES]]);
        [set, encode_command(&[b"GET", &key])]
    })
    .collect()
}

fn subscriber(port: u16) -> Result<TcpStream, String> {
    let mut stream = connect("127.0.0.1", port)?;
    request(&mut stream, &[b"HELLO", b"3"])?;
    let confirmed = request(&mut stream, &[b"SUBSCRIBE", CHANNEL])?;
    if !confirmed.starts_with(b">") {
        return Err(format!("not subscribed: {}", String::from_utf8_lossy(&confirmed)));
    }
    Ok(stream)
}

/// Keeps `commands` out on `stream`, in turn, and counts what it reads, until
/// `over` and the stream's end.
fn drive(
    mut stream: &TcpStream,
    commands: &[Vec<u8>],
    counts: &Counts,
    over: &AtomicBool,
) -> Result<(), String> {
    let ended = |why: String| if over.load(Ordering::Relaxed) { Ok(()) } else { Err(why) };
    let mut frames = Frames::default();
    let (mut turn, mut out) = (commands.iter().cycle(), 0);
    let (mut tx, mut chunk) = (Vec::new(), [0; 16 * 1024]);
    loop {
        tx.clear();
        for command in turn.by_ref().take(COMMANDS_OUT - out) {
            tx.extend_from_slice(command);
        }
        out = COMMANDS_OUT;
        if let Err(why) = stream.write_all(&tx) {
            return ended(format!("a subscriber's write: {why}"));
        }
        let got = match stream.read(&mut chunk) {
            Ok(0) => return ended("the node closed a subscriber".into()),
            Ok(got) => got,
            Err(why) => return ended(format!("a subscriber's read: {why}")),
        };
        frames.push(&chunk[..got]);
        let (mut replies, mut messages) = (0, 0);
        while let Some(kind) = frames.kind() {
            match kind {
                b'>' => messages += 1,
                b'-' => return Err("a command was refused".into()),
                _ => replies += 1,
            }
        }
        out -= replies;
        counts.replies.fetch_add(replies as u64, Ordering::Relaxed);
        counts.messages.fetch_add(messages, Ordering::Relaxed);
    }
}

/// One `PUBLISH` out at a time until `over`, each to every subscriber.
fn publish(port: u16, over: &AtomicBool) -> Result<(), String> {
    let mut publisher = connect("127.0.0.1", port)?;
    let told = format!(":{SUBSCRIBERS}\r\n").into_bytes();
    while !over.load(Ordering::Relaxed) {
        let count = request(&mut publisher, &[b"PUBLISH", CHANNEL, &[b'm'; VALUE_BYTES]])?;
        if count != told {
            let count = String::from_utf8_lossy(&count).into_owned();
            return Err(format!("a message reached {} of {SUBSCRIBERS}", count.trim()));
        }
    }
    Ok(())
}

/// One leg on a fresh node of `bin`, its cell on CPU `pin`.
fn leg(bin: &NodeBinary, pin: Option<usize>, window: Duration) -> Result<Leg, String> {
    let pin = pin.map(|cpu| cpu.to_string());
    let pinned: Vec<&str> = pin.iter().flat_map(|cpu| ["--pin-start", cpu.as_str()]).collect();
    let server = spawn_serving(bin, 1, &pinned)?;
    let streams =
        (0..SUBSCRIBERS).map(|_| subscriber(server.port)).collect::<Result<Vec<_>, String>>()?;
    let commands: Vec<Vec<Vec<u8>>> = (0..SUBSCRIBERS).map(commands_of).collect();
    let counts: Vec<Counts> = (0..SUBSCRIBERS).map(|_| Counts::default()).collect();
    let over = AtomicBool::new(false);
    let cpus = generator_affinity()?.len() as f64;
    let sum = || {
        let sum = |of: fn(&Counts) -> &AtomicU64| -> u64 {
            counts.iter().map(|counts| of(counts).load(Ordering::Relaxed)).sum()
        };
        (sum(|counts| &counts.replies), sum(|counts| &counts.messages))
    };
    std::thread::scope(|scope| {
        let drivers: Vec<_> = streams
            .iter()
            .zip(&commands)
            .zip(&counts)
            .map(|((stream, commands), counts)| {
                scope.spawn(|| drive(stream, commands, counts, &over))
            })
            .collect();
        let publisher = scope.spawn(|| publish(server.port, &over));
        let ran = || -> Result<(u64, u64), String> {
            Ok((
                generator_cpu_ticks()?,
                server.proc_sample().map_err(|e| e.to_string())?.cpu_ticks(),
            ))
        };
        std::thread::sleep(window / 20);
        let (began, before, ticks) = (Instant::now(), sum(), ran());
        std::thread::sleep(window);
        let (after, seconds, ticks_after) = (sum(), began.elapsed().as_secs_f64(), ran());
        over.store(true, Ordering::Relaxed);
        // Every thread ends before an error leaves the scope, which waits for them all.
        let published = publisher.join();
        for stream in &streams {
            let _ = stream.shutdown(Shutdown::Both);
        }
        for driver in drivers {
            driver.join().map_err(|_| "a subscriber panicked".to_string())??;
        }
        published.map_err(|_| "the publisher panicked".to_string())??;
        let (ticks, ticks_after) = (ticks?, ticks_after?);
        let cores =
            |from: u64, to: u64| to.saturating_sub(from) as f64 / CLOCK_TICKS_PER_S / seconds;
        Ok(Leg {
            commands_per_s: (after.0 - before.0) as f64 / seconds,
            messages_per_s: (after.1 - before.1) as f64 / seconds,
            generator_busy: cores(ticks.0, ticks_after.0) / cpus,
            node_cores: cores(ticks.1, ticks_after.1),
        })
    })
}

/// Why `leg` is no reading of a build.
fn void(leg: &Leg) -> Option<Verdict> {
    if leg.messages_per_s <= 0.0 {
        return Some(Verdict::Vacuous("a leg delivered no message".into()));
    }
    (leg.generator_busy > GENERATOR_BUSY_MAX).then(|| {
        let busy = leg.generator_busy * 100.0;
        Verdict::Unread(format!("the generator's CPUs were {busy:.0} % busy"))
    })
}

/// The commands' and the deliveries' ratio of `legs` over `base`.
fn ratios(base: &[Leg], legs: &[Leg]) -> [f64; 2] {
    let of = |legs: &[Leg], rate: fn(&Leg) -> f64| {
        median(&mut legs.iter().map(rate).collect::<Vec<f64>>())
    };
    [|leg: &Leg| leg.commands_per_s, |leg: &Leg| leg.messages_per_s]
        .map(|rate| of(legs, rate) / of(base, rate))
}

/// Whether the base against itself lets the candidate be read.
fn judge_control(control: &[Leg; 2]) -> Option<Verdict> {
    if let Some(void) = control.iter().find_map(void) {
        return Some(void);
    }
    let [commands, messages] = ratios(&control[..1], &control[1..]);
    let apart = (commands - 1.0).abs().max((messages - 1.0).abs());
    (apart > CONTROL_SPREAD).then(|| {
        Verdict::Unread(format!(
            "the base against itself: commands {commands:.4}, deliveries {messages:.4}"
        ))
    })
}

fn judge(base: &[Leg], candidate: &[Leg], pinned: bool) -> Verdict {
    if let Some(void) = base.iter().chain(candidate).find_map(void) {
        return void;
    }
    let [commands, messages] = ratios(base, candidate);
    let text = format!("commands {commands:.4}, deliveries {messages:.4} of the base's, bar {BAR}");
    if !pinned {
        return Verdict::Unread(format!("{text}: no --pin-start, the node shares the CPUs"));
    }
    if commands < BAR || messages < BAR { Verdict::Reject(text) } else { Verdict::Pass(text) }
}

/// The row: with `--baseline-bin` both builds and the verdict, else one leg of
/// `infinityd`, its rates disclosed.
pub(super) fn run(
    flags: &Flags,
    m: &mut Measurements,
    nodes: &RunNodes,
    (replicates, duration): (usize, u64),
) -> Result<(), String> {
    println!("\n== row: {SUBSCRIBERS} subscribers' commands under one publisher, one cell ==");
    let pin = match flags.get("pin-start") {
        Some(_) => {
            let start = flags.usize_or("pin-start", 0)?;
            placement(Some((start, PIN_STRIDE)), 1, &generator_affinity()?, &thread_siblings)?;
            Some(start)
        }
        None => None,
    };
    let window = fixed_window(duration, WINDOW_S);
    let mut read = |name: &str, bin: &NodeBinary| -> Result<Leg, String> {
        let leg = leg(bin, pin, window)?;
        let line = format!(
            "{name}: {:.0} commands/s, {:.0} deliveries/s, the cell {:.2} cores, the generator \
             {:.0} % of its CPUs",
            leg.commands_per_s,
            leg.messages_per_s,
            leg.node_cores,
            leg.generator_busy * 100.0
        );
        println!("  {line}");
        m.raw_section(&format!("subscribed commands {name}"), &line);
        Ok(leg)
    };
    let Some(baseline) = &nodes.baseline else {
        let leg = read("candidate", &nodes.candidate)?;
        m.set("loadgen:subscribed_commands_per_sec", leg.commands_per_s);
        m.set("loadgen:subscribed_deliveries_per_sec", leg.messages_per_s);
        match void(&leg) {
            Some(Verdict::Vacuous(why)) => m.fail(format!("subscribed commands: VACUOUS: {why}")),
            _ => m.note("subscribed commands: one build, no --baseline-bin: UNMEASURED"),
        }
        return Ok(());
    };
    let control = [read("control base 1", baseline)?, read("control base 2", baseline)?];
    let verdict = match judge_control(&control) {
        Some(unread) => unread,
        None => {
            let (mut base, mut candidate) = (Vec::new(), Vec::new());
            for replicate in 0..replicates {
                let mut one = |first: bool| -> Result<(), String> {
                    if first == replicate.is_multiple_of(2) {
                        base.push(read(&format!("base {replicate}"), baseline)?);
                    } else {
                        candidate.push(read(&format!("candidate {replicate}"), &nodes.candidate)?);
                    }
                    Ok(())
                };
                one(true)?;
                one(false)?;
            }
            judge(&base, &candidate, pin.is_some())
        }
    };
    match verdict {
        Verdict::Pass(text) => m.note(format!("subscribed commands: PASS: {text}")),
        Verdict::Unread(why) => m.note(format!("subscribed commands: UNREAD: {why}")),
        Verdict::Reject(text) => m.fail(format!("subscribed commands: REJECT: {text}")),
        Verdict::Vacuous(why) => m.fail(format!("subscribed commands: VACUOUS: {why}")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leg(commands_per_s: f64, messages_per_s: f64) -> Leg {
        Leg { commands_per_s, messages_per_s, generator_busy: 0.5, node_cores: 1.0 }
    }

    /// Each rate is held to the bar by itself, whatever the other did.
    #[test]
    fn either_rate_under_the_bar_rejects() {
        let base = [leg(1_000.0, 100.0), leg(1_000.0, 100.0)];
        let read = |commands, messages| judge(&base, &[leg(commands, messages)], true);
        for (commands, messages) in [(980.0, 98.0), (1_000.0, 100.0), (2_000.0, 98.0)] {
            let verdict = read(commands, messages);
            assert!(matches!(verdict, Verdict::Pass(_)), "{commands} {messages}: {verdict:?}");
        }
        for (commands, messages) in [(979.0, 200.0), (2_000.0, 97.9)] {
            let verdict = read(commands, messages);
            assert!(matches!(verdict, Verdict::Reject(_)), "{commands} {messages}: {verdict:?}");
        }
        let verdict = judge(&base, &[leg(900.0, 90.0)], false);
        assert!(matches!(verdict, Verdict::Unread(_)), "an unpinned node: {verdict:?}");
    }

    /// The base against itself reads within a hundredth on both rates, or nothing is read.
    #[test]
    fn a_base_apart_from_itself_is_unread() {
        let of =
            |commands, messages| judge_control(&[leg(1_000.0, 100.0), leg(commands, messages)]);
        for (commands, messages) in [(1_000.0, 100.0), (1_009.0, 99.1), (991.0, 100.9)] {
            assert_eq!(of(commands, messages), None, "{commands} {messages}");
        }
        for (commands, messages) in [(1_011.0, 100.0), (989.0, 100.0), (1_000.0, 101.1)] {
            let verdict = of(commands, messages);
            assert!(matches!(verdict, Some(Verdict::Unread(_))), "{commands} {messages}");
        }
    }

    /// The planted reds of the instrument itself: no delivery, and a generator that saturates.
    #[test]
    fn a_leg_that_reads_no_message_or_its_own_generator_judges_nothing() {
        let good = leg(1_000.0, 100.0);
        let silent = leg(1_000.0, 0.0);
        let busy = |generator_busy| Leg { generator_busy, ..good };
        assert!(matches!(judge(&[good], &[silent], true), Verdict::Vacuous(_)));
        assert!(matches!(judge_control(&[silent, good]), Some(Verdict::Vacuous(_))));
        assert!(matches!(judge(&[busy(0.91)], &[good], true), Verdict::Unread(_)));
        assert!(matches!(judge(&[busy(0.90)], &[good], true), Verdict::Pass(_)));
    }

    /// Replies and messages are told apart wherever a read cuts them.
    #[test]
    fn a_frame_is_counted_once_wherever_a_read_cuts_it() {
        let message = b">3\r\n$7\r\nmessage\r\n$2\r\nch\r\n$3\r\n+-:\r\n";
        let stream = [b"+OK\r\n".as_slice(), message, b"$1\r\nv\r\n", message].concat();
        for cut in 1..=stream.len() {
            let mut frames = Frames::default();
            let mut kinds = Vec::new();
            for piece in stream.chunks(cut) {
                frames.push(piece);
                kinds.extend(core::iter::from_fn(|| frames.kind()));
            }
            assert_eq!(kinds, b"+>$>", "pieces of {cut} B");
        }
    }
}
