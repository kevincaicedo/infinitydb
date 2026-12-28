//! The lane's table row by row, its content rule and its classes at their
//! edges, and random orders of commands, completions and faults against a
//! plain reference that shares no code with the lane.

use std::num::NonZeroU64;
use std::os::fd::RawFd;
use std::panic::{AssertUnwindSafe, catch_unwind};

use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::{CellId, KeyHashId};
use inf_log::Lsn;
use inf_log::limits::ROOT_FRAME_BYTES_MAX;
use inf_log::root::{
    ObjectKind, ObjectList, ObjectName, ObjectRef, ROOT_FORMAT_EPOCH, RootEdit, RootFold, SectionId,
};
use inf_runtime::{ClassSlice, DeviceModel};

use super::fault::{AxisRate, hold_pace};
use super::*;
use crate::limits::{ROOT_BACKOFF_SLICES, ROOT_COMMANDED_MAX, ROOT_HOLD_PROBE_MS};

const EPOCH: RootEpoch = RootEpoch(7);
const ROOT: RawFd = 40;
const DIRECTORY: DirFd = DirFd::new(41);
const PACE_NS: u64 = ROOT_HOLD_PROBE_MS * 1_000_000;
const NO_RATES: RootRates = RootRates { bytes: None, ops: None };

/// A commanded batch as these tests describe one.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Plain {
    /// `n` edits of 13 B each.
    Segments(u32),
    Own,
    /// One edit of 25 B and 9 B an object.
    Drop(u32),
}

impl Plain {
    fn edits(self) -> u32 {
        match self {
            Plain::Segments(count) => count,
            Plain::Own | Plain::Drop(_) => 1,
        }
    }

    fn bytes(self) -> u32 {
        match self {
            Plain::Segments(count) => 13 * count,
            Plain::Own => 37,
            Plain::Drop(objects) => 25 + 9 * objects,
        }
    }
}

#[derive(Default)]
struct PlainFix {
    /// Each batch told whole in its frame, in the order told.
    joined: Vec<Plain>,
    /// Each batch stated, in the order asked.
    stated: Vec<Plain>,
    /// Each slice behind a batch's first byte: where the frame stood in it.
    resumed: Vec<(u32, u32)>,
    /// The plant of a fix that breaks its contract: behind its first slice
    /// a `drop` is handed with one object fewer.
    moves: bool,
}

impl RootFix<Plain> for PlainFix {
    fn batch<R>(
        &mut self,
        descriptor: &Plain,
        ask: RootAsk,
        take: impl FnOnce(&RootBatch<'_>) -> R,
    ) -> R {
        let resumed = match ask {
            RootAsk::State => {
                self.stated.push(*descriptor);
                None
            }
            RootAsk::Slice(cursor) => (cursor != RootCursor::START).then_some(cursor),
        };
        self.resumed.extend(resumed.map(|cursor| (cursor.edit(), cursor.item())));
        let moved = self.moves && resumed.is_some();
        let refs: Vec<ObjectRef> = match *descriptor {
            Plain::Drop(objects) => (0..objects - u32::from(moved))
                .map(|name| ObjectRef {
                    kind: ObjectKind::TierFile,
                    name: ObjectName::new(EPOCH, name),
                })
                .collect(),
            Plain::Segments(_) | Plain::Own => Vec::new(),
        };
        let edits: Vec<RootEdit<'_>> = match *descriptor {
            Plain::Segments(count) => (1..=count)
                .map(|upto| RootEdit::Segment { upto: Lsn::from_u64(u64::from(upto)) })
                .collect(),
            Plain::Own => vec![RootEdit::Own {
                epoch: EPOCH,
                nonce: [9; 16],
                format: ROOT_FORMAT_EPOCH,
                key_hash: KeyHashId::from_u64(3),
            }],
            Plain::Drop(_) => vec![RootEdit::Drop {
                section: SectionId(1),
                end: Lsn::from_u64(1),
                drops: ObjectList::new(&refs).expect("ascending names"),
            }],
        };
        take(&RootBatch::new(&edits).expect("a batch inside both rows"))
    }

    fn joined(&mut self, descriptor: &Plain) {
        self.joined.push(*descriptor);
    }
}

/// A driver op as the lane pushed it.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Op {
    Frame { fd: RawFd, offset: u64, bytes: u32, write: CompletionToken, sync: CompletionToken },
    Name { fd: DirFd, token: CompletionToken },
}

#[derive(Default)]
struct Hands {
    ops: Vec<Op>,
    /// Each landed frame: the offset it states, its edits, its bytes.
    folded: Vec<(u64, u32, u32)>,
    /// Each sealed frame handed to the judge: the offset it states, and the
    /// ops pushed by then.
    judged: Vec<(u64, usize)>,
    /// The fold a row judges by and lands on; without one every frame passes.
    fold: Option<RootFold>,
}

impl RootHands for Hands {
    fn push(&mut self, op: IoOp) {
        self.ops.push(match op {
            IoOp::LogWrite { fd, offset, data, token, barrier } => Op::Frame {
                fd,
                offset: offset.bytes(),
                bytes: data.len(),
                write: token,
                sync: barrier.fsync_token().expect("a frame's write carries its sync"),
            },
            IoOp::DirSync { fd, token } => Op::Name { fd, token },
            other => panic!("no root op: {other:?}"),
        });
    }

    fn judge(&mut self, frame: &RootFrame<'_>) -> Result<(), RootDecodeError> {
        self.judged.push((frame.durable(), self.ops.len()));
        self.fold.as_ref().map_or(Ok(()), |fold| fold.judge(frame))
    }

    fn landed(&mut self, frame: &RootFrame<'_>) {
        self.folded.push((frame.durable(), frame.count(), frame.length_bytes()));
        if let Some(fold) = &mut self.fold {
            fold.apply(frame).expect("a frame the fold judged lands");
        }
    }

