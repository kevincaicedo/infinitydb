//! The first step: the trace's writer over the tree as built, at model
//! size. One cell and one connection run a geometry's writes, a commanded
//! checkpoint, a kill and a second life on the durable node every durable
//! scenario boots. The tree has no root yet, so the tail's and the
//! objects' lines are judged here by local predicates, and each run prints
//! its trace between two marker lines for a replay outside this
//! repository. No seed is counted by either.

use std::path::PathBuf;
use std::rc::Rc;

use inf_foundation::rng::SplitMix64;
use inf_foundation::time::{Clock, Nanos, VirtualClock};
use inf_server::{SimDisk, StallConfig};

use super::trace::{
    Command, ObjectName, Observation, Outcome, ReplyClass, TraceCounts, TraceWriter, key_bytes,
    section_name, value_bytes,
};
use crate::durable::{DurableScenario, MiniClient, Node, TraceObserver, boot, build_disk};

/// Scheduler steps a wait may take before the rig calls the node stalled.
const STEPS_MAX: u32 = 20_000;

/// A model-sized durable node under an armed trace writer.
struct Rig {
    node: Option<Node>,
    client: Option<MiniClient>,
    rng: SplitMix64,
    clock: Rc<VirtualClock>,
    disk: SimDisk,
    observer: TraceObserver,
    scenario: DurableScenario,
}

impl Rig {
    /// Boots `m2-durable`'s node at `seed` with one cell, its trace armed
    /// before the boot, and makes section 0: the model's start holds it,
    /// so its create is no line of the client's.
    fn new(geometry: &str, seed: u64) -> Rig {
        Rig::over(seed, Some(TraceWriter::new(geometry, seed)))
    }

    /// [`Self::new`] under `writer`, or under none.
    fn over(seed: u64, writer: Option<TraceWriter>) -> Rig {
        let clock = Rc::new(VirtualClock::new(Nanos(1)));
        let disk = build_disk(seed, Some(&StallConfig::write_reorder()));
        let mut scenario = DurableScenario::m2_durable(seed);
        scenario.cells = 1;
        let observer = TraceObserver::default();
        if let Some(writer) = writer {
            observer.arm_root_trace(writer);
        }
        let rng = SplitMix64::new(seed);
        let mut rig = Rig { node: None, client: None, rng, clock, disk, observer, scenario };
        rig.boot();
        let name = section_name(0);
        let create: [&[u8]; 7] =
            [b"INF.NS", b"CREATE", &name, b"MODE", b"durable", b"FSYNC", b"always"];
        assert_eq!(rig.call(&create), b"+OK\r\n", "the birth's create");
        rig.use_section();
        rig
    }

    /// A life: the node booted and stepped to its recovery's end, and the
    /// one connection made.
    fn boot(&mut self) {
        let dir = PathBuf::from("node");
        let node = boot(&self.scenario, dir, &self.disk, &self.clock, &self.observer);
        self.node = Some(node.expect("boot"));
        for _ in 0..STEPS_MAX {
            if self.node.as_ref().is_some_and(Node::ready) {
                let node = self.node.as_mut().expect("the node just booted");
                self.client = Some(MiniClient::connect(node, 0));
                return;
            }
            self.step();
        }
        panic!("the node did not recover in {STEPS_MAX} steps");
    }

    fn use_section(&mut self) {
        let name = section_name(0);
        assert_eq!(self.call(&[b"INF.NS", b"USE", &name]), b"+OK\r\n", "the section's use");
    }

    fn step(&mut self) {
        let node = self.node.as_mut().expect("a live node");
        node.step(&mut self.rng, &self.clock, &self.disk, self.scenario.step_ns_max).expect("step");
    }

    /// Sends `argv` and steps the node until its reply.
    fn call(&mut self, argv: &[&[u8]]) -> Vec<u8> {
        let (node, client) = (self.node.as_mut().expect("a live node"), self.client.as_mut());
        client.expect("a connection").send(node, argv);
        for _ in 0..STEPS_MAX {
            self.step();
            let (node, client) = (self.node.as_mut().expect("a live node"), self.client.as_mut());
            if let Some(reply) = client.expect("a connection").recv(node) {
                return reply;
            }
        }
        panic!("no reply to {argv:?} in {STEPS_MAX} steps");
    }

    /// One command of the client's: its `cmd` line at the write, its
    /// `reply` line at the read. A write goes to section 0.
    fn command(&mut self, command: Command, key: Option<u32>) -> ReplyClass {
        let section = command.is_write().then_some(0);
        let mut sent = None;
        self.observer.root_trace(|trace| sent = Some(trace.cmd(command, section, key)));
        let sent = sent.expect("the trace is armed");
        let (key, value) = (key.map(key_bytes), sent.place.map(value_bytes));
        let (key, value) =
            (key.as_deref().unwrap_or_default(), value.as_deref().unwrap_or_default());
        let reply = match command {
            Command::Set => self.call(&[b"SET", key, value]),
            Command::Del => self.call(&[b"DEL", key]),
            Command::Checkpoint => self.call(&[b"INF.CKPT", b"WAIT"]),
            Command::SetEx | Command::Create | Command::Drop => {
                panic!("the first step sends no {command:?}")
            }
        };
        // The wire's own class: a RESP error is a refusal.
        let class = if reply.first() == Some(&b'-') { ReplyClass::Refused } else { ReplyClass::Ok };
        self.observer.root_trace(|trace| trace.reply(sent.ordinal, class));
        class
    }

