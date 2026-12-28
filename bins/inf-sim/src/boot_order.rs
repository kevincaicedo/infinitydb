//! The boot's order: what a boot serves, and what it acknowledges over, is
//! durable first (ADR-0243 D2, D6). One cell of the durable node is killed
//! (the node dropped, the disk as it stands) with a log segment whose bytes
//! no barrier covered; the next life boots, answers and acknowledges, and a
//! power cut is drawn at every step of it.
//!
//! The oracle is the client's own record, read back over the wire after the
//! cut: once an `always` write is answered, every key answered before it in
//! that life is there. It reads no counter of the recovery's. What the kill
//! left undurable is read from the disk's log of writes and barriers, so a
//! run that left nothing is `VACUOUS` and never green.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use inf_foundation::rng::SplitMix64;
use inf_foundation::time::{Clock, Nanos, VirtualClock};
use inf_log::fs::sim::{CallCursor, CallResult, DiskCall, DiskFile};
use inf_log::{SegmentId, parse_segment_file_name, segment_file_name};
use inf_server::{SegmentIoMode, SimDisk, StallConfig};

use crate::durable::{DurableScenario, MiniClient, Node, TraceObserver, boot, build_disk, bulk};

mod attach;
mod controls;
mod drops;
mod empty_seal;
mod failed_sync;
mod gaps;
mod handed_on;
mod trailing;
mod unlinks;

/// Power cuts drawn at each step of the life under test.
const DRAWS: u64 = 32;
/// Scheduler steps a wait may take before the rig calls the node stalled.
const STEPS_MAX: u32 = 20_000;
/// Steps cut past the last reply: the boot's barriers have folded by then.
const STEPS_AFTER: u32 = 12;
/// The directories a boot syncs, each through a barrier of its ledger.
const BOOT_DIRECTORIES: u32 = inf_log::limits::BOOT_DIRS_MAX;
const DATA_DIR: &str = "node";

/// A namespace of the rig, by its fsync class.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Class {
    Everysec,
    Always,
    /// An `everysec` tiered namespace whose values ride extents.
    Blob,
    /// An `always` one.
    AlwaysBlob,
}

/// The namespaces of a rig whose rows read the log alone.
const LOG: &[Class] = &[Class::Everysec, Class::Always];
/// Those and the tiered one.
const WITH_BLOBS: &[Class] = &[Class::Everysec, Class::Always, Class::Blob];

impl Class {
    fn name(self) -> &'static [u8] {
        match self {
            Class::Everysec => b"everysec",
            Class::Always => b"always",
            Class::Blob => b"blob",
            Class::AlwaysBlob => b"always-blob",
        }
    }

    fn create(self) -> Vec<&'static [u8]> {
        let mut create: Vec<&[u8]> = vec![b"INF.NS", b"CREATE", self.name(), b"MODE", b"durable"];
        match self {
            Class::Everysec | Class::Always => create.extend([b"FSYNC".as_slice(), self.name()]),
            Class::Blob | Class::AlwaysBlob => create.extend([
                b"FSYNC".as_slice(),
                if self == Class::Blob { b"everysec" } else { b"always" },
                b"MEM-BUDGET",
                b"3mb",
                b"MUTABLE-FRACTION",
                b"100",
                b"MAINTAIN-SLICE",
                b"1mb",
                b"BLOB-THRESHOLD",
                b"4kb",
                b"TIER-IO-MODE",
                b"buffered",
            ]),
        }
        create
    }
}

/// One key the client wrote, once. Its value is the key and `pad` bytes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Entry {
    class: Class,
    key: &'static str,
    pad: usize,
}

impl Entry {
    const fn everysec(key: &'static str) -> Entry {
        Entry { class: Class::Everysec, key, pad: 0 }
    }

    const fn always(key: &'static str) -> Entry {
        Entry { class: Class::Always, key, pad: 0 }
    }

    /// A value past the tiered namespace's 4 KiB blob threshold.
    const fn blob(key: &'static str) -> Entry {
        Entry { class: Class::Blob, key, pad: 8 << 10 }
    }

    fn padded(self, pad: usize) -> Entry {
        Entry { pad, ..self }
    }

    fn value(self) -> Vec<u8> {
        let mut value = format!("{}-value", self.key).into_bytes();
        value.resize(value.len() + self.pad, b'.');
        value
    }
}