    fn stop(&mut self, stop: &RootStop) -> ! {
        std::panic::panic_any(*stop)
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Kind {
    Idle,
    Building,
    FrameSent,
    FrameOwed,
    NameSent,
    Closed,
    Stopped,
}

impl<D> RootLane<D> {
    fn kind(&self) -> Kind {
        match &self.phase {
            Phase::Open(lane) => match &lane.state {
                State::Idle(_) => Kind::Idle,
                State::Building(_) => Kind::Building,
                State::FrameSent(_) => Kind::FrameSent,
                State::FrameOwed(_) => Kind::FrameOwed,
                State::NameSent(_) => Kind::NameSent,
            },
            Phase::Closed(_) => Kind::Closed,
            Phase::Stopped => Kind::Stopped,
        }
    }
}

struct Rig {
    lane: RootLane<Plain>,
    fix: PlainFix,
    hands: Hands,
    budget: DeviceBudget,
    now: Nanos,
    rates: RootRates,
}

impl Rig {
    fn at(end: u64) -> Rig {
        let (census, _mark) = CapCensus::new(CellId(0));
        let end = FileOffset::new(end).expect("an offset a driver op carries");
        let slices = [ClassSlice { bytes: 0, ops: 0 }; IoClass::COUNT];
        Rig {
            lane: RootLane::new(ROOT, end, EPOCH, &census).expect("a lane"),
            fix: PlainFix::default(),
            hands: Hands::default(),
            budget: DeviceBudget::new(DeviceModel::ABSENT, slices, 0, Nanos::ZERO),
            now: Nanos(5_000),
            rates: NO_RATES,
        }
    }

    fn new() -> Rig {
        Rig::at(0)
    }

    fn command(&mut self, plain: Plain) -> Result<RootSeq, RootRefused> {
        self.framed(plain, RootFraming::Joins)
    }

    fn framed(&mut self, plain: Plain, framing: RootFraming) -> Result<RootSeq, RootRefused> {
        let edits = BatchEdits::new(plain.edits()).expect("edits inside the row");
        self.lane.command(edits, framing, plain).map_err(|untaken| {
            assert_eq!(untaken.descriptor, plain, "a batch not taken comes back");
            untaken.why
        })
    }

    fn step(&mut self) {
        let mut charge = RootCharge::new(&mut self.budget);
        let mut slice = RootSlice {
            now: self.now,
            rates: self.rates,
            charge: &mut charge,
            hands: &mut self.hands,
        };
        self.lane.step(&mut slice, &mut self.fix);
    }

    /// A step that ends the process: the stop it names.
    fn step_stops(&mut self) -> Result<RootStop, String> {
        match catch_unwind(AssertUnwindSafe(|| self.step())) {
            Ok(()) => Err(format!("no stop: {:?}", self.lane.kind())),
            Err(payload) => payload
                .downcast::<RootStop>()
                .map(|stop| *stop)
                .map_err(|other| format!("another panic: {:?}", other.downcast_ref::<String>())),
        }
    }

    fn after(&mut self, nanos: u64) {
        self.now = Nanos(self.now.0 + nanos);
    }

    fn reap(&mut self, token: CompletionToken, result: CompletionResult) -> Reaped {
        self.lane.reap(&Completion { token, result }, self.now, &mut self.hands)
    }

    /// A reap that ends the process: the stop it names.
    fn reap_stops(&mut self, token: CompletionToken, errno: i32) -> Result<RootStop, String> {
        let result = CompletionResult::Error { errno, buf: None };
        match catch_unwind(AssertUnwindSafe(|| self.reap(token, result))) {
            Ok(reaped) => Err(format!("no stop: {reaped:?}")),
            Err(payload) => payload
                .downcast::<RootStop>()
                .map(|stop| *stop)
                .map_err(|other| format!("another panic: {:?}", other.downcast_ref::<String>())),
        }
    }

    /// A step the lane asserts on: the assertion's text.
    fn step_asserts(&mut self) -> String {
        match catch_unwind(AssertUnwindSafe(|| self.step())) {
            Ok(()) => format!("no assertion: {:?}", self.lane.kind()),
            Err(payload) => payload.downcast::<String>().map_or("no text".to_owned(), |text| *text),
        }
    }

    /// A reap the lane asserts on: the assertion's text.
    fn reap_asserts(&mut self, token: CompletionToken, result: CompletionResult) -> String {
        match catch_unwind(AssertUnwindSafe(|| self.reap(token, result))) {
            Ok(reaped) => format!("no assertion: {reaped:?}"),
            Err(payload) => payload.downcast::<String>().map_or("no text".to_owned(), |text| *text),
        }
    }

    fn charged(&self) -> (u64, u64) {
        let counters = self.budget.counters(IoClass::Checkpoint);
        (counters.spent_bytes, counters.spent_ops)
    }

    /// The tokens of the frame pushed last.
    fn chain(&self) -> (CompletionToken, CompletionToken) {
        match self.hands.ops.last() {
            Some(&Op::Frame { write, sync, .. }) => (write, sync),
            other => panic!("no frame was pushed last: {other:?}"),
        }
    }

    fn name_token(&self) -> CompletionToken {
        match self.hands.ops.last() {
            Some(&Op::Name { token, .. }) => token,
            other => panic!("no name barrier was pushed last: {other:?}"),
        }
    }

    /// The write lands and its sync fails.
    fn fail_sync(&mut self, errno: i32) -> Reaped {
        let (write, _) = self.chain();
        assert_eq!(self.reap(write, CompletionResult::LogWritten), Reaped::Written);
        self.end_sync(errno)
    }

    /// The sync token's `Error`, behind a write that ended.
    fn end_sync(&mut self, errno: i32) -> Reaped {
        let (_, sync) = self.chain();
        self.reap(sync, CompletionResult::Error { errno, buf: None })
    }

    fn land(&mut self) -> Reaped {
        let (write, sync) = self.chain();
        assert_eq!(self.reap(write, CompletionResult::LogWritten), Reaped::Written);
        self.reap(sync, CompletionResult::Synced)
    }

    /// One frame of one `segment`, pushed: its ordinal.
    fn sent(&mut self) -> RootSeq {
        let seq = self.command(Plain::Segments(1)).expect("room");
        self.step();
        seq
    }

    /// A held lane: one frame failed for space at this time.
    fn held(&mut self) -> RootSeq {
        let seq = self.sent();
        self.fail_sync(libc::ENOSPC);
        seq
    }

    /// Steps through the back-off: the frame is still owed.
    fn back_off(&mut self) {
        for _ in 0..ROOT_BACKOFF_SLICES {
            self.step();
        }
    }
}

/// A fold whose owner is of the epoch before `epoch`: an `own` of `epoch`
/// is the next frame it takes.
fn fold_before(epoch: RootEpoch) -> RootFold {
    let mut fold = RootFold::new();
    let mut buffer = RootFrameBuffer::reserve().expect("a buffer");
    for life in 1..epoch.0 {
        let own = [RootEdit::Own {
            epoch: RootEpoch(life),
            nonce: [9; 16],
            format: ROOT_FORMAT_EPOCH,
            key_hash: KeyHashId::from_u64(3),
        }];
        let batch = RootBatch::new(&own).expect("an own is a batch");
        let builder = buffer.begin(0, RootEpoch(life), &RootContent::of(&batch));
        let Ok(RootBuild::Whole { frame, .. }) = builder.append(&batch, ROOT_FRAME_BYTES_MAX)
        else {
            panic!("an own is its frame")
        };
        let lease = frame.seal();
        fold.apply(&lease.frame()).expect("each own is one above the last");
        buffer = lease.release();
    }
    fold
}

fn same<T: PartialEq + std::fmt::Debug>(what: &str, got: T, want: T) -> Result<(), String> {
    if got == want { Ok(()) } else { Err(format!("{what}: got {got:?}, want {want:?}")) }
}

fn frame(rig: &Rig, offset: u64, bytes: u32) -> Op {
    let (write, sync) = rig.chain();
    Op::Frame { fd: ROOT, offset, bytes, write, sync }
}

fn durable_through(reaped: Reaped) -> Option<(u64, Option<HoldEnded>)> {
    match reaped {
        Reaped::Landed { durable, hold_ended } => Some((durable.through().edits(), hold_ended)),
        Reaped::Written | Reaped::WriteFailed | Reaped::Held(_) | Reaped::Name(_) => None,
    }
}

type Row = (&'static str, fn() -> Result<(), String>);

/// The lane's table, a row a function: each drives a lane to the row's
/// state, raises its event, and compares the next state and every effect.
const TABLE: &[Row] = &[
    ("Idle, a batch, its turn: FrameSent in the same slice", || {
        let mut rig = Rig::new();
        rig.command(Plain::Segments(1)).map_err(|refused| format!("{refused:?}"))?;
        same("the veto", rig.lane.vetoes_park(), true)?;
        rig.step();
        same("state", rig.lane.kind(), Kind::FrameSent)?;
        same("ops", rig.hands.ops.clone(), vec![frame(&rig, 0, 41)])?;
        same("charge", rig.charged(), (41, 2))?;
        same("the veto, sent", rig.lane.vetoes_park(), false)
    }),
    ("Idle, a name barrier, its turn: NameSent", || {
        let mut rig = Rig::new();
        same("ask", rig.lane.ask_name(DIRECTORY), Ok(()))?;
        same("the veto", rig.lane.vetoes_park(), true)?;
        rig.step();
        same("state", rig.lane.kind(), Kind::NameSent)?;
        same(
            "ops",
            rig.hands.ops.clone(),
            vec![Op::Name { fd: DIRECTORY, token: rig.name_token() }],
        )?;
        same("charge", rig.charged(), (0, 1))
    }),
    ("Idle, both wait: the kind not sent last goes", || {
        let mut rig = Rig::new();
        rig.sent();
        rig.land();
        rig.command(Plain::Segments(1)).map_err(|refused| format!("{refused:?}"))?;
        same("ask", rig.lane.ask_name(DIRECTORY), Ok(()))?;
        rig.step();
        same("after a frame", rig.lane.kind(), Kind::NameSent)?;
        let token = rig.name_token();
        rig.reap(token, CompletionResult::Synced);
        same("ask again", rig.lane.ask_name(DIRECTORY), Ok(()))?;
        rig.step();
        same("after a name barrier", rig.lane.kind(), Kind::FrameSent)
    }),
    ("Building: a slice at a time, then the chain", || {
        let mut rig = Rig::new();
        for _ in 0..3 {
            rig.command(Plain::Drop(8_000)).map_err(|refused| format!("{refused:?}"))?;
        }
        // 216,075 B of edits are three slices of 64 KiB and a fourth: the first
        // `drop` ends in the second, the second in the third.
        for (slice, joined) in [("first", 0), ("second", 1), ("third", 2)] {
            rig.step();
            same(slice, (rig.lane.kind(), rig.hands.ops.len()), (Kind::Building, 0))?;
            same("told whole", rig.fix.joined.len(), joined)?;
            same("the veto", rig.lane.vetoes_park(), true)?;
            same("settle", rig.lane.settle(), Settled::Waits)?;
        }
        rig.step();
        let bytes = 28 + 3 * Plain::Drop(8_000).bytes();
        same("state", rig.lane.kind(), Kind::FrameSent)?;
        same("ops", rig.hands.ops.clone(), vec![frame(&rig, 0, bytes)])?;
        same("each batch told whole, once", rig.fix.joined.clone(), vec![Plain::Drop(8_000); 3])?;
        // Each slice resumes where the one before ended, between two items.
        same("resumed", rig.fix.resumed.clone(), vec![(0, 7_279), (0, 6_558), (0, 5_837)])?;
        same("charge", rig.charged(), (u64::from(bytes), 2))
    }),
    ("Building: a slice is 64 KiB of edits to the byte, and an item past it is the next", || {
        // 25 + 9 × 7,279 is 65,536.
        for (objects, pushed) in [(7_279, 1), (7_280, 0)] {
            let mut rig = Rig::new();
            rig.command(Plain::Drop(objects)).map_err(|refused| format!("{refused:?}"))?;
            rig.step();
            same("pushed in the first slice", rig.hands.ops.len(), pushed)?;
            rig.step();
            same("pushed by the second", rig.hands.ops.len(), 1)?;
        }
        // A frame of the byte row less 8 B: 64 slices of at most 64 KiB and the 405 B left.
        let mut rig = Rig::new();
        rig.command(Plain::Drop(466_027)).map_err(|refused| format!("{refused:?}"))?;
        for _ in 0..64 {
            rig.step();
        }
        same("64 slices", (rig.lane.kind(), rig.hands.ops.len()), (Kind::Building, 0))?;
        rig.step();
        same("ops", rig.hands.ops.clone(), vec![frame(&rig, 0, ROOT_FRAME_BYTES_MAX - 8)])
    }),
    ("Building, a batch that is not the one its content was fixed with: the node stops", || {
        let mut rig = Rig::new();
        rig.fix.moves = true;
        rig.command(Plain::Drop(8_000)).map_err(|refused| format!("{refused:?}"))?;
        rig.step();
        same("the first slice", rig.lane.kind(), Kind::Building)?;
        let stop = RootStop::Unbuilt { offset_bytes: 0, why: PastFrame::NotAsFixed };
        same("the stop", rig.step_stops(), Ok(stop))?;
        same("no byte of the frame is written", rig.hands.ops.len(), 0)?;
        same("the lane", rig.lane.kind(), Kind::Stopped)
    }),
    ("Building: a batch commanded meanwhile goes in the next frame", || {
        let mut rig = Rig::new();
        for _ in 0..2 {
            rig.command(Plain::Drop(8_000)).map_err(|refused| format!("{refused:?}"))?;
        }
        rig.step();
        let late = rig.command(Plain::Segments(1)).map_err(|refused| format!("{refused:?}"))?;
        rig.step();
        rig.step();
        same("the frame's content was fixed", durable_through(rig.land()), Some((2, None)))?;
        same("the late batch", rig.lane.landing(late), RootLanding::Waits)?;
        rig.step();
        same("the next frame", durable_through(rig.land()), Some((3, None)))
    }),
    ("Building: a slice holds batches to its row's last byte", || {
        // 25 + 9 × 7,266 and 9 × 13 are 65,536 together.
        for (edits, pushed) in [(9, 1), (10, 0)] {
            let mut rig = Rig::new();
            rig.command(Plain::Drop(7_266)).map_err(|refused| format!("{refused:?}"))?;
            rig.command(Plain::Segments(edits)).map_err(|refused| format!("{refused:?}"))?;
            rig.step();
            same("pushed in the first slice", rig.hands.ops.len(), pushed)?;
            rig.step();
            same("pushed by the second", rig.hands.ops.len(), 1)?;
        }
        Ok(())
    }),
    ("Building: a batch is stated at each fix that reads it, and never at a slice", || {
        let mut rig = Rig::new();
        // The two pass the byte row together: the second is read at the first
        // frame's fix, left, and stated again at its own.
        let (first, second) = (Plain::Drop(400_000), Plain::Drop(100_000));
        for plain in [first, second] {
            rig.command(plain).map_err(|refused| format!("{refused:?}"))?;
        }
        rig.step();
        same("the first fix", rig.fix.stated.clone(), vec![first, second])?;
        for frames in 1..=2 {
            while rig.lane.kind() != Kind::FrameSent {
                rig.step();
            }
            rig.land();
            same("landed", rig.hands.folded.len(), frames)?;
        }
        same("the second fix", rig.fix.stated.clone(), vec![first, second, second])
    }),
    ("Building: a batch with no room for its first unit is stated once", || {
        // 25 + 9 × 7,278 leaves 9 B of a slice, and a `segment` is 13.
        let mut rig = Rig::new();
        let (drop, segment) = (Plain::Drop(7_278), Plain::Segments(1));
        for plain in [drop, segment] {
            rig.command(plain).map_err(|refused| format!("{refused:?}"))?;
        }
        rig.step();
        same("the first slice", (rig.lane.kind(), rig.fix.joined.len()), (Kind::Building, 1))?;
        rig.step();
        same("the second", rig.lane.kind(), Kind::FrameSent)?;
        same("stated", rig.fix.stated.clone(), vec![drop, segment])
    }),
    ("Building, a whole frame its fold refuses: the assert, and no byte of it written", || {
        let mut rig = Rig::new();
        rig.hands.fold = Some(fold_before(EPOCH));
        // The control: an `own`, then two segments above it, each judged
        // ahead of its push and landed.
        for plain in [Plain::Own, Plain::Segments(2)] {
            rig.command(plain).map_err(|refused| format!("{refused:?}"))?;
            rig.step();
            rig.land();
        }
        same("judged ahead of the push", rig.hands.judged.clone(), vec![(0, 0), (65, 1)])?;
        same("both landed", rig.hands.folded.len(), 2)?;
        // A segment at the first one named again: no open would fold it.
        rig.command(Plain::Segments(1)).map_err(|refused| format!("{refused:?}"))?;
        let text = rig.step_asserts();
        same("the assert", text.contains("a root frame its fold refuses was sealed at 119"), true)?;
        same("it names the refusal", text.contains("SegmentNamed"), true)?;
        same("no byte of the frame is written", rig.hands.ops.len(), 2)?;
        same("the lane", rig.lane.kind(), Kind::Stopped)
    }),
    ("FrameSent, LogWritten: nothing", || {
        let mut rig = Rig::new();
        rig.sent();
        let (write, _) = rig.chain();
        same("reaped", rig.reap(write, CompletionResult::LogWritten), Reaped::Written)?;
        same("state", (rig.lane.kind(), rig.hands.ops.len()), (Kind::FrameSent, 1))?;
        same("counted", rig.lane.stats(), RootLaneStats::default())
    }),
    ("FrameSent, the write's Error: counted and kept", || {
        let mut rig = Rig::new();
        rig.sent();
        let (write, _) = rig.chain();
        let failed = CompletionResult::Error { errno: libc::EDQUOT, buf: None };
        same("reaped", rig.reap(write, failed), Reaped::WriteFailed)?;
        same("state", rig.lane.kind(), Kind::FrameSent)?;
        same("counted", rig.lane.stats().write_failed, 1)?;
        // The chain's errno is the write token's: the sync's echo is not classed.
        let held = rig.end_sync(libc::ECANCELED);
        let hold = RootHold { cause_errno: libc::EDQUOT, since: rig.now, probe_failed: false };
        same("the chain's class", held, Reaped::Held(Held::Began(hold)))
    }),
    ("FrameSent, Synced: Idle, the landing", || {
        let mut rig = Rig::new();
        let seq = rig.sent();
        same("before", rig.lane.landing(seq), RootLanding::Waits)?;
        same("landed", durable_through(rig.land()), Some((1, None)))?;
        same("state", rig.lane.kind(), Kind::Idle)?;
        same("the fold's frame", rig.hands.folded.clone(), vec![(0, 1, 41)])?;
        same("after", rig.lane.landing(seq), RootLanding::Durable)?;
        same("settle", rig.lane.settle(), Settled::Clean)?;
        rig.sent();
        same("the end moved", rig.hands.ops.last().copied(), Some(frame(&rig, 41, 41)))
    }),
    ("FrameSent, a kept errno and then Synced: no landing", || {
        let mut rig = Rig::new();
        let seq = rig.sent();
        let (write, sync) = rig.chain();
        rig.reap(write, CompletionResult::Error { errno: libc::ENOSPC, buf: None });
        let hold = RootHold { cause_errno: libc::ENOSPC, since: rig.now, probe_failed: false };
        let reaped = rig.reap(sync, CompletionResult::Synced);
        same("reaped", reaped, Reaped::Held(Held::Began(hold)))?;
        same("nothing released", rig.lane.landing(seq), RootLanding::Waits)?;
        same("nothing folded", rig.hands.folded.len(), 0)
    }),
    ("FrameSent, the sync's Error, space: FrameOwed, the hold begins", || {
        let mut rig = Rig::new();
        let seq = rig.sent();
        let hold = RootHold { cause_errno: libc::ENOSPC, since: rig.now, probe_failed: false };
        same("reaped", rig.fail_sync(libc::ENOSPC), Reaped::Held(Held::Began(hold)))?;
        same("state", rig.lane.kind(), Kind::FrameOwed)?;
        same("the hold", rig.lane.hold(), Some(hold))?;
        same("counted", rig.lane.stats().barrier_failed, 1)?;
        same("nothing released", rig.lane.landing(seq), RootLanding::Waits)?;
        same("no veto", rig.lane.vetoes_park(), false)
    }),
    ("FrameSent, the sync's Error, any other class: the node stops", || {
        let mut rig = Rig::at(82);
        rig.sent();
        let (write, sync) = rig.chain();
        rig.reap(write, CompletionResult::LogWritten);
        let stop = RootStop::Chain { offset_bytes: 82, errno: libc::EIO };
        same("the stop", rig.reap_stops(sync, libc::EIO), Ok(stop))?;
        same("counted", rig.lane.stats().barrier_failed, 1)?;
        rig.after(10 * PACE_NS);
        for _ in 0..=ROOT_BACKOFF_SLICES {
            rig.step();
        }
        same("nothing is sent again", (rig.lane.kind(), rig.hands.ops.len()), (Kind::Stopped, 1))?;
        same("nothing is taken", rig.command(Plain::Segments(1)), Err(RootRefused::Closed))?;
        same("no hold", rig.lane.hold(), None)
    }),
    ("FrameSent, the write's Error of the stop class: its errno stops", || {
        let mut rig = Rig::new();
        rig.sent();
        let (write, sync) = rig.chain();
        rig.reap(write, CompletionResult::Error { errno: libc::EIO, buf: None });
        let stop = RootStop::Chain { offset_bytes: 0, errno: libc::EIO };
        same("the stop", rig.reap_stops(sync, libc::ECANCELED), Ok(stop))
    }),
    ("FrameOwed { n }, step: n − 1, and nothing sent", || {
        let mut rig = Rig::new();
        rig.held();
        rig.after(10 * PACE_NS);
        rig.back_off();
        same("owed", (rig.lane.kind(), rig.hands.ops.len()), (Kind::FrameOwed, 1))?;
        same("charged once", rig.charged(), (41, 2))
    }),
    ("FrameOwed { 0 }, inside the pace: FrameOwed { 0 }", || {
        let mut rig = Rig::new();
        rig.held();
        rig.back_off();
        rig.after(PACE_NS - 1);
        for _ in 0..3 {
            rig.step();
        }
        same("owed", (rig.lane.kind(), rig.hands.ops.len()), (Kind::FrameOwed, 1))
    }),
    ("FrameOwed { 0 }, the pace passed: the probe", || {
        let mut rig = Rig::new();
        rig.held();
        let (write, sync) = rig.chain();
        rig.back_off();
        rig.after(PACE_NS);
        rig.step();
        same("state", rig.lane.kind(), Kind::FrameSent)?;
        same(
            "the same bytes at the same place",
            rig.hands.ops.last().copied(),
            Some(frame(&rig, 0, 41)),
        )?;
        same("tokens of its own", rig.chain() != (write, sync), true)?;
        same("charged again", rig.charged(), (82, 4))?;
        same("held while its probe flies", rig.lane.hold().is_some(), true)?;
        same("counted", rig.lane.stats().hold_probes, 1)
    }),
    ("FrameOwed { 0 }: the pace runs from the push, not from the failure", || {
        let mut rig = Rig::new();
        rig.sent();
        rig.after(PACE_NS - 1);
        rig.fail_sync(libc::ENOSPC);
        rig.back_off();
        rig.step();
        same("one nanosecond inside it", rig.lane.kind(), Kind::FrameOwed)?;
        rig.after(1);
        rig.step();
        same("a pace past the push", rig.lane.kind(), Kind::FrameSent)
    }),
    ("FrameSent, a probe's Error: the hold stands", || {
        let mut rig = Rig::new();
        rig.held();
        let since = rig.now;
        rig.back_off();
        rig.after(PACE_NS);
        rig.step();
        let hold = RootHold { cause_errno: libc::EDQUOT, since, probe_failed: true };
        same("reaped", rig.fail_sync(libc::EDQUOT), Reaped::Held(Held::ProbeFailed(hold)))?;
        same("the hold", rig.lane.hold(), Some(hold))
    }),
    ("FrameSent, a probe's Synced: Idle, the hold ends", || {
        let mut rig = Rig::new();
        let seq = rig.held();
        rig.back_off();
        rig.after(PACE_NS);
        rig.step();
        let ended = HoldEnded { cause_errno: libc::ENOSPC, length: Nanos(PACE_NS) };
        same("landed", durable_through(rig.land()), Some((1, Some(ended))))?;
        same("the hold", rig.lane.hold(), None)?;
        same("released", rig.lane.landing(seq), RootLanding::Durable)
    }),
    ("FrameOwed holds every later frame and the name barrier", || {
        let mut rig = Rig::new();
        rig.held();
        rig.command(Plain::Segments(2)).map_err(|refused| format!("{refused:?}"))?;
        same("ask", rig.lane.ask_name(DIRECTORY), Ok(()))?;
        rig.back_off();
        same("held", (rig.lane.kind(), rig.hands.ops.len()), (Kind::FrameOwed, 1))?;
        rig.after(PACE_NS);
        rig.step();
        same("the owed frame first", rig.hands.ops.last().copied(), Some(frame(&rig, 0, 41)))?;
        rig.land();
        rig.step();
        same("then the name barrier", rig.lane.kind(), Kind::NameSent)
    }),
    ("FrameOwed, a stop's settle: Closed", || {
        let mut rig = Rig::new();
        let held = rig.held();
        let hold = rig.lane.hold().ok_or("no hold")?;
        rig.command(Plain::Segments(1)).map_err(|refused| format!("{refused:?}"))?;
        same("ask", rig.lane.ask_name(DIRECTORY), Ok(()))?;
        same("settle", rig.lane.settle(), Settled::Closed(hold))?;
        same("state", rig.lane.kind(), Kind::Closed)?;
        same("counted", rig.lane.stats().closed_at_stop, 1)?;
        same("its cause stands", rig.lane.hold(), Some(hold))?;
        same("nothing was released", rig.lane.landing(held), RootLanding::Closed)?;
        rig.after(10 * PACE_NS);
        for _ in 0..=ROOT_BACKOFF_SLICES {
            rig.step();
        }
        same("Closed, a step: nothing sent", rig.hands.ops.len(), 1)?;
        same("Closed, a command", rig.command(Plain::Segments(1)), Err(RootRefused::Closed))?;
        same("Closed, an ask", rig.lane.ask_name(DIRECTORY), Err(RootRefused::Closed))?;
        same("a second settle", rig.lane.settle(), Settled::GivenUp(hold))?;
        same("no veto", rig.lane.vetoes_park(), false)
    }),
    ("Closed: each commander and the asker read their own end", || {
        let mut rig = Rig::new();
        same("no ask", rig.lane.naming(), RootNaming::Unasked)?;
        let none = rig.lane.commanded().map_err(|refused| format!("{refused:?}"))?;
        same(
            "nothing commanded: nothing to wait for",
            rig.lane.landing(none),
            RootLanding::Durable,
        )?;
        let landed = rig.sent();
        rig.land();
        let held = rig.held();
        same("commanded", rig.lane.commanded(), Ok(held))?;
        same("ask", rig.lane.ask_name(DIRECTORY), Ok(()))?;
        same("the ask waits", rig.lane.naming(), RootNaming::Waits)?;
        same("settle", matches!(rig.lane.settle(), Settled::Closed(_)), true)?;
        same("landed before", rig.lane.landing(landed), RootLanding::Durable)?;
        same("given up", rig.lane.landing(held), RootLanding::Closed)?;
        same("the ask given up", rig.lane.naming(), RootNaming::Closed)?;
        same("no watermark", rig.lane.commanded(), Err(RootRefused::Closed))
    }),
    ("A settle closes no lane with an op in flight", || {
        let mut rig = Rig::new();
        same("idle, nothing commanded", rig.lane.settle(), Settled::Clean)?;
        rig.command(Plain::Segments(1)).map_err(|refused| format!("{refused:?}"))?;
        same("a batch waits", rig.lane.settle(), Settled::Waits)?;
        rig.step();
        same(
            "a chain in flight",
            (rig.lane.settle(), rig.lane.kind()),
            (Settled::Waits, Kind::FrameSent),
        )?;
        rig.land();
        same("ask", rig.lane.ask_name(DIRECTORY), Ok(()))?;
        same("an ask waits", rig.lane.settle(), Settled::Waits)?;
        rig.step();
        same(
            "a barrier in flight",
            (rig.lane.settle(), rig.lane.kind()),
            (Settled::Waits, Kind::NameSent),
        )
    }),
    ("NameSent, Synced or Error: Idle, its asker's", || {
        let mut rig = Rig::new();
        for (result, ended) in [
            (CompletionResult::Synced, NameEnded::Named),
            (
                CompletionResult::Error { errno: libc::EIO, buf: None },
                NameEnded::Abandoned { errno: libc::EIO },
            ),
        ] {
            same("ask", rig.lane.ask_name(DIRECTORY), Ok(()))?;
            rig.step();
            same("one waits or flies", rig.lane.ask_name(DIRECTORY), Err(RootRefused::Full))?;
            let token = rig.name_token();
            same("in flight", rig.lane.naming(), RootNaming::Waits)?;
            same("reaped", rig.reap(token, result), Reaped::Name(ended))?;
            same("ended", rig.lane.naming(), RootNaming::Unasked)?;
            same("state", rig.lane.kind(), Kind::Idle)?;
        }
        same("counted", rig.lane.stats().commanded_full, 2)
    }),
    ("Any state, a completion that is no op in flight's: the assert", || {
        let witness = "no such op in flight";
        let mut idle = Rig::new();
        idle.sent();
        let (_, sync) = idle.chain();
        idle.land();
        let text = idle.reap_asserts(sync, CompletionResult::Synced);
        same("a completion twice", text.contains(witness), true)?;
        let mut sent = Rig::new();
        sent.sent();
        let (write, sync) = sent.chain();
        let other = ckpt_token(TokenClass::ManifestSync, 9);
        let text = sent.reap_asserts(other, CompletionResult::Synced);
        same("a token nobody minted", text.contains(witness), true)?;
        // The assert unwinds with the chain in flight: its lease is still the lane's.
        same("the lane as it stood", sent.lane.kind(), Kind::FrameSent)?;
        let text = sent.reap_asserts(write, CompletionResult::Synced);
        same("the write token's Synced", text.contains(witness), true)?;
        let text = sent.reap_asserts(sync, CompletionResult::Synced);
        same("the sync token ahead of the write's", text.contains(witness), true)?;
        same("the write", sent.reap(write, CompletionResult::LogWritten), Reaped::Written)?;
        let text = sent.reap_asserts(write, CompletionResult::LogWritten);
        same("the write token twice", text.contains(witness), true)?;
        let text = sent.reap_asserts(sync, CompletionResult::LogWritten);
        same("the sync token's LogWritten", text.contains(witness), true)?;
        same("nothing folded", sent.hands.folded.len(), 0)?;
        same("the chain", sent.lane.kind(), Kind::FrameSent)?;
        let mut closed = Rig::new();
        closed.held();
        closed.lane.settle();
        let text = closed.reap_asserts(sync, CompletionResult::Synced);
        same("a closed lane's", text.contains(witness), true)
    }),
    ("The ring at its cap: Full, nothing taken, no ordinal spent", || {
        let mut rig = Rig::new();
        rig.sent();
        for commanded in 2..=u64::from(ROOT_COMMANDED_MAX) {
            let seq = rig.command(Plain::Segments(1)).map_err(|refused| format!("{refused:?}"))?;
            same("ordinal", seq.edits(), commanded)?;
        }
        same("one more", rig.command(Plain::Segments(1)), Err(RootRefused::Full))?;
        same("counted", rig.lane.stats().commanded_full, 1)?;
        rig.land();
        let seq = rig.command(Plain::Segments(3)).map_err(|refused| format!("{refused:?}"))?;
        same("the next ordinal", seq.edits(), u64::from(ROOT_COMMANDED_MAX) + 3)
    }),
    ("The token sequence at its last value: the node stops", || {
        let mut rig = Rig::new();
        let Phase::Open(lane) = &mut rig.lane.phase else { return Err("no open lane".to_owned()) };
        lane.core.ops = crate::limits::ROOT_LANE_OPS_MAX - 1;
        rig.command(Plain::Segments(1)).map_err(|refused| format!("{refused:?}"))?;
        let stopped = catch_unwind(AssertUnwindSafe(|| rig.step()));
        let stop = stopped.err().and_then(|payload| payload.downcast::<RootStop>().ok());
        same("the stop", stop.map(|stop| *stop), Some(RootStop::OpsSpent))?;
        same("no op with a token used twice", rig.hands.ops.len(), 0)
    }),
    ("The root's end past a driver op's offset: the node stops", || {
        let (mut most, mut past) = (0u64, u64::MAX);
        while past - most > 1 {
            let middle = most + (past - most) / 2;
            if FileOffset::new(middle).is_ok() { most = middle } else { past = middle }
        }
        let mut rig = Rig::at(most - 40);
        rig.sent();
        let (write, sync) = rig.chain();
        rig.reap(write, CompletionResult::LogWritten);
        let stopped = catch_unwind(AssertUnwindSafe(|| rig.reap(sync, CompletionResult::Synced)));
        let stop = stopped.err().and_then(|payload| payload.downcast::<RootStop>().ok());
        same("the stop", stop.map(|stop| *stop), Some(RootStop::EndPastOffset { end_bytes: past }))
    }),
];

#[test]
fn the_lanes_table_row_by_row() {
    let red: Vec<String> = TABLE
        .iter()
        .filter_map(|(row, run)| {
            // A row that panics is red, by name, and the rows behind it still run.
            let ran = catch_unwind(run).unwrap_or_else(|_| Err("the row panicked".to_owned()));
            ran.err().map(|why| format!("{row} — {why}"))
        })
        .collect();
    assert!(
        red.is_empty(),
        "THE LANE'S TABLE, {} of {} rows red:\n{}",
        red.len(),
        TABLE.len(),
        red.join("\n")
    );
}

/// The frames a lane sends for `batches`, commanded together: each one's
/// edits, as the fold is handed them.
fn frames_of(batches: &[(Plain, RootFraming)]) -> Vec<u32> {
    let mut rig = Rig::new();
    for &(plain, framing) in batches {
        rig.framed(plain, framing).expect("room");
    }
    let mut slices = 0;
    while rig.lane.settle() != Settled::Clean {
        slices += 1;
        assert!(slices < 1_000, "the lane makes no progress at {:?}", rig.lane.kind());
        rig.step();
        if rig.lane.kind() == Kind::FrameSent {
            rig.land();
        }
    }
    rig.hands.folded.iter().map(|&(_, edits, _)| edits).collect()
}

/// A row of the content rule's table: batches commanded together, and each frame's edits.
type ContentRow = (&'static str, Vec<(Plain, RootFraming)>, Vec<u32>);

#[test]
fn a_frame_of_several_batches_holds_at_most_the_row() {
    let singles = |count: usize| vec![(Plain::Segments(1), RootFraming::Joins); count];
    let joins = |edits: u32| (Plain::Segments(edits), RootFraming::Joins);
    let drops = |objects: u32| (Plain::Drop(objects), RootFraming::Joins);
    let rows: [ContentRow; 13] = [
        ("no batch", singles(0), vec![]),
        ("1 single", singles(1), vec![1]),
        ("63 singles", singles(63), vec![63]),
        ("64 singles", singles(64), vec![64]),
        ("65 singles", singles(65), vec![64, 1]),
        ("256 singles", singles(256), vec![64, 64, 64, 64]),
        ("63 and 2", vec![joins(63), joins(2)], vec![63, 2]),
        ("a batch of 65", vec![joins(1), joins(65), joins(1)], vec![1, 65, 1]),
        ("a batch of 4,096", vec![joins(4_096), joins(1)], vec![4_096, 1]),
        ("an own", vec![(Plain::Own, RootFraming::Joins), joins(1), joins(1)], vec![1, 2]),
        ("two past the byte row together", vec![drops(400_000), drops(100_000)], vec![1, 1]),
        ("an own behind", vec![joins(1), (Plain::Own, RootFraming::Joins)], vec![1, 1]),
        (
            "a batch commanded alone",
            vec![joins(1), (Plain::Segments(1), RootFraming::Alone), joins(1), joins(1)],
            vec![1, 1, 2],
        ),
    ];
    for (row, batches, frames) in rows {
        assert_eq!(frames_of(&batches), frames, "A FRAME OF SEVERAL BATCHES PASSED THE ROW: {row}");
    }
    assert_eq!(BatchEdits::new(0), None);
    assert!(BatchEdits::new(4_096).is_some());
    assert_eq!(BatchEdits::new(4_097), None);
}

#[test]
fn an_errno_has_one_class() {
    for errno in [libc::ENOSPC, libc::EDQUOT] {
        assert_eq!(RootFault::of(errno), RootFault::Space, "errno {errno}");
    }
    let stops = [
        libc::EIO,
        libc::EBADF,
        libc::EINVAL,
        libc::EROFS,
        libc::EINTR,
        libc::EAGAIN,
        libc::ENOMEM,
        libc::ECANCELED,
        0,
        -1,
        i32::MAX,
    ];
    for errno in stops {
        let class = RootFault::of(errno);
        assert_eq!(class, RootFault::Stop, "AN ERRNO OUTSIDE THE SPACE CLASS HOLDS: {errno}");
    }
}

#[test]
fn the_pace_is_twice_a_probes_charge_at_the_class_rate() {
    let rate = |share: u64, denominator: u64| {
        let term = |value| NonZeroU64::new(value).expect("a term of 1 or more");
        Some(AxisRate { share: term(share), numerator: term(1), denominator: term(denominator) })
    };
    let ms = |frame_bytes: u32, rates: RootRates| hold_pace(frame_bytes, rates).0 / 1_000_000;
    assert_eq!(ms(ROOT_FRAME_BYTES_MAX, NO_RATES), 1_000, "no axis budgeted");
    // A share of 14 MB a second at a seventh: a megabyte is half a second of the rate.
    let bytes = |frame_bytes| ms(frame_bytes, RootRates { bytes: rate(14_000_000, 7), ops: None });
    assert_eq!(bytes(999_999), 1_000);
    assert_eq!(bytes(1_000_000), 1_000);
    assert_eq!(bytes(1_000_001), 1_001);
    assert_eq!(bytes(ROOT_FRAME_BYTES_MAX), 4_195);
    // Two ops at a fortieth of the share: 160 ops a second is the floor's rate.
    let ops = |share| ms(41, RootRates { bytes: None, ops: rate(share, 40) });
    assert_eq!([ops(161), ops(160), ops(159), ops(1)], [1_000, 1_000, 1_007, 160_000]);
    let both = RootRates { bytes: rate(14_000_000, 7), ops: rate(1, 40) };
    assert_eq!(ms(ROOT_FRAME_BYTES_MAX, both), 160_000, "the greater axis");
    let never = RootRates { bytes: rate(1, u64::MAX), ops: None };
    assert_eq!(hold_pace(ROOT_FRAME_BYTES_MAX, never), Nanos(u64::MAX), "saturating");
}

/// The reference: the table over plain values, with no `Building` (a batch
/// here is under a slice) and no code of the lane's.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Reference {
    Idle,
    FrameSent {
        batches: usize,
        bytes: u32,
        /// Whether the write token ended, and its errno.
        wrote: bool,
        errno: Option<i32>,
        pushed: u64,
        hold: Option<RootHold>,
    },
    FrameOwed {
        batches: usize,
        bytes: u32,
        slices: u32,
        pushed: u64,
        hold: RootHold,
    },
    NameSent,
    Closed(RootHold),
    Stopped,
}

#[derive(Default)]
struct Plainly {
    /// Each commanded batch: its ordinal, its edits, alone, its bytes.
    ring: Vec<(u64, u32, bool, u32)>,
    name: bool,
    last_frame: bool,
    end: u64,
    commanded: u64,
    durable: u64,
    charged: (u64, u64),
    pushes: usize,
    /// Steps of a held frame that the pace alone held back.
    paced: u64,
    stats: RootLaneStats,
}

impl Plainly {
    fn push_frame(&mut self, bytes: u32) {
        self.charged = (self.charged.0 + u64::from(bytes), self.charged.1 + 2);
        self.pushes += 1;
    }

    fn step(&mut self, state: Reference, now: u64) -> Reference {
        match state {
            Reference::Idle if !self.ring.is_empty() && (!self.name || !self.last_frame) => {
                let (mut batches, mut edits, mut bytes) = (1, self.ring[0].1, 28 + self.ring[0].3);
                while !self.ring[0].2 && batches < self.ring.len() {
                    let (_, more, alone, length) = self.ring[batches];
                    if alone || edits + more > 64 {
                        break;
                    }
                    (batches, edits, bytes) = (batches + 1, edits + more, bytes + length);
                }
                self.push_frame(bytes);
                self.last_frame = true;
                let (wrote, errno) = (false, None);
                Reference::FrameSent { batches, bytes, wrote, errno, pushed: now, hold: None }
            }
            Reference::Idle if self.name => {
                self.name = false;
                self.last_frame = false;
                self.charged.1 += 1;
                self.pushes += 1;
                Reference::NameSent
            }
            Reference::FrameOwed { batches, bytes, slices, pushed, hold } if slices > 0 => {
                Reference::FrameOwed { batches, bytes, slices: slices - 1, pushed, hold }
            }
            Reference::FrameOwed { batches, bytes, pushed, hold, .. }
                if now - pushed >= PACE_NS =>
            {
                self.push_frame(bytes);
                self.stats.hold_probes += 1;
                let (wrote, errno, hold) = (false, None, Some(hold));
                Reference::FrameSent { batches, bytes, wrote, errno, pushed: now, hold }
            }
            held @ Reference::FrameOwed { .. } => {
                self.paced += 1;
                held
            }
            other => other,
        }
    }

    /// The sync token's completion over a chain whose errno is `errno`.
    fn ended(&mut self, state: Reference, sync: Option<i32>, now: u64) -> Reference {
        let Reference::FrameSent { batches, bytes, wrote: true, errno, pushed, hold } = state
        else {
            panic!("the reference ends a chain only in flight")
        };
        match errno.or(sync) {
            None => {
                self.end += u64::from(bytes);
                self.durable = self.ring[batches - 1].0;
                self.ring.drain(..batches);
                Reference::Idle
            }
            Some(errno) => {
                self.stats.barrier_failed += 1;
                if errno != libc::ENOSPC && errno != libc::EDQUOT {
                    return Reference::Stopped;
                }
                let hold = match hold {
                    None => RootHold { cause_errno: errno, since: Nanos(now), probe_failed: false },
                    Some(hold) => RootHold { cause_errno: errno, probe_failed: true, ..hold },
                };
                Reference::FrameOwed { batches, bytes, slices: 64, pushed, hold }
            }
        }
    }
}

fn kind_of(state: &Reference) -> Kind {
    match state {
        Reference::Idle => Kind::Idle,
        Reference::FrameSent { .. } => Kind::FrameSent,
        Reference::FrameOwed { .. } => Kind::FrameOwed,
        Reference::NameSent => Kind::NameSent,
        Reference::Closed(_) => Kind::Closed,
        Reference::Stopped => Kind::Stopped,
    }
}

/// One seed: `events` random commands, asks, steps, completions, faults and
/// settles, the lane and the reference compared after each. Answers the
/// chains that failed, so the test can say its faults were reached.
fn one_seed(seed: u64, events: u32) -> (RootLaneStats, u64) {
    let mut rng = SplitMix64::new(seed);
    let (mut rig, mut plain, mut state) = (Rig::new(), Plainly::default(), Reference::Idle);
    let mut taken: Vec<RootSeq> = Vec::new();
    // Over the slow clock the back-off's 64 slices end inside the pace, so the pace binds.
    let clock = if rng.next_below(2) == 0 {
        [0, 1_000_000, 400_000_000, 2_000_000_000]
    } else {
        [0, 1_000_000, 10_000_000, 30_000_000]
    };
    let errnos = [libc::ENOSPC, libc::EDQUOT, libc::ENOSPC, libc::EDQUOT, libc::ENOSPC, libc::EIO];
    for event in 0..events {
        let at = format!("seed {seed:#x} event {event}");
        let open = !matches!(state, Reference::Closed(_) | Reference::Stopped);
        match rng.next_below(10) {
            0..=2 => {
                let edits = [1, 1, 1, 2, 31, 33, 63, 64, 65, 200][rng.next_below(10) as usize];
                let (batch, alone) = match rng.next_below(12) {
                    0 => (Plain::Own, true),
                    1 => (Plain::Segments(edits), true),
                    _ => (Plain::Segments(edits), false),
                };
                let framing = if alone && batch != Plain::Own {
                    RootFraming::Alone
                } else {
                    RootFraming::Joins
                };
                let want = if !open {
                    Err(RootRefused::Closed)
                } else if plain.ring.len() == ROOT_COMMANDED_MAX as usize {
                    plain.stats.commanded_full += 1;
                    Err(RootRefused::Full)
                } else {
                    plain.commanded += u64::from(batch.edits());
                    plain.ring.push((plain.commanded, batch.edits(), alone, batch.bytes()));
                    Ok(plain.commanded)
                };
                let got = rig.framed(batch, framing);
                assert_eq!(got.map(RootSeq::edits), want, "{at}: a command");
                taken.extend(got);
            }
            3 => {
                let want = if !open {
                    Err(RootRefused::Closed)
                } else if plain.name || state == Reference::NameSent {
                    plain.stats.commanded_full += 1;
                    Err(RootRefused::Full)
                } else {
                    plain.name = true;
                    Ok(())
                };
                assert_eq!(rig.lane.ask_name(DIRECTORY), want, "{at}: an ask");
            }
            4..=6 => {
                rig.after(clock[rng.next_below(4) as usize]);
                state = plain.step(state, rig.now.0);
                rig.step();
            }
            7..=8 => match state.clone() {
                Reference::FrameSent { batches, bytes, wrote, errno, pushed, hold } => {
                    let (write, sync) = rig.chain();
                    let fault =
                        (rng.next_below(3) == 0).then(|| errnos[rng.next_below(6) as usize]);
                    if !wrote {
                        let (result, want) = match fault {
                            Some(errno) => {
                                (CompletionResult::Error { errno, buf: None }, Reaped::WriteFailed)
                            }
                            None => (CompletionResult::LogWritten, Reaped::Written),
                        };
                        plain.stats.write_failed += u64::from(fault.is_some());
                        let (wrote, errno) = (true, fault);
                        state = Reference::FrameSent { batches, bytes, wrote, errno, pushed, hold };
                        assert_eq!(rig.reap(write, result), want, "{at}: the write token");
                        continue;
                    }
                    state = plain.ended(state, fault, rig.now.0);
                    let result = match fault {
                        Some(errno) => CompletionResult::Error { errno, buf: None },
                        None => CompletionResult::Synced,
                    };
                    if state == Reference::Stopped {
                        let errno = errno.or(fault).expect("a stop has its errno");
                        let stop = RootStop::Chain { offset_bytes: plain.end, errno };
                        assert_eq!(
                            rig.reap_stops(sync, fault.unwrap_or(0)),
                            Ok(stop),
                            "{at}: a stop"
                        );
                        continue;
                    }
                    let want = match (&state, hold) {
                        (Reference::Idle, hold) => {
                            let length = |hold: RootHold| Nanos(rig.now.0 - hold.since.0);
                            let ended = hold.map(|hold| HoldEnded {
                                cause_errno: hold.cause_errno,
                                length: length(hold),
                            });
                            Ok((plain.durable, ended))
                        }
                        (Reference::FrameOwed { hold, .. }, None) => Err(Held::Began(*hold)),
                        (Reference::FrameOwed { hold, .. }, Some(_)) => {
                            Err(Held::ProbeFailed(*hold))
                        }
                        (other, _) => panic!("{at}: the reference left a chain at {other:?}"),
                    };
                    let reaped = rig.reap(sync, result);
                    let got = match reaped {
                        Reaped::Held(held) => Err(held),
                        Reaped::Landed { .. }
                        | Reaped::Written
                        | Reaped::WriteFailed
                        | Reaped::Name(_) => Ok(durable_through(reaped).expect("a landing")),
                    };
                    assert_eq!(got, want, "{at}: the sync token");
                }
                Reference::NameSent => {
                    state = Reference::Idle;
                    let reaped = rig.reap(rig.name_token(), CompletionResult::Synced);
                    assert_eq!(reaped, Reaped::Name(NameEnded::Named), "{at}: the name barrier");
                }
                Reference::Idle
                | Reference::FrameOwed { .. }
                | Reference::Closed(_)
                | Reference::Stopped => {}
            },
            // A stop's settle; over a hold it is rare, so that probes are reached.
            _ if matches!(state, Reference::FrameOwed { .. }) && rng.next_below(60) != 0 => {}
            _ => {
                let want = match &state {
                    Reference::Idle if plain.ring.is_empty() && !plain.name => Settled::Clean,
                    Reference::FrameOwed { hold, .. } => {
                        plain.stats.closed_at_stop += 1;
                        plain.ring.clear();
                        plain.name = false;
                        Settled::Closed(*hold)
                    }
                    Reference::Closed(hold) => Settled::GivenUp(*hold),
                    Reference::Idle
                    | Reference::FrameSent { .. }
                    | Reference::NameSent
                    | Reference::Stopped => Settled::Waits,
                };
                if let Settled::Closed(hold) = want {
                    state = Reference::Closed(hold);
                }
                assert_eq!(rig.lane.settle(), want, "{at}: a settle");
            }
        }
        assert_eq!(rig.lane.kind(), kind_of(&state), "{at}: the state");
        let hold = match &state {
            Reference::FrameSent { hold, .. } => *hold,
            Reference::FrameOwed { hold, .. } | Reference::Closed(hold) => Some(*hold),
            Reference::Idle | Reference::NameSent | Reference::Stopped => None,
        };
        assert_eq!(rig.lane.hold(), hold, "{at}: the hold");
        for &seq in taken.iter().rev().take(70) {
            let want = match &state {
                Reference::Stopped => RootLanding::Waits,
                _ if seq.edits() <= plain.durable => RootLanding::Durable,
                Reference::Closed(_) => RootLanding::Closed,
                _ => RootLanding::Waits,
            };
            assert_eq!(rig.lane.landing(seq), want, "{at}: a commander's read");
        }
        assert_eq!(rig.charged(), plain.charged, "{at}: the charge");
        assert_eq!(rig.hands.ops.len(), plain.pushes, "{at}: the pushes");
        assert_eq!(rig.lane.stats(), plain.stats, "{at}: the counters");
        if let (
            Reference::FrameSent { bytes, .. },
            Some(&Op::Frame { offset, bytes: pushed, .. }),
        ) = (&state, rig.hands.ops.last())
        {
            assert_eq!((offset, pushed), (plain.end, *bytes), "{at}: the frame in flight");
        }
        let landed: u64 = rig.hands.folded.iter().map(|&(_, _, bytes)| u64::from(bytes)).sum();
        assert_eq!(landed, plain.end, "{at}: the root's end is what landed");
    }
    (plain.stats, plain.paced)
}

#[test]
fn random_orders_of_completions_and_faults_agree_with_a_plain_reference() {
    let (mut failed, mut probes, mut closed, mut paced) = (0, 0, 0, 0);
    for seed in 0..256u64 {
        let (stats, held_back) = one_seed(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), 1_500);
        failed += stats.barrier_failed;
        probes += stats.hold_probes;
        closed += stats.closed_at_stop;
        paced += held_back;
    }
    let reached = failed > 256 && probes > 64 && closed > 8 && paced > 256;
    assert!(
        reached,
        "VACUOUS: {failed} chains failed, {probes} probes, {closed} closed, {paced} steps paced"
    );
}
