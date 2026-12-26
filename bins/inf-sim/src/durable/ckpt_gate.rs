//! The checkpoint's publication gate against the writes its image holds.
//!
//! A fuzzy checkpoint is one recovery unit with the log from its begin
//! marker (ADR-0221 D1): an image taken over a live store is exact only
//! once the log's records are applied over it, through the last one whose
//! effect the walk could see. A swap that names the image while those
//! records are not durable leaves, after a power cut, an image no log
//! prefix explains.
//!
//! One connection runs a storm while a checkpoint streams; the power is cut
//! at the step that reads the swap committed, before the next log barrier.
//! The string leg (here) runs `RENAME K J`, `SET J; DEL K` and
//! `SET A; SET B` over keys all over the walk; its model is the client's
//! history, one entry a log record in log order, so the state at a resume
//! point is a fold that shares nothing with the walk, the swap or recovery.
//! Its oracles read the whole namespace, never a key alone: a key may
//! legally be at any value some prefix gave it.
//!
//! - **resume point** (`differ`): the recovered state is the model at the
//!   surviving log's end.
//! - **broken prefix** (`broken`): nor is it the model at any longer prefix.
//! - **loss** (`vanished`): a value some key holds at every one of those
//!   prefixes is held by no key.
//!
//! [`sidecar`] reads an index against its table, [`tiered`] a blob's
//! reference against its extent: both emitted after the images they must
//! agree with. [`oversized`] is no checkpoint's: it asks what a tiered write
//! above an empty staging ring answers. [`space`] runs a checkpoint on a cell
//! whose log cannot make its next segment. [`raised`] boots a directory at a
//! larger segment than it was written with.
//!
//! Engagement: the walk captured a record the log had not made durable when
//! its footer was pushed, the slice that also asks for the log's sync. It is
//! read ahead of that sync and of the gate, so a gate that waits stays
//! engaged; a sweep no seed engages is `VACUOUS`.
//!
//! The footer asks for its own sync, which lands within the swap's other
//! barriers on a device that holds none: a leg's `held` row keeps it past
//! them. The canary is the gate that waits for the begin marker alone,
//! `inf_canary_ckpt_begin_gate`, red on the held rows; beside
//! `inf_canary_ckpt_footer_owes_no_sync` it is red on every row. The control
//! cuts once the log covers the commit, where the tail completes the image
//! under any gate.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock, Nanos, VirtualClock};
use inf_log::ckpt::{IckReaderConfig, ick_file_name, read_ick_hybrid};
use inf_log::{ReaderConfig, RecordView, SegmentReader, scan_log_dir};
use inf_server::SimDisk;
use inf_store::{CheckpointImage, NsId};

use crate::unit::read_unit;

use super::{
    DurableScenario, MiniClient, Node, SegmentIoMode, TraceObserver, boot, build_disk,
    m2_stall_config,
};

mod forgetful;
mod holds;
mod listed;
mod oversized;
mod raised;
mod sidecar;
mod space;
mod tiered;
mod waits;

/// Keys loaded and made durable before the checkpoint begins.
const KEYS: usize = 400;
/// Keys one preloading `MSET` carries.
const MSET_KEYS: usize = 20;
/// A value's bytes, its identity first.
const VALUE_BYTES: usize = 120;
/// Scheduler steps a wait may take before the run is stalled.
const STEPS_MAX: u32 = 60_000;
/// The storm's think time between two sends, at most.
const THINK_NS: u64 = 6_000_000;
/// The checkpoint the storm runs through: the base's successor.
const WATCHED_CKPT: u64 = 2;
/// Past the everysec window: what was acked this long ago is synced.
const SETTLED: Nanos = Nanos(2_500_000_000);
/// How long the log's held barriers outlast the hand-off: longer than the
/// swap's own barriers take, and an end, so a gate that waits for the log is
/// not a stall.
const HOLD_PAST_HANDOFF: Nanos = Nanos(500_000_000);
/// Segments a run's storm does not fill, so the swap truncates none of the
/// storm's records and the log is read whole before and after the cut.
const SEGMENT_BYTES: u32 = 16 << 20;
/// The seeds a red row sweeps, and a control.
const SEEDS: u64 = 64;
const CONTROL_SEEDS: u64 = 4;

type State = BTreeMap<Vec<u8>, Vec<u8>>;
type Argv = Vec<Vec<u8>>;

/// One log record: the key it names and the value it leaves there.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Record {
    key: Vec<u8>,
    value: Option<Vec<u8>>,
}

/// When the power goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    /// The first step that reads the swap committed.
    AtCommit,
    /// Once the durable log covers every record written by the commit: the
    /// control.
    OnceCovered,
}

/// Where a device begins to hold the log's barriers: it keeps them in its
/// queue while the checkpoint's own, issued later on other files, complete.
/// The hold ends [`HOLD_PAST_HANDOFF`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    /// At a seeded point of the walk.
    Walk,
    /// Where the footer is pushed: its own sync, and none before it.
    Footer,
}

