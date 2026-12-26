//! The cell's root: the table of descriptor to batch, every fact moved
//! between two slices of a build, a batch stated again at the next fix, and
//! the lane driven from a birth to a commit over a real fold and a simulated
//! file, which the open's read folds back to the same fold.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::os::fd::RawFd;
use std::panic::{AssertUnwindSafe, catch_unwind};

use inf_foundation::bounded::CapCensus;
use inf_foundation::time::Nanos;
use inf_foundation::{CellId, FileOffset};
use inf_log::limits::{ROOT_FRAME_BYTES_MAX, ROOT_OWN_FRAME_BYTES};
use inf_log::root::{
    CellImage, FrameRead, NameCounter, ObjectName, RootFileRead, RootOpenRead, RootReadStep,
    RootWants, read_frame,
};
use inf_runtime::{
    ClassSlice, Completion, CompletionResult, CompletionToken, DeviceBudget, DeviceModel, IoClass,
};

use super::*;
use crate::log_bytes;
use crate::root_lane::{
    BatchEdits, Reaped, RootCharge, RootLanding, RootLane, RootRates, RootSeq, RootSlice,
};

const ROOT: RawFd = 40;
const NOW: Nanos = Nanos(5_000);
const NONCE: [u8; 16] = [9; 16];

fn key_hash() -> KeyHashId {
    KeyHashId::from_u64(3)
}

fn at(position: u64) -> Lsn {
    Lsn::from_u64(position)
}

fn image(counter: u32) -> ObjectRef {
    ObjectRef { kind: ObjectKind::Image, name: ObjectName::new(RootEpoch(1), counter) }
}

fn tier(counter: u32) -> ObjectRef {
    ObjectRef { kind: ObjectKind::TierFile, name: ObjectName::new(RootEpoch(1), counter) }
}

fn create(section: u64) -> OwedEdit {
    OwedEdit::Create { section: SectionId(section), namespace: NsId(section as u32), partition: 0 }
}

fn commit(image: ObjectRef, begin: u64) -> RootCommand {
    let covered = CoveredImage::covered_for_tests(image.name.to_u64(), at(begin));
    RootCommand::Commit(RootCommit::new(covered, ImageEnd::at(7), 77, 4_096))
}

/// A cell's facts as a test holds them, each of them movable under a fix.
#[derive(Default)]
struct Facts {
    create_start: Cell<u64>,
    owed: RefCell<Vec<OwedEdit>>,
    sealed: RefCell<BTreeMap<SectionId, Vec<ObjectRef>>>,
    walked: RefCell<Vec<SectionId>>,
    /// Calls of any of the four: a fix makes them, and no slice.
    reads: Cell<u32>,
}

impl Facts {
    fn read(&self) {
        self.reads.set(self.reads.get() + 1);
    }

    fn walk(&self, sections: &[u64]) {
        *self.walked.borrow_mut() = sections.iter().map(|section| SectionId(*section)).collect();
    }
}

impl RootSources for Facts {
    fn create_start(&self) -> Lsn {
        self.read();
        at(self.create_start.get())
    }

    fn owed(&self, index: u32) -> Option<OwedEdit> {
        self.read();
        self.owed.borrow().get(index as usize).copied()
    }

    fn sealed_unnamed(&self, section: SectionId, take: &mut dyn FnMut(ObjectRef)) {
        self.read();
        for object in self.sealed.borrow().get(&section).into_iter().flatten() {
            take(*object);
        }
    }

    fn walked(&self, take: &mut dyn FnMut(SectionId)) {
        self.read();
        for section in self.walked.borrow().iter() {
            take(*section);
        }
    }
}

/// A chain in flight: the bytes its write carries, read at the push.
struct Flight {
    offset: u64,
    bytes: Vec<u8>,
    write: CompletionToken,
    sync: CompletionToken,
}

/// The simulated file: a frame's bytes join it when its chain lands.
#[derive(Default)]
struct Disk {
    file: Vec<u8>,
    flight: Option<Flight>,
}