    fn rests(&self) -> usize {
        let mut rests = 0;
        self.observer.root_trace(|trace| {
            rests = trace.lines().iter().filter(|l| matches!(l, Observation::Rest { .. })).count();
        });
        rests
    }

    /// Steps the node until the writer counts it at rest once more.
    fn rest(&mut self) {
        let before = self.rests();
        for _ in 0..STEPS_MAX {
            self.step();
            if self.rests() > before {
                return;
            }
        }
        panic!("the node did not rest in {STEPS_MAX} steps");
    }

    /// A kill: the connection and the node dropped, the disk as it stands.
    fn kill(&mut self) {
        self.client = None;
        self.node = None;
    }

    /// Ends the run with its node alive: the trace's text, its lines and
    /// its counts. The drop that follows is the run's end, no kill.
    fn finish(self) -> (String, Vec<Observation>, TraceCounts) {
        let mut out = None;
        self.observer.root_trace(|trace| {
            let text = trace.finish();
            out = Some((text, trace.lines().to_vec(), trace.counts()));
        });
        out.expect("the trace is armed")
    }
}

/// `node`'s writes, a commanded checkpoint, a rest, a kill, a second life
/// and its rest: the schedule a right engine's quiet life and reopen is.
fn two_lives(seed: u64) -> (String, Vec<Observation>, TraceCounts) {
    let mut rig = Rig::new("node", seed);
    assert_eq!(rig.command(Command::Set, Some(0)), ReplyClass::Ok);
    assert_eq!(rig.command(Command::Del, Some(0)), ReplyClass::Ok);
    assert_eq!(rig.command(Command::Set, Some(0)), ReplyClass::Ok);
    assert_eq!(rig.command(Command::Checkpoint, None), ReplyClass::Ok);
    rig.rest();
    rig.kill();
    rig.boot();
    rig.use_section();
    rig.rest();
    let (text, lines, counts) = rig.finish();
    println!("irt1-trace-begin node-{seed:x}\n{text}irt1-trace-end");
    println!("first-step node-{seed:x}: {}", reading(&lines, counts));
    (text, lines, counts)
}

/// The first step's counts over one trace, each read off its lines.
fn reading(lines: &[Observation], counts: TraceCounts) -> String {
    let count = |name: &str| lines.iter().filter(|line| line.name() == name).count();
    let (mut written, mut below, mut dead, mut late) = (0, 0, false, 0);
    for line in lines {
        match line {
            Observation::TailWrite { end, result: Outcome::Ok, .. } => {
                written = written.max(*end);
                late += usize::from(dead);
            }
            Observation::TailSync { end, result: Outcome::Ok, .. } if *end < written => below += 1,
            Observation::Kill { .. } => dead = true,
            Observation::BootEnd { .. } => dead = false,
            _ => {}
        }
    }
    format!(
        "lines={} calls={} calls_unmapped={} records_other={} records_unplaced={} tail_writes={} \
         tail_syncs={} syncs_below_written={below} tail_writes_kill_to_boot_end={late} \
         segment_creates={} directory_syncs={} rests={}",
        lines.len(),
        counts.calls,
        counts.calls_unmapped,
        counts.records_other,
        counts.records_unplaced,
        count("tail-write"),
        count("tail-sync"),
        count("segment-create"),
        count("directory-sync"),
        count("rest"),
    )
}

/// The line index of the first line `wanted` accepts.
fn first(lines: &[Observation], what: &str, wanted: impl Fn(&Observation) -> bool) -> usize {
    lines.iter().position(wanted).unwrap_or_else(|| panic!("no {what} line in the trace"))
}

/// The tail's rows: each place is brought into the file once, in order,
/// and a write's `ok` follows a `tail-sync ok` whose end covers its place.
fn judge_tail(lines: &[Observation], counts: TraceCounts) {
    let mut places = Vec::new();
    let (mut durable, mut write) = (0, 0);
    for line in lines {
        match line {
            Observation::TailWrite { places: more, result: Outcome::Ok, .. } => {
                places.extend_from_slice(more);
            }
            Observation::TailSync { end, result: Outcome::Ok, .. } => {
                assert!(*end >= durable, "a sync's end went back: {line:?}");
                assert!(*end as usize <= places.len(), "a sync covers what no write wrote");
                durable = *end;
            }
            Observation::Cmd { command, .. } if command.is_write() => write += 1,
            Observation::Reply { ordinal, class: ReplyClass::Ok } if *ordinal <= 3 => {
                assert!(durable >= write, "write {write} was served ahead of its sync");
            }
            _ => {}
        }
    }
    assert_eq!(places, [1, 2, 3], "each place once, in order");
    assert_eq!(durable, 3, "the tail's durable end");
    assert_eq!(counts.records_unplaced, 0, "a tail record no command wrote");
    assert_eq!(counts.lines_past, 0, "a model-sized trace is under its cap");
}

