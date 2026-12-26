#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the wall clock is the instrument and the environment its knob, not \
              cell code"
)]
//! The zero-index guard's falsifier (ADR-0139 A1.1 row 3): a numbered
//! database with no index pays the bracket's guard on every command, which
//! must cost no more than the row's budget B of instructions and nothing the
//! row's time resolves. A run is one leg's: the candidate (the inline lane and
//! the parse stage enter the bracket's guard), the base (both call `execute`
//! bare), or the plant (the candidate built with `inf_canary_zero_index_tax`,
//! a fenced cost in the guard's no-bracket arm).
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
//! - Estimator: ns a command, the median of `ROUNDS` rounds of
//!   `COMMANDS_PER_ROUND` after one untimed, on each of `SEEDS` links a leg
//!   that differ in section padding alone (a leg's sample: placement moves a
//!   build's timing, and one link holds one placement).
//! - Liveness: every command answered and the first round's replies equal to
//!   their expected bytes. On the candidate, the parse stage's count rises by
//!   the commands on its rows and by none on the inline ones, and
//!   `idx_bracket_commits`, read by `INFO` through the connection, by none on
//!   every row. A control on a second plane, whose database 0 holds one `F64`
//!   index on `$.price` declared and walked to its end (the ticks' `completed`
//!   sum to 1, the last's `active` reads 0), runs both `JSON.SET` rows untimed:
//!   its commits rise by its commands. On the plant, its tally rises by the
//!   commands on every row. Else `VACUOUS`. Planted red:
//!   `inf_canary_entry_skips_bracket`, both entries run `execute` bare, the
//!   control's writes are refused and its commits read 0: `VACUOUS`.
//! - A run reads `intel_pstate/no_turbo` at its start and its end.
//! - The verdict (`claim.rs`'s seeded reading) reads a claim's runs in
//!   `claim_order`'s order and the count, and per row prints `REJECT` when the
//!   count is past B or a judged call past its line and the count's own
//!   clauses hold (its A/A, its plant red on every row, its plant's calls),
//!   whatever the time reads; else `VOID` (an A/A past its bound, turbo on, or
//!   a planted leg that does not reject), `VACUOUS` (a liveness, placement or
//!   plant-call clause failed), `REJECT` (the time's lower bound past δ), else
//!   `PASS`.
//!
//! - Paths (`bracket_entry/paths.rs`): after the six rows, four paths of a
//!   connection's reply account that they do not run, a line and a dump each.
//!
//! The count reads the shipped observer (`BenchRig`'s), and one part no shipped
//! build has: `inf-store`'s effect log, unarmed, 35 instructions a write and none
//! a `GET`, the same in every leg.
//!
//! A base leg's run reads only what its tree raises: the leg module at the end
//! of this file is the one part a base checkout adapts, and its rows read the
//! replies alone (`BASE` or `VACUOUS`).
//!
//! Run: `taskset -c 4 cargo bench -p inf-server --features doc,test-support --bench
//! bracket_entry`; `INF_ENTRY_COMMANDS` shortens a smoke (and sizes the
//! count's runs), whose lines read `smoke`. The verdict and the sizing refuse
//! a timed run at any other count than `COMMANDS_PER_ROUND`, and a count run
//! at any other than its scale. The runner's commands, after `--`:
//! `order claim|sizing`, `count <count-dir>`, `hot <count-dir> <leg> <nm>`, `link <nm> <hot>`,
//! `verdict <count-dir> <run>…`, `sizing <run>…`.

use std::time::Instant;

use inf_doc::path::compile;
use inf_foundation::time::Nanos;
use inf_server::BenchRig;
use inf_store::{BackfillBudget, IndexId, IndexKeyType, IndexSpec, IndexState, NsId};