impl RootPlane for Disk {
    fn push(&mut self, op: IoOp) {
        assert!(self.flight.is_none(), "one chain is in flight");
        match op {
            IoOp::LogWrite { fd, offset, data, token, barrier } => {
                assert_eq!(fd, ROOT);
                let sync = barrier.fsync_token().expect("a frame's write carries its sync");
                let bytes = log_bytes::pushed(&data);
                self.flight = Some(Flight { offset: offset.bytes(), bytes, write: token, sync });
            }
            other => panic!("no frame's chain: {other:?}"),
        }
    }

    fn fail_stop(&mut self, what: &str, detail: &str) -> ! {
        panic!("STOP {what}: {detail}")
    }
}

struct Rig {
    lane: RootLane<RootCommand>,
    fix: CellFix,
    fold: RefCell<RootFold>,
    disk: Disk,
    facts: Facts,
    budget: DeviceBudget,
}

impl Rig {
    /// A cell at its birth: an empty file, an empty fold, epoch 1.
    fn birth() -> Rig {
        let (census, _mark) = CapCensus::new(CellId(0));
        let end = FileOffset::new(0).expect("an offset a driver op carries");
        let slices = [ClassSlice { bytes: 0, ops: 0 }; IoClass::COUNT];
        Rig {
            lane: RootLane::new(ROOT, end, RootEpoch(1), &census).expect("a lane"),
            fix: CellFix::new(),
            fold: RefCell::new(RootFold::new()),
            disk: Disk::default(),
            facts: Facts::default(),
            budget: DeviceBudget::new(DeviceModel::ABSENT, slices, 0, Nanos::ZERO),
        }
    }

    /// Commands `command` as its kind is framed; `walked_live` is a
    /// commit's count, which no descriptor holds.
    fn command(&mut self, command: RootCommand, walked_live: u32) -> RootSeq {
        let framing = command.framing();
        self.framed(command, walked_live, framing)
    }

    fn framed(&mut self, command: RootCommand, walked_live: u32, framing: RootFraming) -> RootSeq {
        let edits = BatchEdits::new(command.edits().unwrap_or(walked_live)).expect("in the row");
        self.lane.command(edits, framing, command).map_err(|untaken| untaken.why).expect("room")
    }

    fn step(&mut self) {
        let Rig { lane, fix, fold, disk, facts, budget } = self;
        let fold: &RefCell<RootFold> = fold;
        let mut charge = RootCharge::new(budget);
        let mut hands = CellHands::new(fold, disk);
        let rates = RootRates { bytes: None, ops: None };
        let mut slice = RootSlice { now: NOW, rates, charge: &mut charge, hands: &mut hands };
        lane.step(&mut slice, &mut fix.over(fold, facts));
    }

    /// Steps until a chain is in flight, and answers the steps.
    fn build(&mut self) -> u32 {
        let mut steps = 0;
        while self.disk.flight.is_none() {
            self.step();
            steps += 1;
            assert!(steps < 200, "the build does not end");
        }
        steps
    }

    /// The chain in flight lands: the file takes its bytes at its offset,
    /// and both tokens end.
    fn land(&mut self) -> Vec<u8> {
        let flight = self.disk.flight.take().expect("a chain in flight");
        assert_eq!(flight.offset, self.disk.file.len() as u64, "a frame is written at the end");
        self.disk.file.extend_from_slice(&flight.bytes);
        let mut hands = CellHands::new(&self.fold, &mut self.disk);
        let written = Completion { token: flight.write, result: CompletionResult::LogWritten };
        assert_eq!(self.lane.reap(&written, NOW, &mut hands), Reaped::Written);
        let synced = Completion { token: flight.sync, result: CompletionResult::Synced };
        let landed = self.lane.reap(&synced, NOW, &mut hands);
        assert!(matches!(landed, Reaped::Landed { .. }), "the chain landed: {landed:?}");
        flight.bytes
    }

    fn run(&mut self) -> Vec<u8> {
        self.build();
        self.land()
    }

