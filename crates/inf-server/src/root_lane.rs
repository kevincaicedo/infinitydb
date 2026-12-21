//! The root lane: the one issuer of a cell's ops of token class
//! `ManifestSync`, one in flight (ADR-0225 D5). A frame reaches the root
//! as one driver chain, a `LogWrite` at the root's end with a linked
//! `Fdatasync`; the `.ick`'s name barrier asks the same lane.
//!
//! | State | Event | Next |
//! |---|---|---|
//! | `Idle` | step; a batch waits; its turn | `Building`, stepped in the same slice |
//! | `Idle` | step; a name barrier waits; its turn | `NameSent`: pushed, charged 1 op |
//! | `Building` | step | `Building`; `FrameSent` once whole, its chain pushed |
//! | `FrameSent` | the write token ends | `FrameSent`: an errno is counted and kept |
//! | `FrameSent` | `Synced`, no errno kept | `Idle`: the landing |
//! | `FrameSent` | the chain ends in the space class | `FrameOwed { 64 }`: the hold |
//! | `FrameSent` | the chain ends in any other errno | none: the node stops |
//! | `FrameOwed { n }` | step; n above 0, or inside the pace | `FrameOwed { n − 1 }`, 0 at least |
//! | `FrameOwed { 0 }` | step; the pace has passed | `FrameSent`: the probe |
//! | `FrameOwed` | a stop's settle | `Closed` |
//! | `NameSent` | its token ends | `Idle`: named or abandoned, its asker's |
//! | `Closed` | step, command, ask | `Closed`: `RootRefused::Closed` |
//! | any | a completion that is no op in flight's | a release assert, the state unmoved |
//!
//! "Its turn": no op of the other kind waits, or the other kind was sent
//! last. A frame's content is the head batch, then each next one commanded
//! before the frame was opened while the frame holds at most
//! `ROOT_EDITS_IN_FLIGHT` edits; a batch above the row, an `own` and a
//! batch commanded `Alone` are each a frame alone. A build encodes at most
//! `ROOT_BUILD_BYTES_SLICE` a slice. A chain is charged its bytes and 2
//! ops at each push, a probe again. The chain's errno is the write
//! token's when the write failed, else the sync token's, and the write
//! token ends first: the driver's order for a linked pair. A landing folds
//! the frame, moves the root's end, mints `RootDurable` and ends a hold. A
//! probe pushes the same lease at the same offset. `Closed` drops the
//! lease, every commanded batch and a waiting ask, and releases nothing.
//!
//! The invariants, each held by a type but the third:
//!
//! - One op of the class is in flight: a sent state holds one op, and its
//!   one constructor pushes it.
//! - The durable edits are a prefix of the commanded ones: only `Idle`
//!   opens a frame, and `FrameOwed` owns its lease and builds no other.
//! - A batch is in one frame, and a frame of several batches holds at most
//!   the row: the content rule, with a release assert at the seal.
//! - Every op is charged to `Checkpoint` and none is offered: `RootCharge`
//!   has one method, called by the constructor that pushes.
//! - A landing is known only from the sync token's `Synced`:
//!   `RootDurable`'s one constructor, over a chain with no errno kept.
//! - A failure outside the space class sends nothing more: the arm's call
//!   returns `!`.
//! - A held frame is pushed at most once a pace: a probe is pushed only
//!   from a `DueFrame`, which the pace's test alone builds.
//! - A closed lane sends and takes nothing: `Closed` holds no lease and no
//!   ring.

mod chain;
mod fault;
mod ring;
#[cfg(test)]
#[path = "root_lane_tests.rs"]
mod root_lane_tests;

use std::os::fd::RawFd;
use std::rc::Rc;