/// The objects' rows: an image's create, its close, its name's barrier
/// and the commit, in that order under one name; the image holds the one
/// live write, and the checkpoint's reply follows the commit.
fn judge_objects(lines: &[Observation]) {
    let create = first(lines, "object-create", |l| matches!(l, Observation::ObjectCreate { .. }));
    let Observation::ObjectCreate { name, result: Outcome::Ok, .. } = lines[create] else {
        panic!("the image's create failed: {:?}", lines[create]);
    };
    let named = |other: &ObjectName| *other == name;
    let close = first(
        lines,
        "object-close",
        |l| matches!(l, Observation::ObjectClose { name, result: Outcome::Ok, .. } if named(name)),
    );
    let synced = |l: &Observation| {
        let Observation::ObjectNameSync { name, result: Outcome::Ok, .. } = l else { return false };
        named(name)
    };
    let sync = first(lines, "object-name-sync", synced);
    let commit = first(lines, "manifest-swap", |l| {
        matches!(l, Observation::ManifestSwap { result: Outcome::Ok })
    });
    let reply = first(lines, "the checkpoint's reply", |l| {
        matches!(l, Observation::Reply { ordinal: 4, class: ReplyClass::Ok })
    });
    assert!(create < close && close < sync && sync < commit && commit < reply, "the order");
    let Observation::ObjectClose { places, end, .. } = &lines[close] else { unreachable!() };
    assert_eq!((places.as_slice(), *end), ([3].as_slice(), 3), "the image's entries and end");
}

/// The harness's lines: two lives, each booted and rested, a kill between.
fn judge_lives(lines: &[Observation], text: &str) {
    let names: Vec<_> = lines.iter().map(Observation::name).collect();
    let harness = |name: &&str| matches!(*name, "boot" | "boot-end" | "kill" | "rest");
    let acts: Vec<_> = names.iter().copied().filter(harness).collect();
    assert_eq!(acts, ["boot", "boot-end", "rest", "kill", "boot", "boot-end", "rest"]);
    // The second boot finds the three places the first life wrote, in the
    // files the tail's directory lists, and no root: the first, a birth,
    // finds nothing and has no line.
    let kept: Vec<_> = lines.iter().filter(|line| line.name() == "kept").collect();
    let [Observation::Kept { root_end: None, tail_end: 3, listing, holes }] = kept.as_slice()
    else {
        panic!("one kept line, at the second boot: {kept:?}");
    };
    assert!(!listing.is_empty() && holes.is_empty(), "the tail's files and no hole: {kept:?}");
    assert!(text.starts_with("irt1 node "), "the head line");
    let end = text.lines().last().expect("an end line");
    assert!(end.starts_with(&format!("end {} unlogged=0 ", lines.len())), "the end line: {end}");
}

/// A buffered tail: a write and its barrier are two calls.
#[test]
fn a_buffered_life_writes_the_tails_and_the_objects_rows_in_order() {
    let (text, lines, counts) = two_lives(0xC0_FFEE);
    judge_tail(&lines, counts);
    judge_objects(&lines);
    judge_lives(&lines, &text);
}

/// A direct tail: a write-through is one call, durable as it lands, and
/// the trace holds its write's line and its barrier's.
#[test]
fn a_write_through_life_writes_the_same_rows() {
    let (text, lines, counts) = two_lives(0xC0_FFEF);
    judge_tail(&lines, counts);
    judge_objects(&lines);
    judge_lives(&lines, &text);
}

/// Two runs of a seed write one trace, byte for byte.
#[test]
fn a_seeds_two_runs_write_one_trace() {
    assert_eq!(two_lives(0xC0_FFEE).0, two_lives(0xC0_FFEE).0);
}

/// What a run leaves: its state hash, its apply trace, the disk's image and
/// the injected clock. The run writes past a rotation, checkpoints, is cut
/// and boots again.
fn left_by(seed: u64, writer: Option<TraceWriter>) -> (u64, Vec<u8>, u64, Nanos) {
    let mut rig = Rig::over(seed, writer);
    for write in 0..60 {
        rig.call(&[b"SET", &key_bytes(write % 7), &[b'v'; 900]]);
        if write % 20 == 19 {
            rig.call(&[b"INF.CKPT", b"WAIT"]);
        }
    }
    rig.kill();
    rig.observer.power_cut(&rig.disk, rig.clock.now(), seed);
    rig.boot();
    for _ in 0..200 {
        rig.step();
    }
    rig.kill();
    let (state, applied) = (rig.observer.state_hash(), rig.observer.trace_bytes());
    (state, applied, rig.disk.image_digest(), rig.clock.now())
}

/// The writer moves nothing of the run it reads: its read-backs draw no
/// random number, spend no fault and log no call.
#[test]
fn an_armed_run_is_the_unarmed_run() {
    for seed in [0xC0_FFEE, 0xC0_FFEF] {
        let armed = left_by(seed, Some(TraceWriter::new("node", seed)));
        assert_eq!(left_by(seed, None), armed, "seed {seed:#x}");
    }
}