    /// A cell past its birth: sections 16 and 17 from 100, each on image 1
    /// from 300, and section 18 from 700, which names no image.
    fn grown() -> Rig {
        let mut rig = Rig::birth();
        let own = RootCommand::Own { epoch: RootEpoch(1), nonce: NONCE, key_hash: key_hash() };
        rig.command(own, 0);
        rig.run();
        *rig.facts.owed.borrow_mut() = vec![create(16), create(17), create(18)];
        rig.facts.create_start.set(100);
        let run = OwedRun { from: 0, edits: 2 };
        rig.command(RootCommand::Counted { epoch: RootEpoch(0), end: at(0), run }, 0);
        rig.run();
        rig.facts.walk(&[16, 17]);
        rig.command(commit(image(1), 300), 2);
        rig.run();
        rig.facts.create_start.set(700);
        rig.command(RootCommand::Owed(OwedRun { from: 2, edits: 1 }), 0);
        rig.run();
        rig
    }

    /// States `command` with a fix of its own, as a frame's head, and
    /// compares its batch.
    fn states(&self, command: &RootCommand, edits: &[RootEdit<'_>]) {
        let mut fix = CellFix::new();
        self.states_behind(&mut fix, command, edits);
    }

    /// States `command` behind the batches `fix` holds stated.
    fn states_behind(&self, fix: &mut CellFix, command: &RootCommand, edits: &[RootEdit<'_>]) {
        let mut step = fix.over(&self.fold, &self.facts);
        step.batch(command, RootAsk::State, |batch| {
            assert_eq!(batch.edits(), edits, "the batch of {command:?}");
        });
    }
}

fn list(objects: &[ObjectRef]) -> ObjectList<'_> {
    ObjectList::new(objects).expect("a list")
}

fn created(section: u64, start: u64) -> RootEdit<'static> {
    RootEdit::Create {
        section: SectionId(section),
        start: at(start),
        namespace: NsId(section as u32),
        partition: 0,
    }
}

fn ckpt<'a>(
    section: u64,
    start: u64,
    adds: &'a [ObjectRef],
    drops: &'a [ObjectRef],
) -> RootEdit<'a> {
    RootEdit::Ckpt {
        section: SectionId(section),
        start: at(start),
        floor_unix_ms: 77,
        adds: list(adds),
        drops: list(drops),
    }
}

/// Reads `file` as an open does, each window as the read asks it.
fn read_back(file: &[u8]) -> RootFileRead {
    let mut step = RootOpenRead::begin(file.len() as u64);
    let mut window: &[u8] = &[];
    loop {
        let read = match step {
            RootReadStep::Ended(end) => return end.expect("a root the encoder wrote"),
            RootReadStep::More(read) => read,
        };
        if let RootWants::Read(asked) = read.wants() {
            let begin = asked.at as usize;
            window = &file[begin..begin + asked.bytes as usize];
        }
        step = read.step(window);
    }
}

/// What a commanded batch holds in the lane's ring: a commit's 48 B, the
/// largest, and the descriptor's tag.
#[test]
fn a_descriptor_is_a_commit_s_bytes_and_its_tag() {
    assert_eq!(size_of::<RootCommand>(), size_of::<RootCommit>() + 8);
    assert_eq!((size_of::<OwedRun>(), size_of::<OwedEdit>()), (8, 24));
}