use inf_foundation::FileOffset;
use inf_foundation::bounded::{CapCensus, CapError};
use inf_foundation::time::Nanos;
use inf_log::root::{
    PastFrame, ROOT_FRAME_HEADER_BYTES, RootBatch, RootBufferRefused, RootEpoch, RootFrame,
    RootFrameBuffer, RootFrameBuilder,
};
use inf_runtime::{
    Completion, CompletionResult, CompletionToken, DeviceBudget, IoClass, IoOp, TokenClass,
};

use chain::{
    ChainEnd, ChainRead, ChainTokens, FrameOwed, FrameSent, NameSent, OwedStep, RootTarget,
    SealedFrame, SyncEnded,
};
pub(crate) use chain::{Held, RootDurable};
pub(crate) use fault::{RootFault, RootHold, RootRates};
pub(crate) use ring::{BatchEdits, RootFraming, RootRefused, RootSeq, RootUntaken};
use ring::{CommandRing, Commanded};

use crate::ckpt::ckpt_token;
use crate::limits::{ROOT_BUILD_BYTES_SLICE, ROOT_EDITS_IN_FLIGHT, ROOT_LANE_OPS_MAX};

/// The cell's side of a fix: the edits a descriptor commands, built when
/// the frame's content is fixed and never held commanded.
pub(crate) trait RootFix<D> {
    /// Builds the batch `descriptor` commands, its lists and its stated
    /// fields read now, and hands it to `take`. A batch that does not join
    /// the frame is asked again for the next one.
    fn batch<R>(&mut self, descriptor: &D, take: impl FnOnce(&RootBatch<'_>) -> R) -> R;
}

/// What the lane does outside itself, each injected.
pub(crate) trait RootHands {
    /// Queues one driver op.
    fn push(&mut self, op: IoOp);
    /// A frame landed: the fold takes the frame the encoder took, before
    /// its lease is freed.
    fn landed(&mut self, frame: &RootFrame<'_>);
    /// Ends the process, exit 3, its line naming the root and `stop`.
    fn stop(&mut self, stop: &RootStop) -> !;
}

/// Why the lane stops its node: a fail-stop, never a state it leaves.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum RootStop {
    /// A chain failed outside the space class.
    Chain { offset_bytes: u64, errno: i32 },
    /// The lane's token sequence is spent: no token is used twice.
    OpsSpent,
    /// The root's end passed the largest offset a driver op carries.
    EndPastOffset { end_bytes: u64 },
}

/// The lane's view of the device budget: one method, which charges
/// `Checkpoint`. The lane cannot offer, so no root op is ever deferred.
pub(crate) struct RootCharge<'a> {
    budget: &'a mut DeviceBudget,
}

impl<'a> RootCharge<'a> {
    pub(crate) fn new(budget: &'a mut DeviceBudget) -> RootCharge<'a> {
        RootCharge { budget }
    }

    fn charge(&mut self, bytes: u64, ops: u64) {
        self.budget.charge(IoClass::Checkpoint, bytes, ops);
    }
}

/// What a MAINTAIN slice hands the lane's step: the loop clock's time,
/// `Checkpoint`'s rate on each axis, the charge and the hands.
pub(crate) struct RootSlice<'a, 'b, H> {
    pub(crate) now: Nanos,
    pub(crate) rates: RootRates,
    pub(crate) charge: &'a mut RootCharge<'b>,
    pub(crate) hands: &'a mut H,
}

/// The lane's counters, a cell.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub(crate) struct RootLaneStats {
    /// Write tokens that ended in an error.
    pub(crate) write_failed: u64,
    /// Chains that failed, in either class.
    pub(crate) barrier_failed: u64,
    /// Pushes of a held frame after its first.
    pub(crate) hold_probes: u64,
    /// Held lanes a stop's settle closed.
    pub(crate) closed_at_stop: u64,
    /// Commands and asks refused `Full`.
    pub(crate) commanded_full: u64,
}

/// What a completion did.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum Reaped {
    /// The write token's `LogWritten`: the chain goes on.
    Written,
    /// The write token's error, counted and kept: the sync token ends the
    /// chain.
    WriteFailed,
    /// A frame landed; `hold_ended` where its push was a probe.
    Landed { durable: RootDurable, hold_ended: Option<HoldEnded> },
    /// A chain failed for space: the frame is owed.
    Held(Held),
    /// The name barrier ended: its asker's to take.
    Name(NameEnded),
}

