#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the wall clock is the instrument and the environment its knob, not \
              cell code"
)]
//! The zero-index guard's falsifier (ADR-0139 A1.1 row 3): a numbered
//! database with no index pays the bracket's guard on every command, which
//! must cost nothing the row resolves. A run is one leg's, the candidate (the
//! inline lane and the parse stage enter the bracket's guard) or the base (both
//! call `execute` bare); `verdict` reads a claim's runs.
//!
//! - Harness: one connection of a one-cell plane on the scripted driver
//!   (`BenchRig`: the cell's own loop, no socket, no kernel), each receive one
//!   buffer of the pool holding as many whole frames of one command as fit,
//!   pipelined. The bench waits for each buffer's replies before the next; the
//!   bytes are taken after each round, untimed.
//! - Rows: `JSON.SET` of the store sweep's two documents in turn, `GET` of the
//!   key an untimed `SET` wrote first, `SET` of a 16-byte value; each on
//!   database 0 with no index, through the parse stage (the batch prefetch on,
//!   `infinityd`'s default) and through the inline lane (off): six rows.
//! - Estimator: ns a command, a round's iterations over its commands; the
//!   median of `ROUNDS` rounds of `COMMANDS_PER_ROUND` after one untimed.
//!   Resolution: the clock's step over a round's commands.
//! - Liveness: every command answered and the first round's replies equal to
//!   their expected bytes. On the candidate, the parse stage's count rises by
//!   the commands on its rows and by none on the inline ones, and
//!   `idx_bracket_commits`, read by `INFO` through the connection, by none on
//!   every row. A control on a second plane, whose database 0 holds one `F64`
//!   index on `$.price` declared and walked to its end (the ticks' `completed`
//!   sum to 1, the last's `active` reads 0), runs both `JSON.SET` rows untimed:
//!   its commits rise by its commands. Else `VACUOUS`. Planted red:
//!   `inf_canary_entry_skips_bracket`, both entries run `execute` bare, the
//!   control's writes are refused and its commits read 0: `VACUOUS`.
//! - A claim: the candidate twice (the same-binary A/A), then base and
//!   candidate alternated, three each. Per row, `VOID` when the A/A differs by
//!   more than `ROW_AA_MAX` of its mean; `VACUOUS` when a run's liveness
//!   fails; `REJECT` when the candidate's median less the base's exceeds
//!   `ROW_REJECT_OVER` of the base's (the row's resolution) by more than the
//!   A/A's difference; else `PASS`, which reads "no cost the row resolves".
//!   The verdict refuses runs that are not a claim: the eight in another
//!   order, or a run whose counts or `cpus` differ from the first run's.
//!
//! A base leg's run reads only what its tree raises: the leg module at the end
//! of this file is the one part a base checkout adapts, and its rows read the
//! replies alone (`BASE` or `VACUOUS`).
//!
//! Run: `taskset -c 4 cargo bench -p inf-server --features doc,test-support --bench
//! bracket_entry`; `INF_ENTRY_COMMANDS` shortens a smoke, whose lines read
//! `smoke`. The verdict: `cargo bench … --bench bracket_entry -- verdict <aa1>
//! <aa2> <run>…`.

use std::time::Instant;

use inf_doc::path::compile;
use inf_foundation::time::Nanos;
use inf_server::BenchRig;
use inf_store::{BackfillBudget, IndexId, IndexKeyType, IndexSpec, IndexState, NsId};

#[path = "../../inf-store/benches/index_sweep/claim.rs"]
mod claim;
#[allow(dead_code, reason = "the store sweep's documents alone: one home for the pair")]
#[path = "../../inf-store/benches/index_sweep/set.rs"]
mod sweep;
use claim::{Claim, Run, aa, cpus};

const ROUNDS: usize = 15;
const COMMANDS_PER_ROUND: usize = 200_000;
/// The A/A's bound, a share of its two figures' mean; a candidate slower than
/// the base by more than this share of it, past the A/A's difference,
/// rejects.
const ROW_AA_MAX: f64 = 0.02;
const ROW_REJECT_OVER: f64 = 0.02;
/// Iterations a buffer's replies or an `INFO` reply may take to be written.
const WAIT_ITERATIONS_MAX: usize = 64;
/// Ticks the control's walk of an empty store may take.
const WALK_TICKS_MAX: usize = 64;
const FD: i32 = 7;
const CONTROL_FD: i32 = 8;
const NOW: Nanos = Nanos(1_000_000_000);
const STRING_KEY: &[u8] = b"bench:str";
const VALUE: &[u8] = b"0123456789abcdef";