/// Each descriptor's batch, stated at a fix over a fold of three sections.
#[test]
fn each_descriptor_states_its_batch() {
    let rig = Rig::grown();
    let (old, new) = ([image(1)], [image(5)]);
    let own = RootCommand::Own { epoch: RootEpoch(2), nonce: NONCE, key_hash: key_hash() };
    let format = ROOT_FORMAT_EPOCH;
    let stated = RootEdit::Own { epoch: RootEpoch(2), nonce: NONCE, format, key_hash: key_hash() };
    rig.states(&own, &[stated]);
    rig.states(
        &RootCommand::Segment { upto: at(1 << 32) },
        &[RootEdit::Segment { upto: at(1 << 32) }],
    );

    // An open's batch: `counted`, an owed `drop` with its list in a list's
    // order and each object once, then the owed `create`s at one start.
    let dropped = OwedEdit::Drop { section: SectionId(16), end: at(800) };
    rig.facts.owed.borrow_mut().extend([dropped, create(19), create(20)]);
    let unnamed = vec![tier(9), tier(3), tier(3), image(7)];
    rig.facts.sealed.borrow_mut().insert(SectionId(16), unnamed);
    rig.facts.create_start.set(950);
    let listed = [image(7), tier(3), tier(9)];
    let ended = RootEdit::Drop { section: SectionId(16), end: at(800), drops: list(&listed) };
    let counted = RootEdit::Counted { epoch: RootEpoch(1), end: at(900) };
    let run = OwedRun { from: 3, edits: 3 };
    let open = RootCommand::Counted { epoch: RootEpoch(1), end: at(900), run };
    assert_eq!((open.edits(), open.framing()), (Some(4), RootFraming::Alone));
    rig.states(&open, &[counted, ended, created(19, 950), created(20, 950)]);
    // A run states the owed edits there are, and none past the last.
    let further = RootCommand::Owed(OwedRun { from: 4, edits: 9 });
    assert_eq!(further.framing(), RootFraming::Alone, "a batch of an open is a frame alone");
    rig.states(&further, &[created(19, 950), created(20, 950)]);

    // A commit: a `ckpt` a walked section that is live, the image added and
    // the image before it dropped. Section 18 was created inside the walk,
    // past the image's begin: its own start stands.
    rig.facts.walk(&[16, 18, 99, 17]);
    let walked = commit(image(5), 500);
    assert_eq!((walked.edits(), walked.framing()), (None, RootFraming::Joins));
    let mut fix = CellFix::new();
    fix.over(&rig.fold, &rig.facts).batch(&walked, RootAsk::State, |batch| {
        let starts: Vec<(SectionId, Lsn)> = batch
            .edits()
            .iter()
            .filter_map(|edit| {
                let RootEdit::Ckpt { section, start, .. } = edit else { return None };
                Some((*section, *start))
            })
            .collect();
        let own = rig.fold.borrow().section(SectionId(18)).map(RootSection::start);
        assert_eq!(own, Some(at(700)));
        assert!(
            starts.contains(&(SectionId(18), at(700))),
            "A CKPT STATED A START BELOW ITS SECTION'S OWN: {starts:?}"
        );
    });
    let edits = [ckpt(16, 500, &new, &old), ckpt(18, 700, &new, &[]), ckpt(17, 500, &new, &old)];
    rig.states(&walked, &edits);

    // In one frame: a section its `drop` is ahead of has no `ckpt`, one its
    // `create` is ahead of states that `create`'s start, and a `drop` lists
    // no object a `ckpt` of its section ahead of it adds.
    rig.facts.walk(&[16, 17, 19]);
    let mut fix = CellFix::new();
    let owed = [ended, created(19, 950), created(20, 950)];
    rig.states_behind(&mut fix, &RootCommand::Owed(run), &owed);
    rig.states_behind(&mut fix, &walked, &[ckpt(17, 500, &new, &old), ckpt(19, 950, &new, &[])]);
    rig.facts.sealed.borrow_mut().insert(SectionId(17), vec![tier(4), image(5)]);
    rig.facts.owed.borrow_mut().push(OwedEdit::Drop { section: SectionId(17), end: at(990) });
    let only = [tier(4)];
    let behind = RootEdit::Drop { section: SectionId(17), end: at(990), drops: list(&only) };
    rig.states_behind(&mut fix, &RootCommand::Owed(OwedRun { from: 6, edits: 1 }), &[behind]);
}

/// A `drop`'s list takes the oldest objects the list row holds and counts
/// the rest; its frame is inside the byte row.
#[test]
fn a_drop_lists_the_oldest_of_the_row_and_counts_the_rest() {
    let rig = Rig::grown();
    let row = ROOT_LIST_ITEMS_MAX;
    let sealed: Vec<ObjectRef> = (0..row + 5).map(tier).collect();
    rig.facts.sealed.borrow_mut().insert(SectionId(16), sealed);
    let dropped = OwedEdit::Drop { section: SectionId(16), end: at(800) };
    rig.facts.owed.borrow_mut().push(dropped);
    let mut fix = CellFix::new();
    let run = RootCommand::Owed(OwedRun { from: 3, edits: 1 });
    fix.over(&rig.fold, &rig.facts).batch(&run, RootAsk::State, |batch| {
        let [RootEdit::Drop { drops, .. }] = batch.edits() else { panic!("one drop") };
        assert_eq!(drops.len(), row as usize);
        assert_eq!(drops.iter().last(), Some(tier(row - 1)), "the oldest are listed");
        assert!(batch.frame_bytes() <= ROOT_FRAME_BYTES_MAX);
    });
    assert_eq!(fix.stats(), RootFixStats { drops_unlisted: 5 });
}