/// A hold's end: a probe landed.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) struct HoldEnded {
    pub(crate) cause_errno: i32,
    /// From the first failure to the landing, by the loop clock.
    pub(crate) length: Nanos,
}

/// How the name barrier ended.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum NameEnded {
    /// Its directory's barrier landed.
    Named,
    /// It failed, whatever its errno: abandoned and never asked again.
    Abandoned { errno: i32 },
}

/// A stop's read of the lane at its settle.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum Settled {
    /// `Idle`, with nothing commanded and no ask waiting.
    Clean,
    /// An op is in flight, a frame is being built, or a batch or an ask
    /// waits.
    Waits,
    /// The lane was held and closed in this step, with the hold's cause.
    Closed(RootHold),
    /// The lane closed at an earlier step.
    GivenUp(RootHold),
}

/// A commander's read of its batch.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum RootLanding {
    Durable,
    Waits,
    /// The lane closed over the batch: it was not sent, and nothing was
    /// released for it.
    Closed,
}

/// The asker's read of its name barrier, as [`RootLanding`] is a commander's
/// of its batch.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum RootNaming {
    /// No barrier is asked: none was, or `Reaped::Name` ended it.
    Unasked,
    /// Asked, or in flight: `Reaped::Name` ends it.
    Waits,
    /// The lane closed, and an ask that waited was not sent: no
    /// `Reaped::Name` follows.
    Closed,
}

/// The lane could not be built: a cell that cannot hold one frame and its
/// ring does not start.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum RootLaneRefused {
    Buffer(RootBufferRefused),
    Ring(CapError),
}

/// The kind of op sent last.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Sent {
    Frame,
    Name,
}

/// A frame being built: opened at the root's end, its content the head
/// `candidates` of the ring at most.
#[derive(Debug)]
struct Building {
    builder: RootFrameBuilder,
    candidates: u32,
    batches: u32,
    edits: u32,
    through: RootSeq,
    alone: bool,
}

/// What a batch did at the frame being built.
enum Joined {
    In { bytes: u32 },
    NextSlice,
    NextFrame,
}

impl Building {
    /// The content rule and the slice's row, then the checked encoder.
    fn join(&mut self, batch: &RootBatch<'_>, slice_bytes: u32) -> Joined {
        let edits = u32::try_from(batch.edits().len()).unwrap_or(u32::MAX);
        let bytes = batch.frame_bytes().saturating_sub(ROOT_FRAME_HEADER_BYTES);
        if self.batches > 0 && self.edits.saturating_add(edits) > edits_in_flight_max() {
            return Joined::NextFrame;
        }
        if slice_bytes > 0 && slice_bytes.saturating_add(bytes) > ROOT_BUILD_BYTES_SLICE {
            return Joined::NextSlice;
        }
        match self.builder.append(batch) {
            Ok(()) => {
                self.batches += 1;
                self.edits = self.edits.saturating_add(edits);
                Joined::In { bytes }
            }
            // The frame with the batch would pass a row, or hold an `own`
            // beside another edit: the batch heads the next frame.
            Err(
                PastFrame::Empty
                | PastFrame::Edits { .. }
                | PastFrame::Bytes { .. }
                | PastFrame::OwnNotAlone,
            ) => Joined::NextFrame,
        }
    }
}

/// The content rule's row; the canary coalesces past it.
fn edits_in_flight_max() -> u32 {
    if cfg!(inf_canary_root_lane_coalesce_past) { u32::MAX } else { ROOT_EDITS_IN_FLIGHT }
}