/// One run's shape.
#[derive(Clone, Copy, Debug)]
struct Shape {
    seed: u64,
    class: &'static [u8],
    cut: Cut,
    /// The image's paced rate, bytes a virtual second.
    pace: u32,
    section_bytes: u32,
    /// The log's segments, and with them the ring the harness rule derives.
    segment_bytes: u32,
    /// The segments' mode; `None` keeps the seed's.
    io_mode: Option<SegmentIoMode>,
    /// Commands the one connection keeps unanswered.
    pipeline: usize,
    /// The log's barriers held, from where; `None` holds none.
    hold: Option<Hold>,
    /// What the leg's scenario takes over the shape's.
    tune: fn(DurableScenario) -> DurableScenario,
}

impl Shape {
    /// A walk of about one to two seconds, so an everysec tick falls inside
    /// it, over a log no device holds.
    fn everysec(seed: u64) -> Shape {
        Shape {
            seed,
            class: b"everysec",
            cut: Cut::AtCommit,
            pace: 40_000 + u32::try_from(seed % 5).expect("small") * 10_000,
            section_bytes: 4096,
            segment_bytes: SEGMENT_BYTES,
            io_mode: None,
            pipeline: 1,
            hold: None,
            tune: |scenario| scenario,
        }
    }

    /// `always` with its log barriers held: every write past the hold is in
    /// the store and in no durable frame, its ack owed.
    fn always_held(seed: u64) -> Shape {
        let hold = Some(Hold::Walk);
        Shape { class: b"always", pipeline: 64, hold, ..Shape::everysec(seed) }
    }

    /// The shape over a device that holds the footer's own sync past the
    /// hand-off: it outlasts the swap's barriers, so only a gate that waits
    /// for it names nothing the log does not hold.
    fn held(self) -> Shape {
        Shape { hold: Some(Hold::Footer), ..self }
    }

    fn scenario(&self) -> DurableScenario {
        let durable = DurableScenario::m2_durable(self.seed);
        (self.tune)(DurableScenario {
            cells: 1,
            segment_bytes: self.segment_bytes,
            io_mode: self.io_mode.unwrap_or(durable.io_mode),
            // Checkpoints by command alone.
            ckpt_interval_bytes: 0,
            ckpt_stream_bytes_per_sec: Some(self.pace),
            ckpt_section_bytes: Some(self.section_bytes),
            ckpt_section_bound: None,
            stall: Some(m2_stall_config()),
            ..durable
        })
    }
}

/// The storm one leg drives through the watched checkpoint.
trait Load {
    /// The next command.
    fn next(&mut self, life: &Life) -> Argv;

    /// What the finished image holds that the log below `durable_lsn` does
    /// not explain.
    fn captured(&self, life: &Life, log: &Log, durable_lsn: u64) -> usize;
}

/// A key whose recovered value is not the model's.
#[derive(Debug)]
struct Differ {
    key: Vec<u8>,
    want: Option<Vec<u8>>,
    got: Option<Vec<u8>>,
}

/// What one run read.
#[derive(Debug, Default)]
struct Run {
    /// [`Load::captured`] against the log at the footer's push: the
    /// engagement.
    captured_at_handoff: usize,
    /// The same when the swap read committed.
    captured_at_commit: usize,
    /// Records of the surviving log, of the durable log at the cut and of
    /// the written log at the cut.
    resume: usize,
    durable: usize,
    written: usize,
    /// Keys whose recovered value is not the model's at the resume point.
    differ: Vec<Differ>,
    /// The recovered state is no prefix of the history at all: not the
    /// resume point's, nor any longer one's.
    broken: bool,
    /// Values some key holds at every prefix from the resume point on, and
    /// no key holds after recovery: lost whatever prefix is claimed.
    vanished: Vec<Vec<u8>>,
    /// The leg's own failed clauses.
    failed: Vec<String>,
    /// Effects the canary staged past the watched walk's footer: its
    /// engagement.
    #[cfg(inf_canary_stage_past_footer)]
    past_footer: u64,
}

impl Run {
    fn red(&self) -> bool {
        !self.differ.is_empty() || !self.failed.is_empty()
    }

    fn line(&self, shape: &Shape) -> String {
        let show = |v: &Option<Vec<u8>>| v.as_ref().map_or("absent".into(), |v| label(v));
        let mut first: Vec<String> = self
            .differ
            .iter()
            .take(4)
            .map(|d| format!("{} want {} got {}", label(&d.key), show(&d.want), show(&d.got)))
            .collect();
        first.extend(self.failed.iter().take(4).cloned());
        format!(
            "seed {:#x} {}: captured past durable {} at the footer, {} at the commit; records \
             written {} durable {} resume {}; {} keys differ{}, {} values vanished ({}): {}",
            shape.seed,
            label(shape.class),
            self.captured_at_handoff,
            self.captured_at_commit,
            self.written,
            self.durable,
            self.resume,
            self.differ.len(),
            if self.broken { " from every prefix" } else { "" },
            self.vanished.len(),
            self.vanished.iter().take(4).map(|v| label(v)).collect::<Vec<_>>().join(" "),
            first.join("; "),
        )
    }
}