/// The frame of an owed run with a `drop` of 10,000 objects, a commit and a
/// `segment`, built over several slices. `moved` runs behind the step that
/// fixes the frame's content, between two slices of the `drop`'s list.
/// Answers the frame's bytes and the facts its slices read.
fn frame_of(before: impl FnOnce(&Facts), moved: impl FnOnce(&Facts)) -> (Rig, Vec<u8>, u32) {
    let mut rig = Rig::grown();
    let dropped = OwedEdit::Drop { section: SectionId(16), end: at(800) };
    rig.facts.owed.borrow_mut().extend([dropped, create(19), create(20)]);
    let sealed: Vec<ObjectRef> = (0..10_000).map(|file| tier(2 * file)).collect();
    rig.facts.sealed.borrow_mut().insert(SectionId(16), sealed);
    rig.facts.create_start.set(950);
    rig.facts.walk(&[17, 18, 19, 20]);
    before(&rig.facts);
    rig.framed(RootCommand::Owed(OwedRun { from: 3, edits: 3 }), 0, RootFraming::Joins);
    rig.command(commit(image(5), 500), 4);
    rig.command(RootCommand::Segment { upto: at(1 << 32) }, 0);
    rig.step();
    assert!(
        rig.disk.flight.is_none() && rig.lane.vetoes_park(),
        "VACUOUS: the frame was built in the slice that fixed it"
    );
    let fixed = rig.facts.reads.get();
    moved(&rig.facts);
    assert!(rig.build() >= 1);
    let read = rig.facts.reads.get() - fixed;
    let bytes = rig.disk.flight.as_ref().expect("a chain in flight").bytes.clone();
    (rig, bytes, read)
}

/// Every fact a batch is stated from, moved under one shape: a name, a
/// position, a partition, the walk's order.
fn moved_in_shape(facts: &Facts) {
    facts.create_start.set(1_950);
    for owed in facts.owed.borrow_mut().iter_mut() {
        match owed {
            OwedEdit::Drop { end, .. } => *end = at(801),
            OwedEdit::Create { partition, .. } => *partition = 3,
        }
    }
    let sealed: Vec<ObjectRef> = (0..10_000).map(|file| tier(2 * file + 1)).collect();
    facts.sealed.borrow_mut().insert(SectionId(16), sealed);
    facts.walk(&[20, 19, 18, 17]);
}

/// The same facts moved out of their shape: an owed edit and a walked
/// section fewer, a list longer.
fn moved_out_of_shape(facts: &Facts) {
    facts.owed.borrow_mut().truncate(4);
    facts.sealed.borrow_mut().entry(SectionId(16)).or_default().extend((0..100).map(tier));
    facts.walk(&[17]);
}

/// A batch is one value from its frame's fix to its last slice: whatever a
/// fact of the cell becomes between two slices, the frame's bytes are the
/// ones the fix stated.
#[test]
fn a_fact_moved_between_two_slices_leaves_the_frame_s_bytes() {
    let (_, stated, _) = frame_of(|_| {}, |_| {});
    let (mut rig, in_shape, read) = frame_of(|_| {}, moved_in_shape);
    assert!(in_shape == stated, "A FACT MOVED BETWEEN TWO SLICES MOVED THE FRAME");
    assert_eq!(read, 0, "a slice read a fact of the cell");
    let (_, out_of_shape, _) = frame_of(|_| {}, moved_out_of_shape);
    assert!(out_of_shape == stated, "A FACT MOVED BETWEEN TWO SLICES MOVED THE FRAME");
    // The moves are ones a frame shows: made ahead of the fix, they state
    // another frame.
    let (_, other, _) = frame_of(moved_in_shape, |_| {});
    assert!(other != stated, "VACUOUS: the moved facts state the same frame");
    // The frame the fix stated lands on the fold that judged it.
    rig.land();
    let fold = rig.fold.borrow();
    assert!(fold.section(SectionId(16)).is_none(), "the dropped section ended");
    assert_eq!(fold.section(SectionId(19)).map(RootSection::start), Some(at(950)));
    assert_eq!(fold.dropped().filter(|object| object.kind == ObjectKind::TierFile).count(), 10_000);
    assert_eq!(*fold, *read_back(&rig.disk.file).fold());
}