const BASE: Entry = Entry::always("base");
const WARM: Entry = Entry::always("warm");
const OLD: Entry = Entry::everysec("old");
const FILL: Entry = Entry::everysec("fill");
const MORE: Entry = Entry::everysec("more");
const MID: Entry = Entry::everysec("mid");
const LATE: Entry = Entry::everysec("late");
const NEW: Entry = Entry::always("new");

/// What a reply in flight answers.
#[derive(Copy, Clone, Debug)]
enum Asked {
    Plain,
    Set(Entry),
    Get(Entry),
    Del(Entry),
}

/// One life of the node: booted, stepped, and dropped at its kill.
struct Life {
    node: Node,
    rng: SplitMix64,
    clock: Rc<VirtualClock>,
    disk: SimDisk,
    step_ns_max: u64,
    conns: Vec<(Class, MiniClient, VecDeque<Asked>)>,
}

impl Life {
    fn boot(
        scenario: &DurableScenario,
        disk: &SimDisk,
        clock: &Rc<VirtualClock>,
    ) -> std::io::Result<Life> {
        let node = boot(scenario, PathBuf::from(DATA_DIR), disk, clock, &TraceObserver::default())?;
        Ok(Life {
            node,
            rng: SplitMix64::new(scenario.seed),
            clock: Rc::clone(clock),
            disk: disk.clone(),
            step_ns_max: scenario.step_ns_max,
            conns: Vec::new(),
        })
    }

    fn step(&mut self) -> std::io::Result<()> {
        self.node.step(&mut self.rng, &self.clock, &self.disk, self.step_ns_max)
    }

    /// One connection a class of `classes`, each in its namespace.
    fn connect(&mut self, classes: &[Class]) {
        for &class in classes {
            let client = MiniClient::connect(&mut self.node, 0);
            self.conns.push((class, client, VecDeque::new()));
            self.send(class, &[b"INF.NS", b"USE", class.name()], Asked::Plain);
        }
    }

    fn send(&mut self, class: Class, argv: &[&[u8]], asked: Asked) {
        let conn = self.conns.iter_mut().find(|(of, ..)| *of == class);
        let (_, client, pending) = conn.expect("a connection of each class");
        client.send(&mut self.node, argv);
        pending.push_back(asked);
    }

    fn ask(&mut self, asked: Asked) {
        match asked {
            Asked::Set(e) => {
                self.send(e.class, &[b"SET", e.key.as_bytes(), &e.value()], asked);
            }
            Asked::Get(e) => self.send(e.class, &[b"GET", e.key.as_bytes()], asked),
            Asked::Del(e) => self.send(e.class, &[b"DEL", e.key.as_bytes()], asked),
            Asked::Plain => unreachable!("a plain command is sent by its own text"),
        }
    }

    /// The replies this step brought, the `everysec` connection's first.
    fn replies(&mut self) -> Vec<(Asked, Vec<u8>)> {
        let mut out = Vec::new();
        for (_, client, pending) in &mut self.conns {
            while let Some(reply) = client.recv(&mut self.node) {
                out.push((pending.pop_front().expect("a reply to a command sent"), reply));
            }
        }
        out
    }

    fn answered(&self) -> bool {
        self.conns.iter().all(|(_, _, pending)| pending.is_empty())
    }
}

/// The client's record: what one life answered, and what a later one owes.
struct Record {
    /// The namespaces the client connects to in each life.
    classes: &'static [Class],
    written: Vec<Entry>,
    /// How many were written before each life after the first began.
    lives: Vec<usize>,
    /// Deleted under `everysec` with nothing acknowledged after: a cut may
    /// take the `DEL` back, and then the whole value is there.
    deleted: Vec<Entry>,
    /// Answered by this life with no `always` acknowledgment since.
    answered: Vec<Entry>,
    /// Answered ahead of an `always` acknowledgment, or by one.
    owed: Vec<Entry>,
}

impl Record {
    fn of(classes: &'static [Class]) -> Record {
        let (written, deleted) = (Vec::new(), Vec::new());
        let (answered, owed) = (Vec::new(), Vec::new());
        Record { classes, written, lives: Vec::new(), deleted, answered, owed }
    }