#[allow(
    dead_code,
    reason = "the eight-run claim, the store benches': one home for every claim reader"
)]
#[path = "../../inf-store/benches/index_sweep/claim.rs"]
mod claim;
#[path = "bracket_entry/paths.rs"]
mod paths;
#[allow(dead_code, reason = "the store sweep's documents alone: one home for the pair")]
#[path = "../../inf-store/benches/index_sweep/set.rs"]
mod sweep;
use claim::{Count, Judged, Link, RowLines, Run, SeededRow, cpus, no_turbo};

const ROUNDS: usize = 15;
const COMMANDS_PER_ROUND: usize = 200_000;
/// The A/A's bound, a share of its two figures' mean.
const ROW_AA_MAX: f64 = 0.02;
/// δ, the time's line: a share of the base's median over its seeds.
const ROW_REJECT_OVER: f64 = 0.02;
/// B, instructions a command the candidate may run over the base, by the
/// count (`ROWS`' order): a ratchet, it only comes down.
const BUDGET: [f64; 6] = [75.0, 19.0, 64.0, 86.0, 22.0, 73.0];
/// The count's resolution, past B; its A/A's bound; the judged calls' line.
const COUNT_RESOLUTION: f64 = 0.5;
const COUNT_AA_MAX: f64 = 0.25;
const CALLS_OVER: f64 = 0.01;
/// The count's two run sizes, commands a round.
const COUNT_SCALES: [usize; 2] = [2_000, 4_000];
/// The count's legs: the claim's three and the candidate counted again.
const COUNT_LEGS: [&str; 4] = ["base", "candidate", "candidate_aa", "plant"];
/// The plant, as callgrind names its out-of-line call.
const PLANT_FUNCTION: &str = "inf_server::plane::shared::zero_index_tax";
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
    let taxed_before = leg::taxed(rig);
    let run = rounds(rig, FD, command, counts);
    let taxed = leg::taxed(rig).zip(taxed_before).map(|(a, b)| a - b);
    let staged = leg::parse_stage_commands(rig).zip(staged_before).map(|(a, b)| a - b);
    let commits = leg::bracket_commits(rig, FD).zip(commits_before).map(|(a, b)| a - b);
    let commands = ((ROUNDS + 1) * counts.commands) as u64;
    let staged_want = if entry == Entry::ParseStage { commands } else { 0 };
    let live = run.answered
        && run.exact
        && staged.is_none_or(|staged| staged == staged_want)
        && commits.is_none_or(|commits| commits == 0)
        && taxed.is_none_or(|taxed| taxed == commands)
        && control.is_none_or(|control| control);
    let show = |x: Option<u64>| x.map_or("-".to_string(), |x| x.to_string());
    let control = control.map_or("-", |live| if live { "live" } else { "vacuous" });
    let verdict = if live { leg::LIVE } else { "VACUOUS" };
    println!(
        "row=entry_{}_{} leg={} ns_per_command={:.3} commands={} rounds={ROUNDS} cpus={} \
         answered={} exact={} parse_stage={} parse_stage_want={staged_want} commits={} \
         taxed={} control={control} resolution_ns={:.6}{} verdict={verdict}",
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
        show(taxed),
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

/// A claim's run: its rows, its link's facts and its plain link's, and
/// whether it read turbo off at its start and its end.
struct Seeded {
    run: Run,
    leg: String,
    seed: usize,
    link: Link,
    plain: Link,
    turbo_off: bool,
}

fn refused(why: &str) -> ! {
    panic!("verdict refused: {why}")
}

/// A `# link`/`# plain` head's facts, as `link` prints them.
fn read_link(fields: &[(&str, &str)]) -> Result<Link, String> {
    let hex = |key| {
        let value = claim::head_field(fields, key)?;
        u64::from_str_radix(value, 16).map_err(|_| format!("{key}={value}: not hex"))
    };
    let addresses = claim::head_field(fields, "addresses")?.split(',');
    let addresses = addresses.map(|a| a.parse().map_err(|_| format!("address {a}")));
    Ok(Link {
        order: hex("order")?,
        code: hex("code")?,
        addresses: addresses.collect::<Result<_, _>>()?,
    })
}

/// A run's head and the binary's lines under it: the leg the runner's `# link`
/// and `# plain` heads name is the one the binary printed, or the run is
/// refused (a head written over another leg's binary).
fn seeded(path: &str) -> Seeded {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| refused(&format!("{path}: {e}")));
    let head = |tag| claim::head(&text, tag, path).unwrap_or_else(|why| refused(&why));
    let (link, plain, bench) = (head("link"), head("plain"), head("bracket_entry"));
    let field = |fields: &[(&'_ str, &'_ str)], key| -> String {
        let value = claim::head_field(fields, key);
        value.unwrap_or_else(|why| refused(&format!("{path}: {why}"))).to_string()
    };
    let binary = field(&bench, "leg");
    for (tag, named) in [("link", field(&link, "leg")), ("plain", field(&plain, "leg"))] {
        if named != binary {
            refused(&format!("{path}: its `# {tag}` head names leg {named}, its binary {binary}"));
        }
    }
    let seed = field(&link, "seed").parse().unwrap_or_else(|_| refused(&format!("{path}: seed")));
    let facts = |fields| read_link(fields).unwrap_or_else(|why| refused(&format!("{path}: {why}")));
    let run = Run::parse(path, &text);
    let end = run.get("run_end", "no_turbo").unwrap_or("unknown").to_string();
    Seeded {
        leg: field(&link, "leg"),
        seed,
        link: facts(&link),
        plain: facts(&plain),
        turbo_off: claim::turbo_off(&field(&bench, "no_turbo"), &end),
        run,
    }
}