/// A sweep's verdict over `run` at each of `seeds`: every failing seed's
/// line, then the engagement.
fn sweep(seeds: u64, shape: impl Fn(u64) -> Shape, run: impl Fn(&Shape) -> Run) {
    let (mut red, mut engaged, mut past) = (Vec::new(), 0u64, 0u64);
    let (mut broken, mut vanished) = (0u64, 0u64);
    #[cfg(inf_canary_stage_past_footer)]
    let mut held = 0u64;
    for seed in 0..seeds {
        let shape = shape(seed);
        let run = run(&shape);
        engaged += u64::from(run.captured_at_handoff > 0);
        past += u64::from(run.captured_at_commit > 0);
        #[cfg(inf_canary_stage_past_footer)]
        {
            held += run.past_footer;
        }
        broken += u64::from(run.broken);
        vanished += u64::from(!run.vanished.is_empty());
        if run.red() {
            red.push(run.line(&shape));
        }
    }
    eprintln!(
        "{} of {seeds} seeds red ({broken} broken prefixes, {vanished} with a value lost); the \
         walk's end was past the durable log in {engaged} at the footer and in {past} at the \
         swap's commit",
        red.len(),
    );
    #[cfg(inf_canary_stage_past_footer)]
    assert!(held > 0, "VACUOUS stage-past-footer: no seed held an effect past a footer");
    assert!(red.is_empty(), "{}", red.join("\n"));
    assert!(
        engaged > 0,
        "VACUOUS walk-covered: no seed's image held a record past the durable log when its \
         footer was pushed"
    );
}

/// A value of `bytes`, its identity first.
fn padded(tag: &str, n: usize, bytes: usize) -> Vec<u8> {
    let mut value = format!("{tag}{n}").into_bytes();
    value.resize(bytes, b'.');
    value
}

/// A key or value's identity: the bytes before its padding.
fn label(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == b'.').unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// The model after the first `records` records of `history`.
fn state_at(history: &[Record], records: usize) -> State {
    let mut state = State::new();
    for record in &history[..records] {
        match &record.value {
            Some(value) => state.insert(record.key.clone(), value.clone()),
            None => state.remove(&record.key),
        };
    }
    state
}

/// Where the run's log is read: cell 0's, and the preload's records as read
/// before the base checkpoint, whose swap may truncate them.
struct Log {
    shard: PathBuf,
    ns: NsId,
    preload: Vec<(u64, Record)>,
}

impl Log {
    fn new(disk: &SimDisk, ns: NsId) -> Log {
        let shard = PathBuf::from("node").join("shard-0");
        let preload = log_records(disk, &shard, ns);
        Log { shard, ns, preload }
    }

    /// The namespace's records in log order, each with the LSN it sits at,
    /// up to the first frame that does not validate.
    fn read(&self, disk: &SimDisk) -> Vec<(u64, Record)> {
        let after = self.preload.last().map_or(0, |(lsn, _)| *lsn);
        let tail = log_records(disk, &self.shard, self.ns);
        let tail = tail.into_iter().filter(|(lsn, _)| *lsn > after);
        self.preload.iter().cloned().chain(tail).collect()
    }

    /// Where the watched checkpoint's finished image is named.
    fn watched(&self) -> PathBuf {
        self.shard.join("ckpt").join(ick_file_name(WATCHED_CKPT))
    }
}

/// What a blob's record stands for in a model that reads no extent.
const EXTENT: &[u8] = b"extent";

/// The namespace's records the log directory holds now. A document's value
/// is its canonical bytes, a blob's [`EXTENT`].
fn log_records(disk: &SimDisk, shard: &Path, ns: NsId) -> Vec<(u64, Record)> {
    let log_dir = shard.join("log");
    let scan = scan_log_dir(disk, &log_dir).expect("log dir");
    let mut out = Vec::new();
    for &segment in scan.segments() {
        let mut reader =
            SegmentReader::open(disk, &log_dir, segment, ReaderConfig::default()).expect("segment");
        while let Ok(Some(frame)) = reader.next_frame() {
            for record in frame.records() {
                let (lsn, record) = record.expect("a validated frame's record");
                let Some((of, record)) = mutation(&record) else { continue };
                if of == ns {
                    out.push((lsn.to_u64(), record));
                }
            }
        }
    }
    out
}

