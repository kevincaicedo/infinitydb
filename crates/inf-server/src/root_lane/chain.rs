//! The lane's ops in flight, and what each leaves. Every type here has one
//! constructor, and the module's privacy is the proof: a sent state is
//! built only by the function that pushes and charges its op; a chain ends
//! only by a [`SyncEnded`], which only the sync token's completion behind
//! the write token's makes; a landing is only a `Synced` over a chain with
//! no errno kept; and a probe is only of a held frame whose pace has passed.

use std::os::fd::RawFd;

use inf_foundation::time::Nanos;
use inf_foundation::{DirFd, FileOffset};
use inf_log::root::{RootFrameBuffer, RootFrameLease};
use inf_runtime::{CompletionToken, IoOp, WriteBarrier};

use super::fault::{FRAME_OPS, RootHold, RootRates, hold_pace};
use super::ring::RootSeq;
use super::{OpEvent, RootHands, RootSlice};
use crate::limits::ROOT_BACKOFF_SLICES;
use crate::log_bytes;

/// Where a frame is written: the root's file and its end.
#[derive(Copy, Clone, Debug)]
pub(super) struct RootTarget {
    pub(super) root: RawFd,
    pub(super) end: FileOffset,
}

/// A chain's two tokens, both from the lane's one sequence.
#[derive(Copy, Clone, Debug)]
pub(super) struct ChainTokens {
    pub(super) write: CompletionToken,
    pub(super) sync: CompletionToken,
}

/// A landing: every edit commanded through `through` is durable in the
/// root. A waiter at or below it is released, and nothing else releases
/// one.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) struct RootDurable {
    through: RootSeq,
}

impl RootDurable {
    /// The ordinal of the last edit this landing made durable.
    pub(crate) fn through(self) -> RootSeq {
        self.through
    }

    /// Whether the batch of ordinal `seq` is durable by this landing.
    pub(crate) fn covers(self, seq: RootSeq) -> bool {
        seq <= self.through
    }
}

/// A sealed frame and the commanded batches it holds: the head `batches`
/// of the ring, the last of ordinal `through`. Not `Clone`, and it has no
/// writer, so every push of it sends the same bytes.
#[derive(Debug)]
pub(super) struct SealedFrame {
    lease: RootFrameLease,
    batches: u32,
    through: RootSeq,
}

impl SealedFrame {
    pub(super) fn new(lease: RootFrameLease, batches: u32, through: RootSeq) -> SealedFrame {
        SealedFrame { lease, batches, through }
    }

    /// The frame's bytes, header in: at most the byte row, a `u32`.
    fn length_bytes(&self) -> u32 {
        u32::try_from(self.lease.bytes().len()).unwrap_or(u32::MAX)
    }

    /// Pushes the frame's chain at the root's end and charges it, its
    /// bytes and two ops: the one way to a `FrameSent`.
    pub(super) fn push<H: RootHands>(
        self,
        target: RootTarget,
        tokens: ChainTokens,
        hold: Option<RootHold>,
        slice: &mut RootSlice<'_, '_, H>,
    ) -> FrameSent {
        debug_assert_eq!(self.lease.at(), target.end.bytes(), "a frame is written where it states");
        let data = log_bytes::root_frame(&self.lease);
        let bytes = u64::from(data.len());
        slice.hands.push(IoOp::LogWrite {
            fd: target.root,
            offset: target.end,
            data,
            token: tokens.write,
            barrier: WriteBarrier::LinkedFsync { fsync_token: tokens.sync },
        });
        slice.charge.charge(bytes, u64::from(FRAME_OPS));
        FrameSent { frame: self, tokens, write: WriteToken::InFlight, pushed_at: slice.now, hold }
    }
}

/// What has come back of a chain's write token.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum WriteToken {
    InFlight,
    Written,
    /// Its errno, kept: the chain's.
    Failed(i32),
}

/// The sync token's completion, the chain's last: what a chain ends by.
/// [`FrameSent::read`] alone makes one, so no other completion and no step
/// ends a chain or frees its lease.
#[derive(Debug)]
pub(super) struct SyncEnded {
    errno: Option<i32>,
}