    fn reply(&mut self, asked: Asked, reply: &[u8]) {
        match asked {
            Asked::Plain => assert_eq!(reply, b"+OK\r\n", "the rig's own command"),
            Asked::Set(entry) => {
                assert_eq!(reply, b"+OK\r\n", "{entry:?}");
                self.answered.push(entry);
                if matches!(entry.class, Class::Always | Class::AlwaysBlob) {
                    self.owed.append(&mut self.answered);
                }
            }
            Asked::Get(entry) => {
                assert_eq!(reply, bulk(&entry.value()), "VACUOUS: {entry:?} not replayed");
                self.answered.push(entry);
            }
            Asked::Del(entry) => {
                assert_eq!(reply, b":1\r\n", "{entry:?}");
                self.deleted.push(entry);
            }
        }
    }
}

/// The rig: one disk, its lives one after another, and the client's record.
struct Rig {
    scenario: DurableScenario,
    disk: SimDisk,
    clock: Rc<VirtualClock>,
    calls: CallCursor,
    /// The segments with a write no barrier has covered, by the disk's log.
    uncovered: BTreeSet<SegmentId>,
    directory_syncs: u32,
    /// What each step did to the log directory's names, in order.
    log_names: Vec<(u32, LogName)>,
    life: Option<Life>,
    /// Scheduler steps of every life so far.
    steps: u32,
    record: Record,
    cuts: Option<Cuts>,
}

/// One change of the log directory, or its barrier's return.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum LogName {
    Removed(SegmentId),
    Made(SegmentId),
    Synced,
}

/// The cuts of the life under test and what they showed.
#[derive(Default)]
struct Cuts {
    step: u32,
    /// Images judged already, by what the record owed at the cut.
    judged: BTreeSet<(u64, usize)>,
    /// Cuts that took an answered key nothing was acknowledged over: the
    /// bytes the kill left were a cut's to take.
    taken: u32,
    /// Images judged with an `always` write owed over an older life's key.
    judged_over: u32,
    /// Two frames of one life, the earlier and the later.
    pair: Option<(Entry, Entry)>,
    /// Images that hold the pair's later frame and not its earlier one.
    holes: u32,
    /// Those of them that hold some of the earlier one's bytes.
    torn: u32,
    red: Vec<String>,
}

impl Rig {
    fn new(seed: u64, io_mode: SegmentIoMode, classes: &'static [Class]) -> Rig {
        // Each barrier takes some steps, so a cut falls between any two of
        // the boot's; no stall episode and no wedge.
        let stall = StallConfig { base_ns: 1_000_000, ..StallConfig::write_reorder() };
        let disk = build_disk(seed, Some(&stall));
        let scenario = DurableScenario {
            cells: 1,
            io_mode,
            step_ns_max: 400_000,
            ckpt_interval_bytes: 1 << 40,
            ..DurableScenario::m2_durable(seed)
        };
        let mut rig = Rig {
            scenario,
            calls: disk.call_cursor(),
            disk,
            clock: Rc::new(VirtualClock::new(Nanos(1))),
            uncovered: BTreeSet::new(),
            directory_syncs: 0,
            log_names: Vec::new(),
            life: None,
            steps: 0,
            record: Record::of(classes),
            cuts: None,
        };
        rig.boot();
        rig.create_namespaces();
        rig
    }

    fn create_namespaces(&mut self) {
        let life = self.life.as_mut().expect("a live node");
        let mut admin = MiniClient::connect(&mut life.node, 0);
        for class in self.record.classes {
            let create = class.create();
            let (node, rng, clock) = (&mut life.node, &mut life.rng, &life.clock);
            let reply = admin.call(node, rng, clock, &life.disk, life.step_ns_max, &create);
            assert_eq!(reply.expect("step").as_deref(), Some(b"+OK\r\n".as_slice()));
        }
        admin.close(&mut life.node);
        self.connect();
        self.settle();
    }

    /// The client's connections, in the live node.
    fn connect(&mut self) {
        self.life.as_mut().expect("a live node").connect(self.record.classes);
    }

    /// `INFO persistence`, field by field, read over a connection of its own.
    fn info(&mut self) -> BTreeMap<String, String> {
        let life = self.life.as_mut().expect("a live node");
        let mut admin = MiniClient::connect(&mut life.node, 0);
        let (node, rng, clock) = (&mut life.node, &mut life.rng, &life.clock);
        let argv: [&[u8]; 2] = [b"INFO", b"persistence"];
        let reply = admin.call(node, rng, clock, &life.disk, life.step_ns_max, &argv);
        admin.close(&mut life.node);
        let reply = String::from_utf8(reply.expect("step").expect("a reply")).expect("text");
        let fields = reply.lines().filter_map(|line| line.split_once(':'));
        fields.map(|(name, value)| (name.to_string(), value.to_string())).collect()
    }