enum State {
    Idle(RootFrameBuffer),
    Building(Building),
    FrameSent(FrameSent),
    FrameOwed(FrameOwed),
    NameSent(NameSent),
}

/// What every state of an open lane shares.
struct LaneCore<D> {
    ring: CommandRing<D>,
    /// The `.ick`'s directory, asked and not sent.
    name: Option<RawFd>,
    last: Sent,
    root: RawFd,
    /// Where the next frame is written: past every frame that landed.
    end: FileOffset,
    epoch: RootEpoch,
    /// Tokens minted: the lane's one sequence.
    ops: u64,
    durable: Option<RootDurable>,
}

struct OpenLane<D> {
    state: State,
    core: LaneCore<D>,
}

/// A lane closed at a stop's settle: the hold's cause stands to the
/// process's end, and what landed before stays durable.
#[derive(Copy, Clone)]
struct ClosedLane {
    hold: RootHold,
    durable: Option<RootDurable>,
}

enum Phase<D> {
    Open(OpenLane<D>),
    Closed(ClosedLane),
    /// The node is stopping: nothing is sent, taken or released. A step
    /// that diverges leaves the lane here.
    Stopped,
}

/// A cell's root lane. `D` is the cell's descriptor of a commanded batch.
pub(crate) struct RootLane<D> {
    phase: Phase<D>,
    stats: RootLaneStats,
}

impl<D> RootLane<D> {
    /// An idle lane over the root's file, whose end the open left at
    /// `end`, in the life whose `own` states `epoch`. The buffer and the
    /// ring are reserved whole here.
    pub(crate) fn new(
        root: RawFd,
        end: FileOffset,
        epoch: RootEpoch,
        census: &Rc<CapCensus>,
    ) -> Result<RootLane<D>, RootLaneRefused> {
        let buffer = RootFrameBuffer::reserve().map_err(RootLaneRefused::Buffer)?;
        let ring = CommandRing::new(census).map_err(RootLaneRefused::Ring)?;
        let core = LaneCore {
            ring,
            name: None,
            last: Sent::Name,
            root,
            end,
            epoch,
            ops: 0,
            durable: None,
        };
        Ok(RootLane {
            phase: Phase::Open(OpenLane { state: State::Idle(buffer), core }),
            stats: RootLaneStats::default(),
        })
    }

    /// Commands a batch: the lane's from here, never withdrawn, sent
    /// behind every batch commanded before it. One not taken comes back.
    pub(crate) fn command(
        &mut self,
        edits: BatchEdits,
        framing: RootFraming,
        descriptor: D,
    ) -> Result<RootSeq, RootUntaken<D>> {
        let taken = match &mut self.phase {
            Phase::Open(lane) => lane.core.ring.command(edits, framing, descriptor),
            Phase::Closed(_) | Phase::Stopped => {
                Err(RootUntaken { why: RootRefused::Closed, descriptor })
            }
        };
        self.count_full(taken.as_ref().err().map(|untaken| untaken.why));
        taken
    }

    /// The ordinal of the last edit commanded: `Durable` at
    /// [`landing`](Self::landing) is a root durable through every edit
    /// commanded before this read, at once where none was in this life.
    pub(crate) fn commanded(&self) -> Result<RootSeq, RootRefused> {
        match &self.phase {
            Phase::Open(lane) => Ok(lane.core.ring.commanded()),
            Phase::Closed(_) | Phase::Stopped => Err(RootRefused::Closed),
        }
    }

    /// Asks the name barrier on the `.ick`'s `directory`. One ask waits or
    /// is in flight; its end is `Reaped::Name`.
    pub(crate) fn ask_name(&mut self, directory: RawFd) -> Result<(), RootRefused> {
        let taken = match &mut self.phase {
            Phase::Open(OpenLane { state: State::NameSent(_), .. }) => Err(RootRefused::Full),
            Phase::Open(lane) if lane.core.name.is_some() => Err(RootRefused::Full),
            Phase::Open(lane) => {
                lane.core.name = Some(directory);
                Ok(())
            }
            Phase::Closed(_) | Phase::Stopped => Err(RootRefused::Closed),
        };
        self.count_full(taken.err());
        taken
    }