/// A batch stated for a frame it did not join is stated again at the next
/// frame's fix, and the later value is the one built.
#[test]
fn a_batch_that_did_not_join_is_stated_again() {
    let mut rig = Rig::grown();
    rig.facts.owed.borrow_mut().extend((30..95).map(create));
    rig.facts.create_start.set(1_000);
    // 64 edits fill a frame of several batches: the 65th is stated at this
    // fix and heads the next frame.
    rig.framed(RootCommand::Owed(OwedRun { from: 3, edits: 64 }), 0, RootFraming::Joins);
    rig.framed(RootCommand::Owed(OwedRun { from: 67, edits: 1 }), 0, RootFraming::Joins);
    rig.build();
    rig.facts.create_start.set(2_000);
    rig.land();
    let start = |section| rig.fold.borrow().section(SectionId(section)).map(RootSection::start);
    assert_eq!((start(93), start(94)), (Some(at(1_000)), None));
    rig.run();
    let start = |section| rig.fold.borrow().section(SectionId(section)).map(RootSection::start);
    assert_eq!(start(94), Some(at(2_000)), "the value of the fix that built it");
}

/// Two commits in one frame leave each section the second one's image: the
/// first one's is an image beside it in the commanded prefix, and a fold of
/// two images refuses every later open.
#[test]
fn a_commit_behind_a_commit_drops_the_image_ahead() {
    let mut rig = Rig::grown();
    rig.facts.walk(&[16, 17, 18]);
    rig.command(commit(image(5), 500), 3);
    rig.command(commit(image(6), 800), 3);
    rig.run();
    let fold = rig.fold.borrow();
    let one = fold.cell_image(|_| false).map(CellImage::name);
    assert_eq!(one, Ok(Some(image(6).name)), "A FRAME OF TWO COMMITS NAMES TWO IMAGES");
    assert_eq!(fold.dropped().collect::<Vec<_>>(), [image(1), image(5)]);
    assert_eq!(*read_back(&rig.disk.file).fold(), *fold);
}

/// A frame the cell's fold refuses is judged ahead of its push: the cell
/// stops with no byte of it written.
#[test]
fn a_frame_the_fold_refuses_is_never_pushed() {
    let mut rig = Rig::grown();
    let upto = at(1 << 32);
    rig.command(RootCommand::Segment { upto }, 0);
    rig.command(RootCommand::Segment { upto }, 0);
    let refused = panicked(|| rig.step());
    assert!(refused.contains("a root frame its fold refuses was sealed"), "{refused}");
    assert!(rig.disk.flight.is_none(), "A FRAME THE FOLD REFUSES WAS PUSHED");
}