    /// One number of `INFO persistence`.
    fn info_number(&mut self, field: &str) -> u64 {
        let info = self.info();
        let value = info.get(field).unwrap_or_else(|| panic!("INFO persistence has no {field}"));
        value.parse().expect("a number")
    }

    /// Reads `INFO` until the boot's barriers have returned; a read takes some
    /// steps of its own.
    fn until_boot_durable(&mut self) {
        const READS: u32 = 100;
        let returned = (0..READS).any(|_| self.info_number("boot_durable") == 1);
        assert!(returned, "boot_durable is 0 after {READS} reads");
    }

    /// A life, not stepped yet.
    fn begin(&mut self) {
        self.directory_syncs = 0;
        let life = Life::boot(&self.scenario, &self.disk, &self.clock).expect("the boot");
        self.life = Some(life);
    }

    /// A life, stepped to its recovery's end.
    fn boot(&mut self) {
        self.begin();
        self.until("ready", |rig| rig.life.as_ref().is_some_and(|life| life.node.ready()));
    }

    fn step(&mut self) {
        self.steps += 1;
        let life = self.life.as_mut().expect("a live node");
        life.step().expect("a step of a live node");
        for (asked, reply) in life.replies() {
            self.record.reply(asked, &reply);
        }
        for entry in self.calls.take() {
            self.note_call(&entry.call, &entry.path, entry.result);
        }
        self.cut_here();
    }

    fn note_call(&mut self, call: &DiskCall, path: &Path, result: CallResult) {
        let segment = path.file_name().and_then(|name| name.to_str());
        let segment = segment.and_then(parse_segment_file_name);
        match (call, segment, result) {
            (
                DiskCall::Write { file: DiskFile::Segment, through, .. },
                Some(id),
                CallResult::Ok,
            ) if !through => {
                self.uncovered.insert(id);
            }
            // A barrier that left a write volatile leaves the file uncovered.
            (
                DiskCall::Sync { file: DiskFile::Segment, left_bytes: None },
                Some(id),
                CallResult::Ok,
            ) => {
                self.uncovered.remove(&id);
            }
            (DiskCall::DirectorySync, _, CallResult::Ok) => {
                self.directory_syncs += 1;
                if path.ends_with("log") {
                    self.log_names.push((self.steps, LogName::Synced));
                }
            }
            (DiskCall::Remove { file: DiskFile::Segment }, Some(id), CallResult::Ok) => {
                self.log_names.push((self.steps, LogName::Removed(id)));
            }
            (DiskCall::SegmentCreate { .. }, Some(id), CallResult::Ok) => {
                self.log_names.push((self.steps, LogName::Made(id)));
            }
            _ => {}
        }
    }

    fn until(&mut self, what: &str, done: impl Fn(&Rig) -> bool) {
        for _ in 0..STEPS_MAX {
            if done(self) {
                return;
            }
            self.step();
        }
        panic!("not {what} in {STEPS_MAX} steps");
    }

    fn settle(&mut self) {
        self.until("answered", |rig| rig.life.as_ref().is_some_and(Life::answered));
    }

    fn write(&mut self, entry: Entry) {
        self.record.written.push(entry);
        self.life.as_mut().expect("a live node").ask(Asked::Set(entry));
    }

    fn delete(&mut self, entry: Entry) {
        self.life.as_mut().expect("a live node").ask(Asked::Del(entry));
    }

    fn everysec_written(&self) -> Vec<Entry> {
        let written = self.record.written.iter().copied();
        written.filter(|entry| entry.class == Class::Everysec).collect()
    }

    fn segment(&self, id: SegmentId) -> Option<Vec<u8>> {
        segment(&self.disk, id)
    }

    /// The segment `entry`'s frame landed in, by the file's own bytes.
    fn landed_in(&self, entry: Entry) -> Option<SegmentId> {
        landed_in(&self.disk, entry)
    }