    fn count_full(&mut self, refused: Option<RootRefused>) {
        if refused == Some(RootRefused::Full) {
            self.stats.commanded_full += 1;
        }
    }

    /// One MAINTAIN slice of the lane.
    pub(crate) fn step<H: RootHands>(
        &mut self,
        slice: &mut RootSlice<'_, '_, H>,
        fix: &mut impl RootFix<D>,
    ) {
        self.phase = match std::mem::replace(&mut self.phase, Phase::Stopped) {
            Phase::Open(lane) => Phase::Open(lane.step(slice, fix, &mut self.stats)),
            Phase::Closed(closed) => Phase::Closed(closed),
            Phase::Stopped => Phase::Stopped,
        };
    }

    /// REAP: a completion of the root's class, at the loop clock's `now`.
    ///
    /// # Panics
    /// Where the token is no op in flight's: a second issuer of the class.
    pub(crate) fn reap<H: RootHands>(
        &mut self,
        completion: &Completion,
        now: Nanos,
        hands: &mut H,
    ) -> Reaped {
        // Read in place: the assert unwinds with the chain in flight still the plane's. A
        // state taken by value first is a local of this frame, whose unwind frees the bytes
        // the kernel reads before the process ends.
        let ended = match &mut self.phase {
            Phase::Open(lane) => match lane.read(completion, &mut self.stats) {
                OpRead::GoesOn(reaped) => return reaped,
                OpRead::Ended(ended) => ended,
            },
            Phase::Closed(_) | Phase::Stopped => foreign(completion.token),
        };
        let (phase, reaped) = match std::mem::replace(&mut self.phase, Phase::Stopped) {
            Phase::Open(lane) => lane.ended(ended, completion.token, now, hands, &mut self.stats),
            Phase::Closed(_) | Phase::Stopped => foreign(completion.token),
        };
        self.phase = phase;
        reaped
    }

    /// A stop's read at its settle, every state named: a held lane closes
    /// in this step, and no lane closes with an op in flight.
    pub(crate) fn settle(&mut self) -> Settled {
        let (phase, settled) = match std::mem::replace(&mut self.phase, Phase::Stopped) {
            Phase::Open(OpenLane { state: State::FrameOwed(owed), core }) => {
                let hold = owed.close();
                self.stats.closed_at_stop += 1;
                (Phase::Closed(ClosedLane { hold, durable: core.durable }), Settled::Closed(hold))
            }
            Phase::Open(lane) => {
                let clean = matches!(lane.state, State::Idle(_)) && !lane.core.waits();
                (Phase::Open(lane), if clean { Settled::Clean } else { Settled::Waits })
            }
            Phase::Closed(closed) => (Phase::Closed(closed), Settled::GivenUp(closed.hold)),
            Phase::Stopped => (Phase::Stopped, Settled::Waits),
        };
        self.phase = phase;
        settled
    }

    /// Whether the root is durable through `seq`: the batch of that ordinal
    /// and every one commanded before it.
    pub(crate) fn landing(&self, seq: RootSeq) -> RootLanding {
        let (durable, not_yet) = match &self.phase {
            Phase::Open(lane) => (lane.core.durable, RootLanding::Waits),
            Phase::Closed(closed) => (closed.durable, RootLanding::Closed),
            Phase::Stopped => return RootLanding::Waits,
        };
        let covered = durable.map_or(seq == RootSeq::NONE, |durable| durable.covers(seq));
        if covered { RootLanding::Durable } else { not_yet }
    }