/// From a birth to a commit: `own`, `counted` with a `create` a section,
/// the first `segment`, a commit. Each frame lands on the cell's fold, and
/// the file the chains wrote reads back to that fold.
#[test]
fn a_birth_and_a_commit_read_back_to_the_fold_they_landed_on() {
    let mut rig = Rig::birth();
    let agree = |rig: &Rig| {
        let read = read_back(&rig.disk.file);
        assert_eq!(*read.fold(), *rig.fold.borrow(), "THE FILE FOLDS TO ANOTHER ROOT");
        assert_eq!((read.end_bytes(), read.torn()), (rig.disk.file.len() as u64, None));
    };
    let own = RootCommand::Own { epoch: RootEpoch(1), nonce: NONCE, key_hash: key_hash() };
    let owned = rig.command(own, 0);
    assert_eq!(rig.run().len(), ROOT_OWN_FRAME_BYTES as usize);
    agree(&rig);
    let mut names = NameCounter::under(rig.fold.borrow().owner().expect("the birth's own landed"));

    *rig.facts.owed.borrow_mut() = vec![create(16), create(17)];
    rig.facts.create_start.set(1);
    let run = OwedRun { from: 0, edits: 2 };
    let counted = rig.command(RootCommand::Counted { epoch: RootEpoch(0), end: at(0), run }, 0);
    rig.run();
    agree(&rig);
    let named = rig.command(RootCommand::Segment { upto: at(1 << 32) }, 0);
    rig.run();
    agree(&rig);

    let name = names.mint().expect("an epoch's first name");
    let begin = at(4_096);
    let covered = CoveredImage::covered_for_tests(name.to_u64(), begin);
    let descriptor = RootCommit::new(covered, ImageEnd::at(7), 77, 1 << 20);
    assert_eq!(descriptor.image().begin(), begin);
    assert_eq!((descriptor.end(), descriptor.watermark()), (ImageEnd::at(7), 1 << 20));
    rig.facts.walk(&[16, 17]);
    let committed = rig.command(RootCommand::Commit(descriptor), 2);
    assert_eq!(rig.lane.landing(committed), RootLanding::Waits);
    rig.run();
    agree(&rig);
    for seq in [owned, counted, named, committed] {
        assert_eq!(rig.lane.landing(seq), RootLanding::Durable);
    }

    let fold = rig.fold.borrow();
    assert_eq!(fold.epoch(), RootEpoch(1));
    assert_eq!(fold.counted().len(), 1);
    assert_eq!(fold.segments_upto(), at(1 << 32));
    for section in [16, 17] {
        let live = fold.section(SectionId(section)).expect("a section the birth created");
        assert_eq!((live.start(), live.floor_unix_ms()), (begin, 77));
        assert_eq!(live.objects().collect::<Vec<_>>(), [covered_add(name)]);
    }
    assert_eq!(fold.cell_image(|_| false).map(CellImage::name), Ok(Some(name)));
    assert_eq!(fold.lowest_start(), Some(begin));
}

fn covered_add(name: ObjectName) -> ObjectRef {
    ObjectRef { kind: ObjectKind::Image, name }
}

/// The text of a panic: a stop's line, or a release assert's.
fn panicked(run: impl FnOnce()) -> String {
    let Err(payload) = catch_unwind(AssertUnwindSafe(run)) else { return "no panic".to_owned() };
    payload.downcast::<String>().map_or("no text".to_owned(), |text| *text)
}

/// A stop names the root, the frame's offset and what failed.
#[test]
fn a_stop_s_line_names_the_root_and_its_frame() {
    let stops = [
        (RootStop::Chain { offset_bytes: 65, errno: 5 }, "root frame: ROOT at offset 65: errno 5"),
        (RootStop::OpsSpent, "root lane: ROOT: its token sequence is spent"),
        (RootStop::EndPastOffset { end_bytes: 9 }, "root lane: ROOT: its end 9 is past"),
        (
            RootStop::Unbuilt { offset_bytes: 65, why: PastFrame::NotAsFixed },
            "root frame: ROOT at offset 65: built with another batch than fixed, NotAsFixed",
        ),
    ];
    for (stop, line) in stops {
        let (fold, mut disk) = (RefCell::new(RootFold::new()), Disk::default());
        let text = panicked(|| CellHands::new(&fold, &mut disk).stop(&stop));
        assert!(text.starts_with("STOP ") && text.contains(line), "{stop:?}: {text}");
    }
}

/// The two release asserts: a frame the fold refuses at its landing, and a
/// stated value that is no batch, here a run with nothing owed.
#[test]
fn a_refused_landing_and_an_empty_batch_stop_the_cell() {
    let mut rig = Rig::grown();
    let file = rig.disk.file.clone();
    let FrameRead::Whole(own) = read_frame(&file, 0) else { panic!("the birth's own") };
    let again = panicked(|| CellHands::new(&rig.fold, &mut rig.disk).landed(&own));
    assert!(again.contains("a root frame its fold judged is refused at its landing"), "{again}");
    let run = RootCommand::Owed(OwedRun { from: 50, edits: 2 });
    let empty = panicked(|| rig.states(&run, &[]));
    assert!(empty.contains("a root batch stated at its frame's fix is no batch"), "{empty}");
}