    /// Writes `entry` and waits for its reply and its frame.
    fn write_landed(&mut self, entry: Entry) -> SegmentId {
        self.write(entry);
        self.settle();
        self.until("landed", |rig| rig.landed_in(entry).is_some());
        self.landed_in(entry).expect("landed above")
    }

    /// The segments that hold data no barrier covered, by the disk's log and
    /// the files' bytes: a pre-zeroed next segment holds none.
    fn uncovered_with_data(&self) -> Vec<SegmentId> {
        let data = |id: &SegmentId| self.segment(*id).is_some_and(|b| b.iter().any(|b| *b != 0));
        self.uncovered.iter().copied().filter(data).collect()
    }

    /// The kill: the node dropped, the disk as it stands. Asserts what it
    /// left: `want` segments of data under no barrier, and an empty segment
    /// named after them, which the next boot resumes in.
    fn kill(&mut self, want: &[SegmentId]) {
        let left = self.uncovered_with_data();
        assert_eq!(left, want, "VACUOUS: the segments the kill left under no barrier");
        let data = |id: &SegmentId| self.segment(*id).is_some_and(|b| b.iter().any(|b| *b != 0));
        let next = (0..16).rev().map(SegmentId).find(data).expect("a segment with data").next();
        let empty = self.segment(next).is_some_and(|bytes| bytes.iter().all(|b| *b == 0));
        assert!(empty, "VACUOUS: no empty segment after the last with data");
        self.life = None;
        self.record.answered.clear();
        self.record.lives.push(self.record.written.len());
        self.disk.hold_barriers(None);
    }

    /// The power cut that left `image`: the node dropped, and the disk it is.
    fn cut_to(&mut self, image: SimDisk) {
        self.life = None;
        self.disk = image;
        self.disk.hold_barriers(None);
        self.calls = self.disk.call_cursor();
        self.uncovered.clear();
        self.log_names.clear();
        self.record.answered.clear();
        self.record.lives.push(self.record.written.len());
    }

    /// The life under test: a boot, a read of each of `old`, one `always`
    /// write, and a power cut at every step of it under every draw.
    fn boot_under_cuts(mut self, old: &[Entry]) -> Cuts {
        self.life_under_cuts(old);
        self.end_of_cuts()
    }

    /// Its first part, to the `always` write's reply.
    fn life_under_cuts(&mut self, old: &[Entry]) {
        self.cuts.get_or_insert_default();
        self.boot();
        self.connect();
        let life = self.life.as_mut().expect("a live node");
        for entry in old {
            life.ask(Asked::Get(*entry));
        }
        self.write(NEW);
        self.settle();
    }

    /// Its second: some steps more, and what every cut showed.
    fn end_of_cuts(mut self) -> Cuts {
        for _ in 0..STEPS_AFTER {
            self.step();
        }
        let cuts = self.cuts.take().expect("cuts armed above");
        assert!(cuts.taken > 0, "VACUOUS: no cut took what the kill left");
        assert!(cuts.judged_over > 0, "VACUOUS: no cut fell behind the acknowledgment");
        cuts
    }

    fn cut_here(&mut self) {
        let Some(mut cuts) = self.cuts.take() else { return };
        cuts.step += 1;
        for draw in 0..DRAWS {
            let image = self.disk.cut_copy(draw);
            // One image under one record has one verdict.
            if cuts.judged.insert((image.image_digest(), self.record.owed.len())) {
                self.judge(&image, &mut cuts, draw);
            }
        }
        self.cuts = Some(cuts);
    }