/// The namespace and the key `record` names and the value it leaves there;
/// `None` for a record that mutates no key.
fn mutation(record: &RecordView<'_>) -> Option<(NsId, Record)> {
    let (ns, key, value) = match *record {
        RecordView::StringPostImage { ns, key, value } => (ns, key, Some(value)),
        RecordView::StringExtentRef { ns, key, .. } => (ns, key, Some(EXTENT)),
        RecordView::DocFull { ns, key, idoc, .. } => (ns, key, Some(idoc)),
        RecordView::Delete { ns, key } => (ns, key, None),
        RecordView::DocDelta { .. } => panic!("the storm sets whole documents"),
        RecordView::ExpireAt { .. }
        | RecordView::NsOp { .. }
        | RecordView::CkptBegin { .. }
        | RecordView::ColdDisplace { .. } => return None,
    };
    Some((ns, Record { key: key.to_vec(), value: value.map(<[u8]>::to_vec) }))
}

/// The images `path` holds of the namespace; its other sections are the
/// legs' own to read.
fn image(disk: &SimDisk, path: &Path, ns: NsId) -> State {
    let mut state = State::new();
    read_ick_hybrid(
        disk,
        path,
        IckReaderConfig::default(),
        |record| {
            if let Some((of, Record { key, value: Some(value) })) = mutation(&record)
                && of == ns
            {
                state.insert(key, value);
            }
            Ok::<(), String>(())
        },
        |_| Ok(()),
        |_| Ok(()),
        |_| Ok(()),
        |_| Ok(()),
    )
    .expect("a finished image reads");
    state
}

/// Keys `image` holds in a state no prefix of `history` from `begin` records
/// through `durable` had: only a record past `durable` explains them, so
/// the walk captured it. A walk may hold any key at any state it had from
/// the begin marker on, so one such key is proof and 0 is not its absence
/// key by key; the whole-state oracle judges that.
fn captured_past(history: &[Record], begin: usize, durable: usize, image: &State) -> usize {
    let from = state_at(history, begin);
    let mut admitted: BTreeMap<&[u8], Vec<Option<&[u8]>>> = BTreeMap::new();
    for (key, value) in &from {
        admitted.entry(key).or_default().push(Some(value));
    }
    for record in &history[begin..durable.max(begin)] {
        let states = admitted.entry(&record.key).or_default();
        if states.is_empty() {
            states.push(None);
        }
        states.push(record.value.as_deref());
    }
    let absent = [None];
    let keys: BTreeSet<&[u8]> =
        image.keys().map(Vec::as_slice).chain(admitted.keys().copied()).collect();
    keys.into_iter()
        .filter(|key| {
            let held = image.get(*key).map(Vec::as_slice);
            let states = admitted.get(key).map_or(absent.as_slice(), Vec::as_slice);
            !states.contains(&held)
        })
        .count()
}

/// One cell's life under the scheduler.
struct Life {
    node: Node,
    rng: SplitMix64,
    clock: Rc<VirtualClock>,
    disk: SimDisk,
    step_ns_max: u64,
    /// The cell the leg reads: the node's last.
    watched: usize,
}

impl Life {
    /// A booted, recovered node over `disk`.
    fn boot(
        shape: &Shape,
        disk: SimDisk,
        clock: Rc<VirtualClock>,
        rng: SplitMix64,
        observer: &TraceObserver,
    ) -> Life {
        let scenario = shape.scenario();
        let node = boot(&scenario, PathBuf::from("node"), &disk, &clock, observer).expect("boot");
        let step_ns_max = scenario.step_ns_max;
        let watched = usize::from(scenario.cells - 1);
        let mut life = Life { node, rng, clock, disk, step_ns_max, watched };
        life.until("recovery", |life| life.node.ready());
        life
    }

    /// The node's first boot, on a fresh disk.
    fn first(shape: &Shape, observer: &TraceObserver) -> Life {
        let clock = Rc::new(VirtualClock::new(Nanos(1)));
        let disk = build_disk(shape.seed, shape.scenario().stall.as_ref());
        Life::boot(shape, disk, clock, SplitMix64::new(shape.seed ^ 0x9A7E_0001), observer)
    }

    /// The power cut, and the node booted from what survived it.
    fn cut_and_reboot(self, shape: &Shape, observer: &TraceObserver, salt: u64) -> Life {
        // Every staged frame has a segment (ADR-0221 D3): no rotation makes
        // its own next segment, and none waits for one.
        let stats = self.stats();
        assert_eq!(
            (stats.segment_inline_preallocs, stats.frame_waits_space),
            (0, 0),
            "FRAME WITHOUT A SEGMENT: inline preallocs, frames that waited for space"
        );
        let Life { node, rng, clock, disk, .. } = self;
        drop(node); // the process dies: in-flight state vanishes
        disk.hold_barriers(None);
        observer.power_cut(&disk, clock.now(), shape.seed ^ salt);
        Life::boot(shape, disk, clock, rng, observer)
    }