/// A count run's rows, in `ROWS`' order: each row's commands a run and the
/// dump its printed line closed (callgrind's part n follows line n). Refused
/// where a row is not the binary's `leg` at `scale` commands a round, or
/// reads `VACUOUS`: its dump is no count of the row's work.
fn row_dumps(dir: &str, leg: &str, scale: usize) -> Vec<(f64, claim::Dump)> {
    let read = |file: &str| {
        std::fs::read_to_string(format!("{dir}/{file}"))
            .unwrap_or_else(|e| refused(&format!("{dir}/{file}: {e}")))
    };
    let stdout = read("stdout.txt");
    let run = Run::parse(dir, &stdout);
    let rows = ROWS.iter().map(|at| {
        let name = row_name(*at);
        let field = |key| run.get(&name, key).unwrap_or_else(|why| refused(&why));
        let (read_leg, verdict) = (field("leg"), field("verdict"));
        if read_leg != leg || verdict == "VACUOUS" || field("commands") != scale.to_string() {
            refused(&format!(
                "{dir}: row={name} reads leg={read_leg} commands={} verdict={verdict}, the count \
                 wants a live {leg} run at {scale}",
                field("commands")
            ));
        }
        let named =
            |line: &str| line.strip_prefix("row=").and_then(|r| r.split(' ').next()) == Some(&name);
        let line = stdout
            .lines()
            .position(named)
            .unwrap_or_else(|| refused(&format!("{dir}: no row={name}")));
        let commands = (run.number(&name, "rounds") + 1.0) * run.number(&name, "commands");
        (commands, claim::parse_dump(&read(&format!("cg.out.{}", line + 1))))
    });
    rows.collect()
}

/// A leg's count a command on each row, from its two run sizes
/// (`<dir>/<leg>-<commands>/`); `candidate_aa` is the candidate's binary.
fn leg_counts(dir: &str, leg: &str) -> Vec<Count> {
    let binary = if leg == "candidate_aa" { "candidate" } else { leg };
    let [small, large] = COUNT_SCALES.map(|n| row_dumps(&format!("{dir}/{leg}-{n}"), binary, n));
    let pairs = small.iter().zip(&large);
    pairs
        .map(|((at_small, small), (at_large, large))| {
            claim::count(small, large, at_large - at_small)
        })
        .collect()
}