    /// Boots what the cut left and reads every key the client wrote.
    fn judge(&self, image: &SimDisk, cuts: &mut Cuts, draw: u64) {
        if let Some((earlier, later)) = cuts.pair
            && landed_in(image, later).is_some()
            && landed_in(image, earlier).is_none()
        {
            cuts.holes += 1;
            cuts.torn += u32::from(names_key(image, earlier));
        }
        let at = format!("seed {:#x} step {} draw {draw}", self.scenario.seed, cuts.step);
        let read = match read_after_cut(&self.scenario, image, self.clock.now(), &self.record) {
            Ok(read) => read,
            Err(err) => {
                cuts.red.push(format!("BOOT REFUSED after a cut: {at}: {err}"));
                return;
            }
        };
        let over = self.record.owed.contains(&NEW);
        cuts.judged_over += u32::from(over);
        for entry in &self.record.written {
            let (value, owed) = (&read[entry.key], self.record.owed.contains(entry));
            let deleted = self.record.deleted.contains(entry);
            if *value == bulk(&entry.value()) {
                // The cut took the `DEL` the kill left, and nothing else.
                cuts.taken += u32::from(deleted);
                continue;
            }
            if *value != b"$-1\r\n" {
                let read = value.escape_ascii();
                cuts.red.push(format!(
                    "A LIVE KEY'S VALUE IS GONE: {at}: {} reads {read}, acknowledged: {owed}",
                    entry.key
                ));
            } else if deleted {
                // The `DEL` outlived the cut.
            } else if owed {
                cuts.red.push(format!("ACKNOWLEDGED OVER A LOSS: {at}: {} is gone", entry.key));
            } else {
                cuts.taken += 1;
            }
        }
        // What a life wrote is served as far as it goes: nothing behind a
        // write that is gone. An older life's last write may be gone under a
        // later one's first, and is while nothing is acknowledged over it.
        let mut lives = self.record.written.as_slice();
        for at in self.record.lives.iter().rev().chain([&0]) {
            let (earlier, life) = lives.split_at(*at);
            lives = earlier;
            let gone = |entry: &&Entry| read[entry.key] == b"$-1\r\n";
            let kept = life.iter().filter(|entry| !self.record.deleted.contains(entry));
            let mut behind = kept.skip_while(|entry| !gone(entry));
            let first = behind.next().map_or("", |entry| entry.key);
            if let Some(served) = behind.find(|entry| !gone(entry)) {
                let what = format!("{} is served and {first} is gone", served.key);
                cuts.red.push(format!(
                    "NOT A PREFIX: seed {:#x} step {} draw {draw}: {what}",
                    self.scenario.seed, cuts.step
                ));
            }
        }
    }
}

fn segment(disk: &SimDisk, id: SegmentId) -> Option<Vec<u8>> {
    disk.contents(&Path::new(DATA_DIR).join("shard-0/log").join(segment_file_name(id)))
}

fn landed_in(disk: &SimDisk, entry: Entry) -> Option<SegmentId> {
    let value = entry.value();
    let holds = |bytes: Vec<u8>| bytes.windows(value.len()).any(|window| window == value);
    (0..16).map(SegmentId).find(|id| segment(disk, *id).is_some_and(holds))
}

/// Whether some of `entry`'s frame is in the log: its key's own bytes.
fn names_key(disk: &SimDisk, entry: Entry) -> bool {
    let key = entry.key.as_bytes();
    let holds = |bytes: Vec<u8>| bytes.windows(key.len()).any(|window| window == key);
    (0..16).any(|id| segment(disk, SegmentId(id)).is_some_and(holds))
}

/// Each written key's reply from a node booted over `image`.
fn read_after_cut(
    scenario: &DurableScenario,
    image: &SimDisk,
    now: Nanos,
    record: &Record,
) -> std::io::Result<BTreeMap<&'static str, Vec<u8>>> {
    let mut life = Life::boot(scenario, image, &Rc::new(VirtualClock::new(now)))?;
    let mut read = BTreeMap::new();
    for _ in 0..STEPS_MAX {
        life.step()?;
        if life.conns.is_empty() && life.node.ready() {
            life.connect(record.classes);
            for entry in &record.written {
                life.ask(Asked::Get(*entry));
            }
        }
        for (asked, reply) in life.replies() {
            if let Asked::Get(entry) = asked {
                read.insert(entry.key, reply);
            }
        }
        if read.len() == record.written.len() {
            return Ok(read);
        }
    }
    panic!("the node did not answer after the cut in {STEPS_MAX} steps");
}

fn any_segment(path: &Path) -> bool {
    DiskFile::of(path) == Some(DiskFile::Segment)
}

/// The hold on segment `ID` alone: the disk's holds are function pointers.
fn segment_named<const ID: u32>(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == segment_file_name(SegmentId(ID)).as_str())
}

/// The first life with two `always` writes acknowledged (the second rotates
/// onto a pre-zeroed segment under `Direct`), a next segment named and every
/// byte under a barrier.
fn settled(io_mode: SegmentIoMode) -> Rig {
    settled_with(io_mode, LOG)
}

fn settled_with(io_mode: SegmentIoMode, classes: &'static [Class]) -> Rig {
    settled_at(0x5400, io_mode, classes)
}