    fn step(&mut self) {
        self.node.step(&mut self.rng, &self.clock, &self.disk, self.step_ns_max).expect("step");
    }

    fn until(&mut self, what: &str, done: impl Fn(&Life) -> bool) {
        for _ in 0..STEPS_MAX {
            if done(self) {
                return;
            }
            self.step();
        }
        panic!("stalled: {what}");
    }

    fn run_for(&mut self, span: Nanos) {
        let until = self.clock.now().saturating_add(span);
        self.until("the clock", |life| life.clock.now() >= until);
    }

    fn call(&mut self, client: &mut MiniClient, argv: &[&[u8]]) -> Vec<u8> {
        let Life { node, rng, clock, disk, step_ns_max, .. } = self;
        let reply = client.call(node, rng, clock, disk, *step_ns_max, argv).expect("call");
        reply.unwrap_or_else(|| panic!("stalled: {argv:?}"))
    }

    fn ok(&mut self, client: &mut MiniClient, argv: &[&[u8]]) {
        assert_eq!(self.call(client, argv), b"+OK\r\n", "{argv:?}");
    }

    /// A connection on the namespace `gate`.
    fn client(&mut self) -> MiniClient {
        let mut client = MiniClient::connect(&mut self.node, 0);
        self.ok(&mut client, &[b"INF.NS", b"USE", b"gate"]);
        client
    }

    fn ns(&self) -> NsId {
        let ks = self.node.plane(0).keyspace();
        ks.ns_iter().find(|spec| spec.name == b"gate").expect("the namespace").id
    }

    /// The preload settled and read, the base checkpoint published and
    /// settled to a seeded phase of the everysec tick.
    fn base_checkpoint(&mut self, client: &mut MiniClient) -> Log {
        self.run_for(SETTLED);
        let log = Log::new(&self.disk, self.ns());
        self.ok(client, &[b"INF.CKPT"]);
        self.until("the base checkpoint", |life| life.stats().manifests_published == 1);
        let phase = Nanos(self.rng.next_below(1_000_000_000));
        self.run_for(SETTLED.saturating_add(phase));
        log
    }

    fn stats(&self) -> inf_server::DurableStats {
        self.node.plane(self.watched).durable_stats().expect("the cell's durable plane")
    }

    fn footers(&self) -> u64 {
        super::commit::footers(&self.stats())
    }

    fn state(&self, ns: NsId) -> State {
        let ks = self.node.plane(0).keyspace();
        let mut state = State::new();
        let Some(store) = ks.ns_store(ns) else { return state };
        let mut cursor = 0;
        loop {
            cursor =
                store.digest_checkpoint_images(cursor, 128, self.clock.now(), |key, image, _| {
                    let value = match image {
                        CheckpointImage::String(value) => value,
                        CheckpointImage::JsonDoc { idoc, .. } => idoc,
                    };
                    state.insert(key.to_vec(), value.to_vec());
                });
            if cursor == 0 {
                return state;
            }
        }
    }
}

/// The client's side: what it sent, as the records its commands log.
struct Storm {
    history: Vec<Record>,
    /// History lengths at the end of each command: the prefixes a frame's
    /// end may leave.
    ends: Vec<usize>,
    live: State,
    rng: SplitMix64,
    /// The second command of a two-command shape, sent once the first is
    /// answered.
    then: Option<(Argv, Record)>,
    /// History records below the watched checkpoint's begin marker.
    begin: usize,
}

impl Storm {
    fn fresh(&mut self, tag: &str) -> Vec<u8> {
        let mut value = format!("{tag}{}", self.history.len()).into_bytes();
        value.resize(VALUE_BYTES, b'.');
        value
    }

    fn pick(&mut self) -> Vec<u8> {
        let at = self.rng.next_below(self.live.len() as u64) as usize;
        self.live.keys().nth(at).expect("a live key").clone()
    }

    fn log(&mut self, record: Record) {
        match &record.value {
            Some(value) => self.live.insert(record.key.clone(), value.clone()),
            None => self.live.remove(&record.key),
        };
        self.history.push(record);
    }

    /// The next command, its records entered in the history as it is sent:
    /// one connection's commands execute, and log, in the order sent.
    fn draw(&mut self) -> Argv {
        if let Some((argv, record)) = self.then.take() {
            self.log(record);
            return argv;
        }
        let set = |key: &[u8], value: &[u8]| vec![b"SET".to_vec(), key.to_vec(), value.to_vec()];
        match self.rng.next_below(3) {
            0 => {
                let from = self.pick();
                let to = format!("j:{}", self.history.len()).into_bytes();
                let value = self.live[&from].clone();
                self.log(Record { key: from.clone(), value: None });
                self.log(Record { key: to.clone(), value: Some(value) });
                vec![b"RENAME".to_vec(), from, to]
            }
            1 => {
                let from = self.pick();
                let to = format!("j:{}", self.history.len()).into_bytes();
                let value = self.live[&from].clone();
                self.then =
                    Some((vec![b"DEL".to_vec(), from.clone()], Record { key: from, value: None }));
                let argv = set(&to, &value);
                self.log(Record { key: to, value: Some(value) });
                argv
            }
            _ => {
                let (a, b) = (self.pick(), self.pick());
                let (first, second) = (self.fresh("a"), self.fresh("b"));
                self.then = Some((set(&b, &second), Record { key: b, value: Some(second) }));
                let argv = set(&a, &first);
                self.log(Record { key: a, value: Some(first) });
                argv
            }
        }
    }
}