/// A completion, as the chain in flight reads it.
pub(super) enum ChainRead {
    Written,
    WriteFailed,
    Ended(SyncEnded),
    /// No op of the chain's in flight: another's token, one that ended
    /// already, the sync token's ahead of the write token's, or a result
    /// its op does not end in.
    Foreign,
}

/// A frame's chain in flight: the one op of the class. It holds the lease
/// to the chain's last completion, the sync token's.
#[derive(Debug)]
pub(super) struct FrameSent {
    frame: SealedFrame,
    tokens: ChainTokens,
    write: WriteToken,
    pushed_at: Nanos,
    /// The hold this push probes; `None` for a frame's first push.
    hold: Option<RootHold>,
}

impl FrameSent {
    pub(super) fn hold(&self) -> Option<RootHold> {
        self.hold
    }

    /// Reads a completion in place: the chain stays in flight, its lease
    /// held, whatever `token` is. Each token ends once, the write's first.
    pub(super) fn read(&mut self, token: CompletionToken, event: Option<OpEvent>) -> ChainRead {
        if token == self.tokens.write && self.write == WriteToken::InFlight {
            return match event {
                Some(OpEvent::Written) => {
                    self.write = WriteToken::Written;
                    ChainRead::Written
                }
                Some(OpEvent::Failed(errno)) => {
                    self.write = WriteToken::Failed(errno);
                    ChainRead::WriteFailed
                }
                Some(OpEvent::Synced) | None => ChainRead::Foreign,
            };
        }
        if token == self.tokens.sync && self.write != WriteToken::InFlight {
            return match event {
                Some(OpEvent::Synced) => ChainRead::Ended(SyncEnded { errno: None }),
                Some(OpEvent::Failed(errno)) => ChainRead::Ended(SyncEnded { errno: Some(errno) }),
                Some(OpEvent::Written) | None => ChainRead::Foreign,
            };
        }
        ChainRead::Foreign
    }

    /// The chain's end. Its errno is the write token's when the write
    /// failed, else the sync token's; a chain with an errno is never a
    /// landing.
    pub(super) fn ended(self, sync: SyncEnded) -> ChainEnd {
        let FrameSent { frame, tokens: _, write, pushed_at, hold } = self;
        let errno = match write {
            WriteToken::Failed(errno) => Some(errno),
            WriteToken::InFlight | WriteToken::Written => sync.errno,
        };
        match errno {
            None => {
                let durable = RootDurable { through: frame.through };
                ChainEnd::Landed(LandedFrame { frame, durable, hold })
            }
            Some(errno) => ChainEnd::Failed(FailedChain { frame, pushed_at, hold, errno }),
        }
    }
}

/// How a chain ended.
#[derive(Debug)]
pub(super) enum ChainEnd {
    Landed(LandedFrame),
    Failed(FailedChain),
}

/// A frame whose chain landed: its lease is the lane's to fold and free.
#[derive(Debug)]
pub(super) struct LandedFrame {
    frame: SealedFrame,
    durable: RootDurable,
    hold: Option<RootHold>,
}

impl LandedFrame {
    pub(super) fn lease(&self) -> &RootFrameLease {
        &self.frame.lease
    }

    pub(super) fn length_bytes(&self) -> u32 {
        self.frame.length_bytes()
    }

    /// The buffer, free; the batches the frame held; the landing; and the
    /// hold it ended, if its push was a probe.
    pub(super) fn freed(self) -> (RootFrameBuffer, u32, RootDurable, Option<RootHold>) {
        (self.frame.lease.release(), self.frame.batches, self.durable, self.hold)
    }
}

/// A frame whose chain failed, with the chain's errno. Nothing was
/// released, and the root's end did not move.
#[derive(Debug)]
pub(super) struct FailedChain {
    frame: SealedFrame,
    pushed_at: Nanos,
    hold: Option<RootHold>,
    errno: i32,
}