fn settled_at(seed: u64, io_mode: SegmentIoMode, classes: &'static [Class]) -> Rig {
    let mut rig = Rig::new(seed, io_mode, classes);
    for entry in [BASE, WARM] {
        rig.write(entry);
        rig.settle();
        rig.until("at rest behind a next segment", |rig| {
            let last = rig.landed_in(entry).expect("an acknowledged write landed");
            rig.segment(last.next()).is_some() && rig.uncovered.is_empty()
        });
    }
    rig
}

/// The first life, killed with one frame of its last written segment under
/// no barrier: every barrier on a segment held, then an `everysec` write
/// answered and landed.
fn one_segment_left(io_mode: SegmentIoMode) -> Rig {
    let mut rig = settled(io_mode);
    rig.disk.hold_barriers(Some(any_segment));
    let last = rig.write_landed(OLD);
    assert_eq!(rig.landed_in(WARM), Some(last), "VACUOUS: the write rotated under the hold");
    rig.kill(&[last]);
    rig
}

/// The first life with its last rotation's seal still out: frames in the
/// sealed segment and in the next, none under a barrier.
fn a_seal_out(io_mode: SegmentIoMode) -> (Rig, [SegmentId; 2]) {
    let mut rig = settled(io_mode);
    rig.disk.hold_barriers(Some(any_segment));
    let mut landed = Vec::new();
    // `Buffered`: three frames fill the 16 KiB segment, and the one that
    // rotates is of one sector, which a cut keeps or takes whole. A `Direct`
    // frame is a block already, and its ring takes no larger one.
    let pads = match io_mode {
        SegmentIoMode::Buffered => [5_500, 5_500, 4_700, 380],
        SegmentIoMode::Direct => [0; 4],
    };
    for (entry, pad) in [OLD, FILL, MORE, MID].into_iter().zip(pads) {
        landed.push(rig.write_landed(entry.padded(pad)));
    }
    let (sealed, last) = (landed[0], landed[3]);
    assert_eq!(last, sealed.next(), "VACUOUS: the seal's segment and one more");
    rig.until("a next segment", |rig| rig.segment(last.next()).is_some());
    (rig, [sealed, last])
}

/// The sealed segment's last written frame, and the next segment's first,
/// answered after it.
fn over_a_rotation(rig: &Rig, sealed: SegmentId) -> (Entry, Entry) {
    let written = &rig.record.written;
    let in_the_next = |entry: &Entry| rig.landed_in(*entry) == Some(sealed.next());
    let later = written.iter().position(in_the_next).expect("a frame in the next segment");
    assert_eq!(rig.landed_in(written[later - 1]), Some(sealed), "VACUOUS: no frame before it");
    (written[later - 1], written[later])
}

/// That life killed.
fn two_segments_left(io_mode: SegmentIoMode) -> (Rig, [SegmentId; 2]) {
    let (mut rig, left) = a_seal_out(io_mode);
    rig.kill(&left);
    (rig, left)
}

/// Runs `leg` in both I/O classes, prints each one's counts, and refuses the
/// first red of either.
fn judged(name: &str, leg: impl Fn(SegmentIoMode) -> Cuts) {
    let mut red = Vec::new();
    for io_mode in [SegmentIoMode::Buffered, SegmentIoMode::Direct] {
        let cuts = leg(io_mode);
        println!(
            "boot-order {name} {io_mode:?}: steps={} draws={DRAWS} images={} over_an_ack={} \
             taken={} reds={}",
            cuts.step,
            cuts.judged.len(),
            cuts.judged_over,
            cuts.taken,
            cuts.red.len()
        );
        red.extend(cuts.red.first().map(|first| format!("{name} {io_mode:?}: {first}")));
    }
    assert!(red.is_empty(), "{}", red.join("; "));
}

/// The segment a killed life was writing is not the one the next boot
/// resumes in: the boot syncs it before it acknowledges anything over it.
#[test]
fn a_killed_lifes_segment_is_durable_before_an_acknowledgment_over_it() {
    judged("one segment", |io_mode| one_segment_left(io_mode).boot_under_cuts(&[OLD]));
}