impl Load for Storm {
    fn next(&mut self, _life: &Life) -> Argv {
        let argv = self.draw();
        self.ends.push(self.history.len());
        argv
    }

    fn captured(&self, life: &Life, log: &Log, durable_lsn: u64) -> usize {
        let durable = below(&log.read(&life.disk), durable_lsn);
        let image = image(&life.disk, &log.watched(), log.ns);
        captured_past(&self.history, self.begin, durable, &image)
    }
}

fn is_log(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "ilog")
}

/// The records of `log` whose LSN is below `lsn`.
fn below(log: &[(u64, Record)], lsn: u64) -> usize {
    log.partition_point(|(at, _)| *at < lsn)
}

/// The string leg's node: the namespace created, its keys loaded and the
/// base checkpoint published, all of it durable.
fn loaded(shape: &Shape, observer: &TraceObserver) -> (Life, MiniClient, Storm, Log) {
    let mut life = Life::first(shape, observer);
    let mut setup = MiniClient::connect(&mut life.node, 0);
    let create: &[&[u8]] =
        &[b"INF.NS", b"CREATE", b"gate", b"MODE", b"durable", b"FSYNC", shape.class];
    life.ok(&mut setup, create);
    let mut client = life.client();
    let mut storm = Storm {
        history: Vec::new(),
        ends: vec![0],
        live: State::new(),
        rng: SplitMix64::new(shape.seed ^ 0x9A7E_0002),
        then: None,
        begin: 0,
    };
    for at in (0..KEYS).step_by(MSET_KEYS) {
        let mut argv: Argv = vec![b"MSET".to_vec()];
        for n in at..(at + MSET_KEYS).min(KEYS) {
            let (key, value) = (format!("k:{n}").into_bytes(), storm.fresh("v"));
            argv.extend([key.clone(), value.clone()]);
            storm.log(Record { key, value: Some(value) });
        }
        storm.ends.push(storm.history.len());
        let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        life.ok(&mut client, &argv);
    }
    let log = life.base_checkpoint(&mut client);
    storm.begin = storm.history.len();
    (life, client, storm, log)
}

/// The storm through the watched checkpoint, to the step that reads its
/// swap committed: what its image captured past the durable log, at the
/// hand-off and at the commit.
fn through_checkpoint(
    shape: &Shape,
    life: &mut Life,
    client: &mut MiniClient,
    load: &mut impl Load,
    log: &Log,
) -> (usize, usize) {
    life.ok(client, &[b"INF.CKPT"]);
    // The begin marker is staged: every record of the storm is above it.
    life.until("the walk", |life| life.stats().ckpt_in_progress == 1);
    let mut draws = SplitMix64::new(shape.seed ^ 0x9A7E_0004);
    let hold_in = Nanos(200_000_000 + draws.next_below(300_000_000));
    let hold_at = life.clock.now().saturating_add(hold_in);
    let (mut unanswered, mut next_at) = (0usize, life.clock.now());
    let (mut at_handoff, mut lift_at) = (None, None);
    let (footers, mut at_footer) = (life.footers(), None);
    for _ in 0..STEPS_MAX {
        let now = life.clock.now();
        let begun = match shape.hold {
            None => false,
            Some(Hold::Walk) => now >= hold_at,
            Some(Hold::Footer) => at_footer.is_some(),
        };
        let held = begun && lift_at.is_none_or(|lift| now < lift);
        life.disk.hold_barriers(held.then_some(is_log as fn(&Path) -> bool));
        if unanswered < shape.pipeline && now >= next_at {
            let argv = load.next(life);
            let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
            client.send(&mut life.node, &argv);
            unanswered += 1;
            next_at = now.saturating_add(Nanos(draws.next_below(THINK_NS)));
        }
        life.step();
        while let Some(reply) = client.recv(&mut life.node) {
            assert!(!reply.starts_with(b"-"), "a storm command answered {reply:?}");
            unanswered -= 1;
        }
        // The slice that pushed the footer asked for the log's sync, which
        // lands in no step before the next.
        if at_footer.is_none() && life.footers() > footers {
            at_footer = Some(life.stats().last_durable_lsn);
        }
        // The first step that reads the finished image's name is the
        // hand-off to the swap: the image is whole, and read against the log
        // as it stood at the footer.
        if at_handoff.is_none() && life.disk.contents(&log.watched()).is_some() {
            let at_footer = at_footer.expect("the footer's push was read");
            at_handoff = Some(load.captured(life, log, at_footer));
            lift_at = Some(life.clock.now().saturating_add(HOLD_PAST_HANDOFF));
        }
        if life.stats().manifests_published == WATCHED_CKPT {
            let at_handoff = at_handoff.expect("the hand-off was read");
            let stats = life.stats();
            if cfg!(not(any(inf_canary_ckpt_begin_gate, inf_canary_ckpt_end_at_images)))
                && shape.hold.is_some()
                && at_handoff > 0
            {
                // The held sync outlasts the name's barrier, and the base's
                // end was durable at its own footer: one swap was held.
                assert_eq!(stats.ckpt_gate_waits, 1, "seed {:#x}: the held swap", shape.seed);
                assert!(stats.ckpt_gate_wait_ns_max > 0, "VACUOUS gate-wait: no wait was timed");
                assert_eq!(stats.ckpt_gate_wait_ns_sum, stats.ckpt_gate_wait_ns_max);
                assert!(stats.ckpt_end_sync_ns_sum > 0, "VACUOUS end-sync: none was timed");
            }
            return (at_handoff, load.captured(life, log, life.stats().last_durable_lsn));
        }
    }
    panic!("stalled: the swap never committed");
}

