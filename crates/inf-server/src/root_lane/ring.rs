//! The commanded ring: the batches a cell's commanders handed the lane and
//! that are not durable, in command order. An entry is a descriptor, never
//! a batch's bytes: a list is read when the frame's content is fixed.

use std::num::NonZeroU32;
use std::rc::Rc;

use inf_foundation::bounded::{CapCensus, CapError, CappedDeque, Reserve, Reserved};
use inf_log::limits::ROOT_FRAME_EDITS_MAX;

use crate::limits::ROOT_COMMANDED;

/// A commanded batch's ordinal: that of its last edit as commanded, in
/// command order. A waiter holds one and is released by a [`RootDurable`]
/// at or past it. Width: a `u64` of edits a life; a command that would pass
/// it is refused `Full`, so no two batches share an ordinal.
///
/// [`RootDurable`]: super::RootDurable
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(crate) struct RootSeq(u64);

impl RootSeq {
    /// The ordinal before a life's first edit: nothing is commanded at it.
    pub(super) const NONE: RootSeq = RootSeq(0);

    /// The count of edits commanded through this batch.
    pub(crate) const fn edits(self) -> u64 {
        self.0
    }
}

/// The edits a batch commands, 1 to `ROOT_FRAME_EDITS_MAX`: the edits' row,
/// checked once, where the count enters.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) struct BatchEdits(NonZeroU32);

impl BatchEdits {
    /// `None` for no edit, and for more than a frame holds.
    pub(crate) fn new(count: u32) -> Option<BatchEdits> {
        NonZeroU32::new(count).filter(|count| count.get() <= ROOT_FRAME_EDITS_MAX).map(BatchEdits)
    }
}

/// Whether a batch shares its frame.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum RootFraming {
    /// With the batches beside it, while the frame is inside the content
    /// rule's row.
    Joins,
    /// A frame alone: the open's batch.
    Alone,
}

/// A command the lane did not take: nothing was queued, no ordinal was
/// spent, and its commander has its descriptor back, with any receipt the
/// descriptor holds.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct RootUntaken<D> {
    pub(crate) why: RootRefused,
    pub(crate) descriptor: D,
}

/// Why the lane took no command: nothing was queued, and nothing asserts.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum RootRefused {
    /// The lane closed at a stop's settle, or the node is stopping.
    Closed,
    /// The ring holds `ROOT_COMMANDED_MAX` batches, or a name barrier
    /// already waits.
    Full,
}

/// One commanded batch: what the lane reads of it, and its commander's
/// descriptor, which the fix turns into edits.
#[derive(Debug)]
pub(super) struct Commanded<D> {
    pub(super) through: RootSeq,
    pub(super) framing: RootFraming,
    pub(super) descriptor: D,
}

/// The ring and the ordinal of the last edit commanded.
pub(super) struct CommandRing<D> {
    ring: CappedDeque<Commanded<D>, Reserve>,
    commanded: RootSeq,
}

impl<D> CommandRing<D> {
    /// The ring, its backing reserved whole.
    pub(super) fn new(census: &Rc<CapCensus>) -> Result<CommandRing<D>, CapError> {
        Ok(CommandRing {
            ring: CappedDeque::new(ROOT_COMMANDED, census)?,
            commanded: RootSeq::NONE,
        })
    }

    /// Queues a batch behind every batch commanded before it.
    pub(super) fn command(
        &mut self,
        edits: BatchEdits,
        framing: RootFraming,
        descriptor: D,
    ) -> Result<RootSeq, RootUntaken<D>> {
        let Some(through) = self.commanded.0.checked_add(u64::from(edits.0.get())) else {
            return Err(RootUntaken { why: RootRefused::Full, descriptor });
        };
        let through = RootSeq(through);
        match self.ring.reserve() {
            Reserved::Slot(slot) => slot.publish(Commanded { through, framing, descriptor }),
            Reserved::Full => return Err(RootUntaken { why: RootRefused::Full, descriptor }),
        }
        self.commanded = through;
        Ok(through)
    }

    /// The ordinal of the last edit commanded, `NONE` before the first.
    pub(super) fn commanded(&self) -> RootSeq {
        self.commanded
    }

    /// Batches commanded and not durable.
    pub(super) fn len(&self) -> usize {
        self.ring.len()
    }

    /// The batch `index` places behind the head.
    pub(super) fn get(&self, index: usize) -> Option<&Commanded<D>> {
        self.ring.get(index)
    }

    /// Drops the `batches` at the head, which landed, and answers the
    /// ordinal of the last of them.
    pub(super) fn landed(&mut self, batches: u32) -> Option<RootSeq> {
        let mut through = None;
        for _ in 0..batches {
            through = self.ring.pop_front().map(|commanded| commanded.through).or(through);
        }
        through
    }
}