/// The bracket's two entries.
#[derive(Clone, Copy, PartialEq)]
enum Entry {
    ParseStage,
    Inline,
}

impl Entry {
    fn label(self) -> &'static str {
        match self {
            Entry::ParseStage => "parse_stage",
            Entry::Inline => "inline",
        }
    }
}

#[derive(Clone, Copy)]
enum Command {
    JsonSet,
    Get,
    Set,
}

impl Command {
    fn label(self) -> &'static str {
        match self {
            Command::JsonSet => "json_set",
            Command::Get => "get",
            Command::Set => "set",
        }
    }

    /// The command's frames, sent in turn, and its one reply.
    fn wire(self) -> ([Vec<u8>; 2], Vec<u8>) {
        match self {
            Command::JsonSet => {
                let set = |doc: &str| frame(&[b"JSON.SET", sweep::HOT_KEY, b"$", doc.as_bytes()]);
                ([set(sweep::DOC_A), set(sweep::DOC_B)], b"+OK\r\n".to_vec())
            }
            Command::Get => {
                let get = frame(&[b"GET", STRING_KEY]);
                let mut reply = format!("${}\r\n", VALUE.len()).into_bytes();
                reply.extend_from_slice(VALUE);
                reply.extend_from_slice(b"\r\n");
                ([get.clone(), get], reply)
            }
            Command::Set => {
                let set = frame(&[b"SET", STRING_KEY, VALUE]);
                ([set.clone(), set], b"+OK\r\n".to_vec())
            }
        }
    }
}