/// A leg's runs at seeds 1 to `SEEDS`, past the A/A, in seed order.
fn on_leg<'a>(runs: &'a [Seeded], leg: &str) -> Vec<&'a Seeded> {
    runs[2..].iter().filter(|run| run.leg == leg).collect()
}

/// A leg's placement liveness: one plain link in every run, the A/A's link
/// its seed 1's, and the seeds' links against the plain one.
fn leg_placement(runs: &[Seeded], leg: &str) -> Result<(), String> {
    let seeds = on_leg(runs, leg);
    let plain = &seeds[0].plain;
    if seeds.iter().any(|run| &run.plain != plain) {
        return Err(format!("{leg}: its runs name two plain links"));
    }
    if leg == "candidate" && runs[..2].iter().any(|run| run.link != seeds[0].link) {
        return Err("the A/A's link is not the candidate's seed 1".to_string());
    }
    let links: Vec<Link> = seeds.iter().map(|run| run.link.clone()).collect();
    claim::placement(plain, &links).map_err(|why| format!("{leg}: {why}"))
}

/// Every run of a claim on one workload, the full count's: a smoke's figures
/// are no claim's.
fn same(runs: &[Seeded], row: &str) {
    let commands = runs[0].run.get(row, "commands").unwrap_or_else(|why| refused(&why));
    if commands != COMMANDS_PER_ROUND.to_string() {
        refused(&format!("row={row} commands={commands}, not the full count {COMMANDS_PER_ROUND}"));
    }
    for key in SAME {
        let want = runs[0].run.get(row, key).unwrap_or_else(|why| refused(&why));
        if let Some(run) = runs.iter().find(|run| run.run.get(row, key) != Ok(want)) {
            refused(&format!(
                "{} seed {}: row={row} {key} is not the first run's {want}",
                run.leg, run.seed
            ));
        }
    }
}