    /// The asker's read of its name barrier.
    pub(crate) fn naming(&self) -> RootNaming {
        match &self.phase {
            Phase::Open(OpenLane { state: State::NameSent(_), .. }) => RootNaming::Waits,
            Phase::Open(lane) if lane.core.name.is_some() => RootNaming::Waits,
            Phase::Open(_) => RootNaming::Unasked,
            Phase::Closed(_) => RootNaming::Closed,
            Phase::Stopped => RootNaming::Waits,
        }
    }

    /// The park veto's term: the lane's next step waits for no completion.
    pub(crate) fn vetoes_park(&self) -> bool {
        match &self.phase {
            Phase::Open(lane) => match &lane.state {
                State::Idle(_) => lane.core.waits(),
                State::Building(_) => true,
                State::FrameSent(_) | State::FrameOwed(_) | State::NameSent(_) => false,
            },
            Phase::Closed(_) | Phase::Stopped => false,
        }
    }

    /// The space hold, while a frame is owed or its probe is in flight,
    /// and for a closed lane's life.
    pub(crate) fn hold(&self) -> Option<RootHold> {
        match &self.phase {
            Phase::Open(lane) => match &lane.state {
                State::FrameSent(sent) => sent.hold(),
                State::FrameOwed(owed) => Some(owed.hold()),
                State::Idle(_) | State::Building(_) | State::NameSent(_) => None,
            },
            Phase::Closed(closed) => Some(closed.hold),
            Phase::Stopped => None,
        }
    }

    pub(crate) fn stats(&self) -> RootLaneStats {
        self.stats
    }
}

impl<D> OpenLane<D> {
    fn step<H: RootHands>(
        mut self,
        slice: &mut RootSlice<'_, '_, H>,
        fix: &mut impl RootFix<D>,
        stats: &mut RootLaneStats,
    ) -> OpenLane<D> {
        self.state = match self.state {
            State::Idle(buffer) => self.core.idle(buffer, slice, fix),
            State::Building(building) => self.core.build(building, slice, fix),
            State::FrameOwed(owed) => self.core.owed(owed, slice, stats),
            // A sent state's next step is its completion's.
            State::FrameSent(sent) => State::FrameSent(sent),
            State::NameSent(sent) => State::NameSent(sent),
        };
        self
    }

    /// Reads a completion against the op in flight, which stays the lane's.
    fn read(&mut self, completion: &Completion, stats: &mut RootLaneStats) -> OpRead {
        let token = completion.token;
        let event = OpEvent::of(&completion.result);
        match &mut self.state {
            State::FrameSent(sent) => match sent.read(token, event) {
                ChainRead::Written => OpRead::GoesOn(Reaped::Written),
                ChainRead::WriteFailed => {
                    stats.write_failed += 1;
                    OpRead::GoesOn(Reaped::WriteFailed)
                }
                ChainRead::Ended(sync) => OpRead::Ended(OpEnded::Chain(sync)),
                ChainRead::Foreign => foreign(token),
            },
            State::NameSent(sent) if sent.is(token) => match event {
                Some(OpEvent::Synced) => OpRead::Ended(OpEnded::Name(NameEnded::Named)),
                Some(OpEvent::Failed(errno)) => {
                    OpRead::Ended(OpEnded::Name(NameEnded::Abandoned { errno }))
                }
                Some(OpEvent::Written) | None => foreign(token),
            },
            State::Idle(_) | State::Building(_) | State::FrameOwed(_) | State::NameSent(_) => {
                foreign(token)
            }
        }
    }