/// `argv` as one RESP multibulk frame.
fn frame(argv: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", argv.len()).into_bytes();
    for arg in argv {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// A round's receives: as many whole frames as a buffer holds, the two in
/// turn, the last buffer what is left; each with its count of commands.
fn buffers(frames: &[Vec<u8>; 2], commands: usize) -> Vec<(Vec<u8>, usize)> {
    let longest = frames[0].len().max(frames[1].len());
    let per_buffer = BenchRig::BUFFER_BYTES / longest;
    assert!(per_buffer > 0, "a frame fits a buffer");
    let mut out = Vec::new();
    let mut next = (Vec::with_capacity(BenchRig::BUFFER_BYTES), 0);
    for command in 0..commands {
        if next.1 == per_buffer {
            out.push(core::mem::take(&mut next));
        }
        next.0.extend_from_slice(&frames[command % 2]);
        next.1 += 1;
    }
    out.push(next);
    out
}

/// Sends each buffer and runs the cell until its replies are written: whether
/// every buffer's were within `WAIT_ITERATIONS_MAX` iterations.
fn drive(rig: &mut BenchRig, fd: i32, buffers: &[(Vec<u8>, usize)], reply: usize) -> bool {
    let mut want = 0;
    for (bytes, commands) in buffers {
        rig.send(fd, bytes);
        want += commands * reply;
        let mut waited = 0;
        while rig.written_len(fd) < want {
            if waited == WAIT_ITERATIONS_MAX {
                return false;
            }
            rig.rounds(1);
            waited += 1;
        }
    }
    true
}

/// Sends `request` and runs the cell until it is quiet: the bytes written.
fn exchange(rig: &mut BenchRig, fd: i32, request: &[u8]) -> Vec<u8> {
    rig.send(fd, request);
    let mut written = Vec::new();
    for _ in 0..WAIT_ITERATIONS_MAX {
        rig.rounds(1);
        let more = rig.take_written(fd);
        if more.is_empty() && !written.is_empty() {
            break;
        }
        written.extend_from_slice(&more);
    }
    written
}

/// A run's commands a round: the default, or a smoke's.
struct Counts {
    commands: usize,
}

impl Counts {
    fn from_env() -> Counts {
        let commands = std::env::var("INF_ENTRY_COMMANDS").ok().map_or(COMMANDS_PER_ROUND, |n| {
            n.parse().unwrap_or_else(|_| panic!("INF_ENTRY_COMMANDS: count"))
        });
        Counts { commands }
    }

    fn tag(&self) -> &'static str {
        if self.commands == COMMANDS_PER_ROUND { "" } else { " smoke" }
    }
}

/// A row's rounds: the median ns a command, every command answered, the
/// first round's replies exact.
struct Rounds {
    ns: f64,
    answered: bool,
    exact: bool,
}

fn rounds(rig: &mut BenchRig, fd: i32, command: Command, counts: &Counts) -> Rounds {
    let (frames, reply) = command.wire();
    let buffers = buffers(&frames, counts.commands);
    let expected = reply.repeat(counts.commands);
    let (mut samples, mut answered, mut exact) = (Vec::with_capacity(ROUNDS), true, true);
    for round in 0..=ROUNDS {
        let started = Instant::now();
        let driven = drive(rig, fd, &buffers, reply.len());
        let ns = started.elapsed().as_nanos() as f64 / counts.commands as f64;
        let written = rig.take_written(fd);
        answered &= driven && written.len() == expected.len();
        if round == 0 {
            exact = written == expected;
        } else {
            samples.push(ns);
        }
    }
    samples.sort_by(f64::total_cmp);
    Rounds { ns: samples[samples.len() / 2], answered, exact }
}

/// One `F64` index on `$.price` in the control's database 0, declared and
/// walked until its job ends: whether the walk read as one.
fn control_index(rig: &BenchRig) -> bool {
    let mut ks = rig.keyspace_mut();
    ks.idx_create(IndexSpec {
        id: IndexId(1),
        generation: 1,
        ns: NsId(0),
        name: b"idx-1".to_vec(),
        program: compile(b"$.price").expect("valid path").as_bytes().to_vec(),
        key_type: IndexKeyType::F64,
        state: IndexState::Declared,
    })
    .expect("declare");
    let (mut completed, mut active) = (0, u32::MAX);
    for _ in 0..WALK_TICKS_MAX {
        let tick = ks.idx_backfill_tick(NOW, BackfillBudget::default());
        (completed, active) = (completed + tick.completed, tick.active);
        if active == 0 {
            break;
        }
    }
    println!("row=entry_control_walk completed={completed} active={active}");
    completed == 1 && active == 0
}

/// Both `JSON.SET` rows on the control's plane, untimed: whether its commits
/// rose by its commands on each. `None` on a leg that counts no commit.
fn control(counts: &Counts) -> Option<bool> {
    let mut rig = BenchRig::new();
    rig.accept(CONTROL_FD);
    // A leg that counts no commit runs no control.
    leg::bracket_commits(&mut rig, CONTROL_FD)?;
    let mut live = control_index(&rig);
    let (frames, reply) = Command::JsonSet.wire();
    let buffers = buffers(&frames, counts.commands);
    for entry in [Entry::ParseStage, Entry::Inline] {
        rig.plane().set_parse_batch_prefetch(entry == Entry::ParseStage);
        let before = leg::bracket_commits(&mut rig, CONTROL_FD)?;
        let driven = drive(&mut rig, CONTROL_FD, &buffers, reply.len());
        let written = rig.take_written(CONTROL_FD);
        let answered = driven && written == reply.repeat(counts.commands);
        let commits = leg::bracket_commits(&mut rig, CONTROL_FD)? - before;
        let want = counts.commands as u64;
        println!(
            "row=entry_control entry={} commits={commits} want={want} answered={answered}",
            entry.label()
        );
        live &= answered && commits == want;
    }
    Some(live)
}

fn row(rig: &mut BenchRig, entry: Entry, command: Command, ctx: (&Counts, f64, Option<bool>)) {
    let (counts, step_ns, control) = ctx;
    rig.plane().set_parse_batch_prefetch(entry == Entry::ParseStage);
    let commits_before = leg::bracket_commits(rig, FD);
    let staged_before = leg::parse_stage_commands(rig);
    let run = rounds(rig, FD, command, counts);
    let staged = leg::parse_stage_commands(rig).zip(staged_before).map(|(a, b)| a - b);
    let commits = leg::bracket_commits(rig, FD).zip(commits_before).map(|(a, b)| a - b);
    let commands = ((ROUNDS + 1) * counts.commands) as u64;
    let staged_want = if entry == Entry::ParseStage { commands } else { 0 };
    let live = run.answered
        && run.exact
        && staged.is_none_or(|staged| staged == staged_want)
        && commits.is_none_or(|commits| commits == 0)
        && control.is_none_or(|control| control);
    let show = |x: Option<u64>| x.map_or("-".to_string(), |x| x.to_string());
    let control = control.map_or("-", |live| if live { "live" } else { "vacuous" });
    let verdict = if live { leg::LIVE } else { "VACUOUS" };
    println!(
        "row=entry_{}_{} leg={} ns_per_command={:.3} commands={} rounds={ROUNDS} cpus={} \
         answered={} exact={} parse_stage={} parse_stage_want={staged_want} commits={} \
         control={control} resolution_ns={:.6}{} verdict={verdict}",
        entry.label(),
        command.label(),
        leg::LEG,
        run.ns,
        counts.commands,
        cpus(),
        run.answered,
        run.exact,
        show(staged),
        show(commits),
        step_ns / counts.commands as f64,
        counts.tag(),
    );
}

const ROWS: [(Entry, Command); 6] = [
    (Entry::ParseStage, Command::JsonSet),
    (Entry::ParseStage, Command::Get),
    (Entry::ParseStage, Command::Set),
    (Entry::Inline, Command::JsonSet),
    (Entry::Inline, Command::Get),
    (Entry::Inline, Command::Set),
];

fn row_name((entry, command): (Entry, Command)) -> String {
    format!("entry_{}_{}", entry.label(), command.label())
}

/// The fields every run of a claim shares: the workload's counts and its CPUs.
const SAME: [&str; 3] = ["commands", "rounds", "cpus"];

fn verdict(runs: &[Run]) {
    for at in ROWS {
        let name = row_name(at);
        let row = name.as_str();
        let claim = Claim::of(runs, row, &SAME);
        let (first, second) =
            (claim.aa[0].number(row, "ns_per_command"), claim.aa[1].number(row, "ns_per_command"));
        let pair = aa(first, second, ROW_AA_MAX);
        let (difference, steady) = (pair.difference, pair.steady);
        let base = Claim::median(&claim.base, row, "ns_per_command");
        let candidate = Claim::median(&claim.candidate, row, "ns_per_command");
        let (vacuous, _) = claim.words(row);
        let verdict = if !steady {
            "VOID"
        } else if vacuous {
            "VACUOUS"
        } else if candidate - base - ROW_REJECT_OVER * base > difference {
            "REJECT"
        } else {
            "PASS"
        };
        println!(
            "row={row}_claim base_ns={base:.3} candidate_ns={candidate:.3} \
             aa_difference_ns={difference:.3} aa_share={:.4} aa_max={ROW_AA_MAX} \
             reject_over={ROW_REJECT_OVER}{} verdict={verdict}",
            pair.share,
            claim.tag(row),
        );
    }
}

/// The smallest step the wall clock reads, in ns.
fn clock_step_ns() -> f64 {
    let mut step = u128::MAX;
    for _ in 0..1_000 {
        let first = Instant::now();
        let mut next = Instant::now();
        while next == first {
            next = Instant::now();
        }
        step = step.min((next - first).as_nanos());
    }
    step as f64
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).filter(|arg| arg != "--bench").collect();
    if args.first().is_some_and(|arg| arg == "verdict") {
        let runs: Vec<Run> = args[1..].iter().map(|path| Run::read(path)).collect();
        verdict(&runs);
        return;
    }
    let counts = Counts::from_env();
    let step_ns = clock_step_ns();
    println!(
        "# bracket_entry leg={} rounds={ROUNDS} commands={} warmup_rounds=1 \
         buffer_bytes={} clock_step_ns={step_ns:.0}{}",
        leg::LEG,
        counts.commands,
        BenchRig::BUFFER_BYTES,
        counts.tag(),
    );
    let control = control(&counts);
    let mut rig = BenchRig::new();
    rig.accept(FD);
    let set = exchange(&mut rig, FD, &frame(&[b"SET", STRING_KEY, VALUE]));
    assert_eq!(set, b"+OK\r\n", "the key GET reads is written");
    for (entry, command) in ROWS {
        row(&mut rig, entry, command, (&counts, step_ns, control));
    }
}

/// What this leg's plane counts: the one part a base checkout adapts. The
/// candidate counts its parse stage's commands and its commits, which `INFO`
/// renders.
mod leg {
    use super::*;

    pub const LEG: &str = "candidate";
    /// A run whose every clause holds: the candidate's figures await the base's.
    pub const LIVE: &str = "LIVE";

    /// Commands the cell's parse stage executed.
    pub fn parse_stage_commands(rig: &mut BenchRig) -> Option<u64> {
        Some(rig.plane().parse_stage_commands())
    }

    /// `idx_bracket_commits`, read by `INFO` on `fd`.
    pub fn bracket_commits(rig: &mut BenchRig, fd: i32) -> Option<u64> {
        let reply = exchange(rig, fd, &frame(&[b"INFO", b"stats"]));
        let text = String::from_utf8_lossy(&reply);
        let field = "idx_bracket_commits:";
        let count = text.lines().find_map(|line| line.strip_prefix(field)?.trim().parse().ok());
        Some(count.expect("INFO renders the commits"))
    }
}