fn verdict(count_dir: &str, paths: &[&str]) {
    let runs: Vec<Seeded> = paths.iter().map(|path| seeded(path)).collect();
    let order: Vec<(String, usize)> = runs.iter().map(|run| (run.leg.clone(), run.seed)).collect();
    claim::in_order(&order, &claim::claim_order()).unwrap_or_else(|why| refused(&why));
    let turbo_off = runs.iter().all(|run| run.turbo_off);
    let placement = claim::LEGS.iter().try_for_each(|leg| leg_placement(&runs, leg));
    let counts: Vec<Vec<Count>> = COUNT_LEGS.iter().map(|leg| leg_counts(count_dir, leg)).collect();
    println!(
        "# count: bracket_entry's, at CellLoop<ScriptDriver, Rc<VirtualClock>> with inf-store's \
         collision-oracle and test-support, not compared with infinityd; the functions it counts \
         in {} and {}, not compared: {}",
        claim::GUARD_FILE,
        claim::STORE_ROOT,
        counts[1]
            .iter()
            .flat_map(claim::counted_functions)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut judged: Vec<Judged> = Vec::new();
    for (index, at) in ROWS.iter().enumerate() {
        let row = row_name(*at);
        same(&runs, &row);
        let figures = claim::LEGS.map(|leg| {
            on_leg(&runs, leg)
                .iter()
                .map(|run| run.run.number(&row, "ns_per_command"))
                .collect::<Vec<_>>()
        });
        let vacuous = runs.iter().find(|run| run.run.field(&row, "verdict") == "VACUOUS");
        let live = match vacuous {
            Some(run) => Err(format!("{} seed {}: its run is VACUOUS", run.leg, run.seed)),
            None => placement.clone(),
        };
        let lines = RowLines {
            budget: BUDGET[index],
            count_resolution: COUNT_RESOLUTION,
            count_aa_max: COUNT_AA_MAX,
            calls_over: CALLS_OVER,
            time_over: ROW_REJECT_OVER,
            time_aa_max: ROW_AA_MAX,
        };
        let seeded = SeededRow {
            figures: [&figures[0], &figures[1], &figures[2]],
            aa: [
                runs[0].run.number(&row, "ns_per_command"),
                runs[1].run.number(&row, "ns_per_command"),
            ],
            turbo_off,
            live,
            counts: [&counts[0][index], &counts[1][index], &counts[2][index], &counts[3][index]],
            plant_calls: counts[3][index].calls.get(PLANT_FUNCTION).copied().unwrap_or(0.0),
        };
        judged.push(claim::judge(&seeded, &lines));
        print_row(&row, &seeded, &judged[index], BUDGET[index]);
    }
    for ((at, row), word) in ROWS.iter().zip(&judged).zip(claim::words(&judged)) {
        println!(
            "row={}_claim plant_time_red={} plant_count_red={} verdict={word}",
            row_name(*at),
            row.plant_time_red,
            row.plant_count_red
        );
    }
}

/// A row's figures and the reasons each word would carry.
fn print_row(row: &str, seeded: &SeededRow, judged: &Judged, budget: f64) {
    let [base, candidate, plant] = seeded.figures;
    let (time, planted) =
        (judged.time.as_ref().expect("judged"), judged.plant_time.as_ref().expect("judged"));
    let [base_count, candidate_count, again, plant_count] = seeded.counts;
    let (guard, store, suspects) = claim::split(candidate_count, base_count);
    println!(
        "row={row}_figures base_ns={:.3} candidate_ns={:.3} plant_ns={:.3} \
         spread_base_ns={:.3} spread_candidate_ns={:.3} spread_plant_ns={:.3} delta_ns={:.3} \
         shift_ns={:.3} lower_ns={:.3} plant_shift_delta={:.2} plant_lower_ns={:.3} \
         aa_ns={:.3},{:.3} count={:.2} budget={budget} \
         count_aa={:.3} plant_count={:.2} guard={guard:.2} store={store:.2} taken_out={:.2} \
         plant_calls={:.4}",
        claim::median_of(base),
        claim::median_of(candidate),
        claim::median_of(plant),
        claim::spread(base),
        claim::spread(candidate),
        claim::spread(plant),
        judged.delta_ns,
        time.estimate,
        time.lower,
        planted.estimate / judged.delta_ns,
        planted.lower,
        seeded.aa[0],
        seeded.aa[1],
        judged.count_difference,
        (candidate_count.instructions - again.instructions).abs(),
        plant_count.instructions - base_count.instructions,
        candidate_count.taken_out - base_count.taken_out,
        seeded.plant_calls,
    );
    let calls = claim::judged_calls(candidate_count);
    let theirs = claim::judged_calls(base_count);
    let calls: Vec<String> = calls
        .iter()
        .map(|(c, n)| format!("{c} {:+.4}", n - theirs.get(c).unwrap_or(&0.0)))
        .collect();
    let suspects: Vec<String> =
        suspects.iter().map(|(file, n)| format!("{file} {n:+.2}")).collect();
    println!(
        "# {row} count (the bench's): suspects [{}]; calls a command over the base [{}]",
        suspects.join(", "),
        calls.join(", ")
    );
    for (clause, reasons) in [("time", &judged.timed), ("count", &judged.counted)] {
        for (word, reasons) in reasons.by_word() {
            for reason in reasons {
                println!("# {row} {word} ({clause}): {reason}");
            }
        }
    }
}

/// The sizing run: each step's runs, the plant-off's, three each in
/// `sizing_order`; `TAX_STEPS` is the least step whose shift reaches the
/// sizing factor's δ on both `JSON.SET` rows, δ the plant-off median's share.
fn sizing(paths: &[&str]) {
    let json_rows = [row_name(ROWS[0]), row_name(ROWS[3])];
    let mut order = Vec::new();
    let mut by_step: std::collections::BTreeMap<String, Vec<[f64; 2]>> = Default::default();
    let mut turbo_off = true;
    for path in paths {
        let text =
            std::fs::read_to_string(path).unwrap_or_else(|e| refused(&format!("{path}: {e}")));
        let head = claim::head(&text, "sizing", path).unwrap_or_else(|why| refused(&why));
        let step =
            claim::head_field(&head, "steps").unwrap_or_else(|why| refused(&why)).to_string();
        let bench = claim::head(&text, "bracket_entry", path).unwrap_or_else(|why| refused(&why));
        let leg = claim::head_field(&bench, "leg").unwrap_or_else(|why| refused(&why));
        if leg != "plant" {
            refused(&format!("{path}: a sizing run is the plant's, its binary reads leg {leg}"));
        }
        let run = Run::parse(path, &text);
        for row in &json_rows {
            let commands = run.get(row, "commands").unwrap_or_else(|why| refused(&why));
            if commands != COMMANDS_PER_ROUND.to_string() {
                refused(&format!(
                    "{path}: row={row} commands={commands}, not {COMMANDS_PER_ROUND}"
                ));
            }
        }
        let start = claim::head_field(&bench, "no_turbo").unwrap_or("unknown");
        turbo_off &= claim::turbo_off(start, run.get("run_end", "no_turbo").unwrap_or("unknown"));
        by_step
            .entry(step.clone())
            .or_default()
            .push(json_rows.clone().map(|row| run.number(&row, "ns_per_command")));
        order.push((step, 0));
    }
    let want: Vec<(&str, usize)> =
        claim::sizing_order().into_iter().map(|step| (step, 0)).collect();
    claim::in_order(&order, &want).unwrap_or_else(|why| refused(&why));
    let medians = |step: &str| -> Vec<f64> {
        let runs = &by_step[step];
        (0..2)
            .map(|row| claim::median_of(&runs.iter().map(|run| run[row]).collect::<Vec<_>>()))
            .collect()
    };
    let off = medians("off");
    let steps: Vec<(&str, Vec<f64>)> =
        claim::SIZING_STEPS[1..].iter().map(|step| (*step, medians(step))).collect();
    for (step, at) in &steps {
        let shifts: Vec<String> = at
            .iter()
            .zip(&off)
            .map(|(m, o)| format!("{:.2}", (m - o) / (ROW_REJECT_OVER * o)))
            .collect();
        println!(
            "row=sizing_step steps={step} shift_delta={} off_ns={:.3},{:.3}",
            shifts.join(","),
            off[0],
            off[1]
        );
    }
    match (turbo_off, claim::size(&off, &steps, ROW_REJECT_OVER)) {
        (true, Some(step)) => {
            println!("row=sizing tax_steps={step} factor={} verdict=SIZED", claim::SIZING_FACTOR)
        }
        (false, _) => println!("row=sizing verdict=VOID reason=turbo"),
        (true, None) => println!(
            "row=sizing factor={} verdict=VOID reason=no-step-reaches",
            claim::SIZING_FACTOR
        ),
    }
}

/// The count alone, each row's candidate less base, its A/A and the plant's,
/// with the split: what the verdict reads of it, printed before any run.
fn count_only(count_dir: &str) {
    let counts: Vec<Vec<Count>> = COUNT_LEGS.iter().map(|leg| leg_counts(count_dir, leg)).collect();
    for (index, at) in ROWS.iter().enumerate() {
        let [base, candidate, again, plant] = [0, 1, 2, 3].map(|leg| &counts[leg][index]);
        let (guard, store, suspects) = claim::split(candidate, base);
        let suspects: Vec<String> =
            suspects.iter().map(|(file, n)| format!("{file}:{n:+.2}")).collect();
        println!(
            "row={}_count count={:.2} budget={} count_aa={:.3} plant_count={:.2} guard={guard:.2} \
             store={store:.2} taken_out={:.2} plant_calls={:.4} suspects={}",
            row_name(*at),
            candidate.instructions - base.instructions,
            BUDGET[index],
            (candidate.instructions - again.instructions).abs(),
            plant.instructions - base.instructions,
            candidate.taken_out - base.taken_out,
            plant.calls.get(PLANT_FUNCTION).copied().unwrap_or(0.0),
            suspects.join(","),
        );
    }
}

/// The hot symbols of a leg's link, by its count's `JSON.SET` rows.
fn hot(count_dir: &str, leg: &str, nm: &str) {
    let counts = leg_counts(count_dir, leg);
    let nm = std::fs::read_to_string(nm).unwrap_or_else(|e| refused(&format!("{nm}: {e}")));
    for name in claim::hot(&[&counts[0], &counts[3]], &nm) {
        println!("{name}");
    }
}

/// A link's facts for its run's head.
fn link(nm: &str, hot: &str) {
    let nm = std::fs::read_to_string(nm).unwrap_or_else(|e| refused(&format!("{nm}: {e}")));
    let hot = std::fs::read_to_string(hot).unwrap_or_else(|e| refused(&format!("{hot}: {e}")));
    let names: Vec<&str> = hot.lines().filter(|line| !line.is_empty()).collect();
    let link = claim::link(&nm, &names).unwrap_or_else(|why| refused(&why));
    let addresses: Vec<String> = link.addresses.iter().map(u64::to_string).collect();
    println!("order={:016x} code={:016x} addresses={}", link.order, link.code, addresses.join(","));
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
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] => run(),
        ["order", "claim"] => {
            claim::claim_order().iter().for_each(|(leg, seed)| println!("{leg} {seed}"))
        }
        ["order", "sizing"] => claim::sizing_order().iter().for_each(|step| println!("{step}")),
        ["count", dir] => count_only(dir),
        ["hot", dir, leg, nm] => hot(dir, leg, nm),
        ["link", nm, hot_file] => link(nm, hot_file),
        ["verdict", dir, runs @ ..] => verdict(dir, runs),
        ["sizing", runs @ ..] => sizing(runs),
        _ => refused(
            "usage: [order claim|sizing | count <count-dir> | hot <count-dir> <leg> <nm> \
             | link <nm> <hot> | verdict <count-dir> <run>… | sizing <run>…]",
        ),
    }
}