    /// The op in flight ended: nothing of it is the kernel's.
    fn ended<H: RootHands>(
        mut self,
        ended: OpEnded,
        token: CompletionToken,
        now: Nanos,
        hands: &mut H,
        stats: &mut RootLaneStats,
    ) -> (Phase<D>, Reaped) {
        let (state, reaped) = match (self.state, ended) {
            (State::FrameSent(sent), OpEnded::Chain(sync)) => {
                self.core.chain_ended(sent.ended(sync), now, hands, stats)
            }
            (State::NameSent(sent), OpEnded::Name(ended)) => {
                (State::Idle(sent.ended()), Reaped::Name(ended))
            }
            // `read` made `ended` from the state this takes.
            (
                State::Idle(_)
                | State::Building(_)
                | State::FrameSent(_)
                | State::FrameOwed(_)
                | State::NameSent(_),
                OpEnded::Chain(_) | OpEnded::Name(_),
            ) => foreign(token),
        };
        self.state = state;
        (Phase::Open(self), reaped)
    }
}

/// What a completion did to the op in flight.
enum OpRead {
    GoesOn(Reaped),
    Ended(OpEnded),
}

/// How the op in flight ended.
enum OpEnded {
    Chain(SyncEnded),
    Name(NameEnded),
}

/// A completion as the lane's ops end.
#[derive(Copy, Clone)]
enum OpEvent {
    Written,
    Synced,
    Failed(i32),
}

impl OpEvent {
    /// `None` for a result no root op ends in.
    fn of(result: &CompletionResult) -> Option<OpEvent> {
        match result {
            CompletionResult::LogWritten => Some(OpEvent::Written),
            CompletionResult::Synced => Some(OpEvent::Synced),
            CompletionResult::Error { errno, buf: _ } => Some(OpEvent::Failed(*errno)),
            CompletionResult::Accepted { .. }
            | CompletionResult::Recv { .. }
            | CompletionResult::RecvDropped
            | CompletionResult::Sent { .. }
            | CompletionResult::TierRead
            | CompletionResult::Closed => None,
        }
    }
}

/// A completion of the class that is no op in flight's: a second issuer,
/// whose equal token the lane would take for its own `Synced`.
fn foreign(token: CompletionToken) -> ! {
    panic!("a completion of the root's class with no such op in flight: {token:?}")
}

impl<D> LaneCore<D> {
    /// A batch is commanded, or a name barrier asked, and not sent.
    fn waits(&self) -> bool {
        self.ring.len() > 0 || self.name.is_some()
    }

    fn target(&self) -> RootTarget {
        RootTarget { root: self.root, end: self.end }
    }

    /// The next token of the lane's sequence: the class's one mint.
    fn mint<H: RootHands>(&mut self, hands: &mut H) -> CompletionToken {
        if self.ops >= ROOT_LANE_OPS_MAX {
            hands.stop(&RootStop::OpsSpent);
        }
        self.ops += 1;
        ckpt_token(TokenClass::ManifestSync, self.ops)
    }

    fn chain_tokens<H: RootHands>(&mut self, hands: &mut H) -> ChainTokens {
        let write = self.mint(hands);
        ChainTokens { write, sync: self.mint(hands) }
    }

    /// `Idle`: the kind whose turn it is goes.
    fn idle<H: RootHands>(
        &mut self,
        buffer: RootFrameBuffer,
        slice: &mut RootSlice<'_, '_, H>,
        fix: &mut impl RootFix<D>,
    ) -> State {
        let candidates = u32::try_from(self.ring.len()).unwrap_or(u32::MAX);
        if candidates > 0 && (self.name.is_none() || self.last == Sent::Name) {
            let building = Building {
                builder: buffer.begin(self.end.bytes(), self.epoch),
                candidates,
                batches: 0,
                edits: 0,
                through: RootSeq::NONE,
                alone: false,
            };
            return self.build(building, slice, fix);
        }
        let Some(directory) = self.name.take() else { return State::Idle(buffer) };
        let token = self.mint(slice.hands);
        self.last = Sent::Name;
        State::NameSent(NameSent::push(buffer, directory, token, slice))
    }