/// The gate's counters (ADR-0221 D6), by their INFO names.
fn gate_counters(stats: &inf_server::DurableStats) -> [(&'static str, u64); 8] {
    [
        ("ckpt_end_syncs", stats.ckpt_end_syncs),
        ("ckpt_end_sync_ns_sum", stats.ckpt_end_sync_ns_sum),
        ("ckpt_gate_waits", stats.ckpt_gate_waits),
        ("ckpt_gate_wait_ns_max", stats.ckpt_gate_wait_ns_max),
        ("ckpt_gate_wait_ns_sum", stats.ckpt_gate_wait_ns_sum),
        ("ckpt_begins_unplaced", stats.ckpt_begins_unplaced),
        ("ckpt_marker_reuses", stats.ckpt_marker_reuses),
        ("manifest_abandoned", stats.manifest_abandoned),
    ]
}

/// What INFO, asked between the two reads of the counters, told of each lies
/// between them, and of `counted` is above zero.
fn assert_told(
    info: &[u8],
    before: &inf_server::DurableStats,
    after: &inf_server::DurableStats,
    counted: &[&str],
) {
    let info = String::from_utf8_lossy(info);
    for ((name, least), (_, most)) in gate_counters(before).into_iter().zip(gate_counters(after)) {
        let mut told = info.lines().filter_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
        let told: u64 = told.next().and_then(|told| told.parse().ok()).expect(name);
        assert!((least..=most).contains(&told), "{name}: {told}, not {least} to {most}");
        assert!(told > 0 || !counted.contains(&name), "VACUOUS {name}: nothing counted");
    }
}

/// Runs `load` through the watched checkpoint, the cut and the reboot.
/// Answers the rebooted node, the records written by the cut, and the run
/// as far as the log's own reads go.
fn through_cut(
    shape: &Shape,
    observer: &TraceObserver,
    mut life: Life,
    client: &mut MiniClient,
    load: &mut impl Load,
    log: &Log,
) -> (Life, Vec<Record>, Run) {
    let (captured_at_handoff, captured_at_commit) =
        through_checkpoint(shape, &mut life, client, load, log);
    if shape.cut == Cut::OnceCovered {
        life.disk.hold_barriers(None);
        let last = log.read(&life.disk).last().map_or(0, |(lsn, _)| *lsn);
        life.until("the log's cover", |life| life.stats().last_durable_lsn > last);
    }
    let written = log.read(&life.disk);
    let durable = below(&written, life.stats().last_durable_lsn);
    #[cfg(inf_canary_stage_past_footer)]
    let past_footer = life.stats().effects_past_footer;
    let life = life.cut_and_reboot(shape, observer, 0x9A7E_0003);
    let survived = log.read(&life.disk);
    assert!(survived.len() >= durable, "the device kept the durable log");
    assert_eq!(survived.as_slice(), &written[..survived.len()], "the cut leaves a log prefix");
    let named = read_unit(&life.disk, &log.shard).expect("MANIFEST").expect("a MANIFEST");
    assert_eq!(named.image, Some(WATCHED_CKPT), "the swap's commit is durable");
    let run = Run {
        captured_at_handoff,
        captured_at_commit,
        resume: survived.len(),
        durable,
        written: written.len(),
        #[cfg(inf_canary_stage_past_footer)]
        past_footer,
        ..Run::default()
    };
    (life, written.into_iter().map(|(_, record)| record).collect(), run)
}

/// The string leg: the recovered state against the client's history.
fn run(shape: &Shape) -> Run {
    let observer = TraceObserver::default();
    let (life, mut client, mut storm, log) = loaded(shape, &observer);
    let (life, written, run) = through_cut(shape, &observer, life, &mut client, &mut storm, &log);
    assert_eq!(
        written.as_slice(),
        &storm.history[..written.len()],
        "the log holds the client's history, record for record"
    );
    Run { ..judge(run, &storm.history, &storm.ends, &life.state(log.ns)) }
}

/// The recovered state against the model at the resume point, and at every
/// longer prefix a command's end leaves.
fn judge(run: Run, history: &[Record], ends: &[usize], got: &State) -> Run {
    assert!(ends.contains(&run.resume), "a command's records share a frame: none is torn");
    let want = state_at(history, run.resume);
    let keys: BTreeSet<&Vec<u8>> = want.keys().chain(got.keys()).collect();
    let differ: Vec<_> = keys
        .into_iter()
        .filter(|key| want.get(*key) != got.get(*key))
        .map(|key| Differ {
            key: key.clone(),
            want: want.get(key).cloned(),
            got: got.get(key).cloned(),
        })
        .collect();
    let mut kept: BTreeSet<Vec<u8>> = want.values().cloned().collect();
    let mut broken = true;
    for &end in ends.iter().filter(|&&end| end >= run.resume) {
        let state = state_at(history, end);
        broken &= state != *got;
        let held: BTreeSet<&Vec<u8>> = state.values().collect();
        kept.retain(|value| held.contains(value));
    }
    let held: BTreeSet<&Vec<u8>> = got.values().collect();
    let vanished = kept.into_iter().filter(|value| !held.contains(value)).collect();
    Run { differ, broken, vanished, ..run }
}

/// An `everysec` cell, the power cut at the swap's commit: the image and the
/// surviving tail are the log's prefix, whole.
#[test]
fn everysec_an_image_is_named_once_the_durable_log_completes_it() {
    sweep(SEEDS, Shape::everysec, run);
}

/// The same over a device that holds the log's barriers past the hand-off:
/// the footer's sync has not landed when the swap could stage.
#[test]
fn everysec_held_an_image_is_named_once_the_durable_log_completes_it() {
    sweep(SEEDS, |seed| Shape::everysec(seed).held(), run);
}

/// An `always` cell whose device keeps the log's barriers queued while the
/// checkpoint's own four complete: the same, where the keys lost were
/// acknowledged.
#[test]
fn always_an_image_is_named_once_the_durable_log_completes_it() {
    sweep(SEEDS, Shape::always_held, run);
}

/// The control: cut once the log covers the commit, the tail completes the
/// image whatever the gate, and every oracle reads green over engaged seeds.
#[test]
fn an_image_the_durable_log_completes_recovers_its_prefix() {
    let covered = |seed| Shape { cut: Cut::OnceCovered, ..Shape::everysec(seed) };
    sweep(CONTROL_SEEDS, covered, run);
}

/// The oracles' planted states: a moved value gone from both keys is no
/// prefix and a loss; a second write without the first is no prefix; an
/// unacknowledged suffix that landed whole is a prefix, though not the
/// resume point's. The engagement's: an image holding a value no durable
/// record made is counted, one holding any state from the begin on is not.
#[test]
fn the_oracles_read_a_planted_broken_cut() {
    let set = |key: &str, value: &str| Record {
        key: key.as_bytes().to_vec(),
        value: Some(value.as_bytes().to_vec()),
    };
    let del = |key: &str| Record { key: key.as_bytes().to_vec(), value: None };
    let state = |pairs: &[(&str, &str)]| -> State {
        pairs.iter().map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec())).collect()
    };
    let history =
        [set("k", "1"), set("a", "2"), del("k"), set("j", "1"), set("a", "3"), set("b", "4")];
    let ends = [0, 1, 2, 4, 5, 6];
    let at = |got: &State| {
        let run = judge(Run { resume: 2, ..Run::default() }, &history, &ends, got);
        (run.differ.len(), run.broken, run.vanished.len())
    };
    assert_eq!(at(&state(&[("k", "1"), ("a", "2")])), (0, false, 0), "the resume point");
    assert_eq!(at(&state(&[("a", "2")])), (1, true, 1), "RENAME's value on neither key");
    assert_eq!(at(&state(&[("k", "1"), ("a", "2"), ("b", "4")])), (1, true, 0), "b without a");
    assert_eq!(at(&state(&[("j", "1"), ("a", "2")])), (2, false, 0), "a longer prefix");
    let past = |image: &State| captured_past(&history, 1, 2, image);
    assert_eq!(past(&state(&[("k", "1")])), 0, "any state from the begin marker on");
    assert_eq!(past(&state(&[("a", "2")])), 1, "k absent, which no durable record made");
    assert_eq!(past(&state(&[("k", "1"), ("a", "2"), ("j", "1")])), 1, "j, past the durable log");
}