/// One run of this leg's six rows, then the reply account's paths, whose
/// lines a count alone reads.
fn run() {
    let counts = Counts::from_env();
    let step_ns = clock_step_ns();
    println!(
        "# bracket_entry leg={} rounds={ROUNDS} commands={} warmup_rounds=1 \
         buffer_bytes={} clock_step_ns={step_ns:.0} no_turbo={}{}",
        leg::LEG,
        counts.commands,
        BenchRig::BUFFER_BYTES,
        no_turbo(),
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
    paths::run(&counts);
    println!("row=run_end no_turbo={}", no_turbo());
}

/// What this leg's plane counts: the one part a base checkout adapts. The
/// candidate counts its parse stage's commands and its commits, which `INFO`
/// renders.
mod leg {
    use super::*;

    /// The candidate's leg, or the plant's: the candidate built with
    /// `inf_canary_zero_index_tax`.
    pub const LEG: &str = if cfg!(inf_canary_zero_index_tax) { "plant" } else { "candidate" };
    /// A run whose every clause holds: the candidate's figures await the base's.
    pub const LIVE: &str = "LIVE";

    /// Commands the planted tax ran, on the plant's build alone.
    pub fn taxed(rig: &mut BenchRig) -> Option<u64> {
        #[cfg(inf_canary_zero_index_tax)]
        return Some(rig.zero_index_tax());
        #[cfg(not(inf_canary_zero_index_tax))]
        {
            let _ = rig;
            None
        }
    }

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