    /// One slice of a build; the chain is pushed once the frame is whole.
    fn build<H: RootHands>(
        &mut self,
        mut building: Building,
        slice: &mut RootSlice<'_, '_, H>,
        fix: &mut impl RootFix<D>,
    ) -> State {
        let mut slice_bytes = 0u32;
        while building.batches < building.candidates {
            let Some(commanded) = self.ring.get(building.batches as usize) else { break };
            let Commanded { through, framing, descriptor } = commanded;
            let alone = *framing == RootFraming::Alone;
            if building.batches > 0 && (building.alone || alone) {
                break;
            }
            match fix.batch(descriptor, |batch| building.join(batch, slice_bytes)) {
                Joined::In { bytes } => {
                    slice_bytes = slice_bytes.saturating_add(bytes);
                    building.through = *through;
                    building.alone = alone;
                }
                Joined::NextSlice => return State::Building(building),
                Joined::NextFrame => break,
            }
        }
        self.send(building, slice)
    }

    /// Seals the frame and pushes its chain.
    fn send<H: RootHands>(
        &mut self,
        building: Building,
        slice: &mut RootSlice<'_, '_, H>,
    ) -> State {
        let Building { builder, candidates: _, batches, edits: _, through, alone: _ } = building;
        let Ok(lease) = builder.seal() else {
            // A batch's constructor summed it against both rows, so the
            // head batch fits the frame opened for it.
            panic!("a root frame was sealed with no batch")
        };
        assert!(
            batches == 1 || lease.count() <= edits_in_flight_max(),
            "a root frame of several batches holds more edits than its row"
        );
        let tokens = self.chain_tokens(slice.hands);
        self.last = Sent::Frame;
        let frame = SealedFrame::new(lease, batches, through);
        State::FrameSent(frame.push(self.target(), tokens, None, slice))
    }

    /// `FrameOwed`: the back-off, the pace, then the probe.
    fn owed<H: RootHands>(
        &mut self,
        owed: FrameOwed,
        slice: &mut RootSlice<'_, '_, H>,
        stats: &mut RootLaneStats,
    ) -> State {
        match owed.step(slice.now, slice.rates) {
            OwedStep::Waits(owed) => State::FrameOwed(owed),
            OwedStep::Due(due) => {
                let tokens = self.chain_tokens(slice.hands);
                stats.hold_probes += 1;
                State::FrameSent(due.probe(self.target(), tokens, slice))
            }
        }
    }

    /// The sync token ended the chain: a landing, a hold, or the stop.
    fn chain_ended<H: RootHands>(
        &mut self,
        end: ChainEnd,
        now: Nanos,
        hands: &mut H,
        stats: &mut RootLaneStats,
    ) -> (State, Reaped) {
        let landed = match end {
            ChainEnd::Landed(landed) => landed,
            ChainEnd::Failed(failed) => {
                stats.barrier_failed += 1;
                let errno = failed.errno();
                return match RootFault::of(errno) {
                    RootFault::Space => {
                        let (owed, held) = failed.held(now);
                        (State::FrameOwed(owed), Reaped::Held(held))
                    }
                    RootFault::Stop => {
                        hands.stop(&RootStop::Chain { offset_bytes: self.end.bytes(), errno })
                    }
                };
            }
        };
        hands.landed(&landed.lease().frame());
        self.end = match FileOffset::new(self.end.bytes_after(landed.length_bytes())) {
            Ok(end) => end,
            Err(refused) => {
                hands.stop(&RootStop::EndPastOffset { end_bytes: refused.offset_bytes() })
            }
        };
        let (buffer, batches, durable, hold) = landed.freed();
        let through = self.ring.landed(batches);
        debug_assert_eq!(through, Some(durable.through()), "a frame lands its own batches");
        self.durable = Some(durable);
        let hold_ended = hold.map(|hold| HoldEnded {
            cause_errno: hold.cause_errno,
            length: Nanos(now.0.saturating_sub(hold.since.0)),
        });
        (State::Idle(buffer), Reaped::Landed { durable, hold_ended })
    }
}