/// What a space-class failure did to the hold.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum Held {
    /// A frame's first failure: the hold begins.
    Began(RootHold),
    /// A probe failed: the hold stands, with this failure's cause.
    ProbeFailed(RootHold),
}

impl FailedChain {
    pub(super) fn errno(&self) -> i32 {
        self.errno
    }

    /// The space class: the frame is owed, the lease still the lane's.
    pub(super) fn held(self, now: Nanos) -> (FrameOwed, Held) {
        let FailedChain { frame, pushed_at, hold, errno } = self;
        let (hold, held) = match hold {
            None => {
                let hold = RootHold::begun(errno, now);
                (hold, Held::Began(hold))
            }
            Some(hold) => {
                let hold = hold.probe_failed(errno);
                (hold, Held::ProbeFailed(hold))
            }
        };
        (FrameOwed { frame, slices: ROOT_BACKOFF_SLICES, pushed_at, hold }, held)
    }
}

/// A frame whose chain failed for space: held, with no op in flight. It
/// owns the sealed lease, and its two exits are a probe of the same frame
/// and the close: no arm builds another frame or hands a batch back.
#[derive(Debug)]
pub(super) struct FrameOwed {
    frame: SealedFrame,
    slices: u32,
    pushed_at: Nanos,
    hold: RootHold,
}

/// One step of a held frame.
#[derive(Debug)]
pub(super) enum OwedStep {
    Waits(FrameOwed),
    Due(DueFrame),
}

impl FrameOwed {
    pub(super) fn hold(&self) -> RootHold {
        self.hold
    }

    /// One MAINTAIN slice: the back-off counts down, never below 0, and
    /// from 0 the frame is due once its pace has passed since its last
    /// push. A clock that did not move is no time passed.
    pub(super) fn step(mut self, now: Nanos, rates: RootRates) -> OwedStep {
        if self.slices > 0 {
            self.slices -= 1;
            return OwedStep::Waits(self);
        }
        let pace = hold_pace(self.frame.length_bytes(), rates);
        if now.0.saturating_sub(self.pushed_at.0) < pace.0 {
            return OwedStep::Waits(self);
        }
        OwedStep::Due(DueFrame { frame: self.frame, hold: self.hold })
    }

    /// A stop's settle: the lease returns unsent, and the hold's cause
    /// stands.
    pub(super) fn close(self) -> RootHold {
        drop(self.frame.lease.release());
        self.hold
    }
}

/// A held frame whose pace has passed: the one way to a probe's push, so a
/// held frame is pushed at most once a pace.
#[derive(Debug)]
pub(super) struct DueFrame {
    frame: SealedFrame,
    hold: RootHold,
}

impl DueFrame {
    /// The probe: the same lease at the same offset, charged again.
    pub(super) fn probe<H: RootHands>(
        self,
        target: RootTarget,
        tokens: ChainTokens,
        slice: &mut RootSlice<'_, '_, H>,
    ) -> FrameSent {
        self.frame.push(target, tokens, Some(self.hold), slice)
    }
}

/// The name barrier in flight: the one op of the class. The buffer is
/// free and waits here.
#[derive(Debug)]
pub(super) struct NameSent {
    buffer: RootFrameBuffer,
    token: CompletionToken,
}

impl NameSent {
    /// Pushes the barrier on the `.ick`'s directory and charges its one
    /// op: the one way to a `NameSent`.
    pub(super) fn push<H: RootHands>(
        buffer: RootFrameBuffer,
        directory: DirFd,
        token: CompletionToken,
        slice: &mut RootSlice<'_, '_, H>,
    ) -> NameSent {
        slice.hands.push(IoOp::DirSync { fd: directory, token });
        slice.charge.charge(0, 1);
        NameSent { buffer, token }
    }

    pub(super) fn is(&self, token: CompletionToken) -> bool {
        token == self.token
    }

    /// The barrier ended, landed or failed: the buffer is the lane's.
    pub(super) fn ended(self) -> RootFrameBuffer {
        self.buffer
    }
}