/// A second life killed with its directories' barriers returned and the old
/// segment's still out: a frame it sealed between the two attests nothing, so
/// a third boot syncs both lives' segments before it acknowledges.
#[test]
fn a_frame_sealed_inside_the_boots_barriers_attests_nothing() {
    judged("the run out", |io_mode| {
        let mut rig = one_segment_left(io_mode);
        let old = rig.landed_in(OLD).expect("the first life's segment");
        let mid = old.next();
        rig.disk.hold_barriers(Some(match io_mode {
            SegmentIoMode::Buffered => segment_named::<0>,
            SegmentIoMode::Direct => segment_named::<1>,
        }));
        assert_eq!(old.0, u32::from(io_mode == SegmentIoMode::Direct), "VACUOUS: the hold's file");
        rig.boot();
        rig.until("past the directories", |rig| rig.directory_syncs >= BOOT_DIRECTORIES);
        rig.connect();
        assert_eq!(rig.write_landed(MID), mid);
        rig.until("a next segment", |rig| rig.segment(mid.next()).is_some());
        rig.kill(&[old, mid]);
        rig.boot_under_cuts(&[OLD, MID])
    });
}

/// Once the boot's barriers have returned, a life's first frame swears to what
/// the boot read: the next boot syncs that life's own segment and no older one.
#[test]
fn a_life_behind_its_boots_barriers_attests_what_the_boot_read() {
    for io_mode in [SegmentIoMode::Buffered, SegmentIoMode::Direct] {
        let mut rig = one_segment_left(io_mode);
        rig.boot();
        rig.connect();
        rig.settle();
        assert_eq!(rig.info_number("boot_run_segments"), 1, "VACUOUS: the kill left none");
        rig.until_boot_durable();
        rig.disk.hold_barriers(Some(any_segment));
        let own = rig.write_landed(MID);
        rig.until("a next segment", |rig| rig.segment(own.next()).is_some());
        rig.kill(&[own]);
        rig.boot();
        assert_eq!(rig.info_number("boot_run_segments"), 1, "{io_mode:?}: read and synced again");
    }
}

/// A rotation's seal still out at the kill leaves two segments: both are
/// durable before an acknowledgment over them, and not the newest alone.
#[test]
fn both_segments_of_an_unfolded_seal_are_durable_before_an_acknowledgment() {
    judged("two segments", |io_mode| {
        let (rig, _) = two_segments_left(io_mode);
        let old = rig.everysec_written();
        rig.boot_under_cuts(&old)
    });
}

/// A second life killed before its boot's barriers returned adds its own
/// segment: the third waits for an entry, and the acknowledgment for it.
#[test]
fn a_third_unattested_segment_is_durable_before_an_acknowledgment() {
    judged("three segments", |io_mode| {
        let (mut rig, [sealed, last]) = two_segments_left(io_mode);
        rig.disk.hold_barriers(Some(any_segment));
        rig.boot();
        rig.connect();
        let third = rig.write_landed(LATE);
        rig.until("a next segment", |rig| rig.segment(third.next()).is_some());
        rig.kill(&[sealed, last, third]);
        let old = rig.everysec_written();
        rig.life_under_cuts(&old);
        assert_eq!(rig.info_number("boot_run_segments"), 3);
        rig.end_of_cuts()
    });
}

/// A life that resumed in an empty segment stamps the end of what it read,
/// and not that segment's start: a cut that takes its first frame and keeps
/// its second took nothing a barrier covered, so the next boot opens.
#[test]
fn a_cut_of_a_lifes_first_frame_is_no_refusal() {
    judged("the first frame gone", |io_mode| {
        let mut rig = settled(io_mode);
        rig.kill(&[]);
        rig.boot();
        rig.connect();
        rig.settle();
        rig.until("past the boot's barriers", |rig| rig.directory_syncs > BOOT_DIRECTORIES);
        for _ in 0..STEPS_AFTER {
            rig.step();
        }
        rig.disk.hold_barriers(Some(any_segment));
        let resumed = rig.write_landed(MID);
        assert_eq!(rig.write_landed(LATE), resumed, "VACUOUS: two segments");
        assert_ne!(rig.landed_in(WARM), Some(resumed), "VACUOUS: no empty segment resumed in");
        rig.cuts = Some(Cuts { pair: Some((MID, LATE)), ..Cuts::default() });
        rig.step();
        let cuts = rig.cuts.take().expect("cuts armed above");
        assert!(cuts.holes > 0, "VACUOUS: no cut kept the second frame and not the first");
        cuts
    });
}
