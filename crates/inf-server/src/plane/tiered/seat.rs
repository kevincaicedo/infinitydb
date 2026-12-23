//! Where a tiered command runs, and what it may wait for there (ADR-0255 D2).
//! An apply pump waits for no extent, to write one or to read one: a command
//! that would leaves it for a lane, before its first effect and before any
//! extent is opened. The rule is held by types: a wait for an extent asks for
//! a [`MayWait`], and a command on a pump has none to give.

use super::*;

/// The word of a task whose own the wait is: a connection's, which holds its
/// own successors, or a lane's. Every wait for an extent takes one.
#[derive(Copy, Clone)]
pub(in crate::plane) struct MayWait(());

/// The apply pump of an origin: a queue other connections stand in.
#[derive(Copy, Clone)]
pub(in crate::plane) struct OnPump;

/// Why a command left its pump.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(in crate::plane) enum LeftBy {
    /// Its own arguments write a value at or over the threshold.
    Arguments,
    /// It needs the bytes of an extent that its resolve met.
    Extent,
    /// An `APPEND` or a `SETRANGE` whose value only this cell can size.
    Judged,
}

/// The task a command runs on, by what it does where the command would wait
/// for an extent.
pub(in crate::plane) trait Seat: Copy {
    /// What a command that leaves the seat gives its caller; a seat that may
    /// wait has none.
    type Leave;
    /// The word to wait here, or the leave.
    fn stay(self, by: LeftBy) -> Result<MayWait, Self::Leave>;
}

impl MayWait {
    /// For a task that is one connection's place: its own, or a lane's.
    pub(in crate::plane) const fn own_task() -> MayWait {
        MayWait(())
    }
}

impl Seat for MayWait {
    type Leave = core::convert::Infallible;

    fn stay(self, _: LeftBy) -> Result<MayWait, Self::Leave> {
        Ok(self)
    }
}

impl Seat for OnPump {
    type Leave = LeftBy;

    fn stay(self, by: LeftBy) -> Result<MayWait, LeftBy> {
        // Canary: the pump awaits what a lane should.
        if cfg!(inf_canary_pump_awaits_lane) {
            return Ok(MayWait(()));
        }
        Err(by)
    }
}

/// What one command keeps from its head to its end: its seat, its fsync class,
/// and the threshold as it read it, so a `BLOB-THRESHOLD` lowered between two
/// pairs of an `MSET` never sends it off the pump after an effect.
#[derive(Copy, Clone)]
pub(super) struct Terms<S> {
    pub(super) seat: S,
    pub(super) class: Option<FsyncClass>,
    pub(super) threshold: BlobThreshold,
}

/// Whether a command writes a blob by its own arguments: the head's rule of
/// what leaves a pump (ADR-0255 D2). An `MSET` is judged whole, before its
/// first pair applies. An argument the command will refuse is not judged here:
/// it answers where it runs.
#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: the commands that write a value")]
pub(super) fn writes_blob_by_arguments(
    id: CommandId,
    argv: &[&[u8]],
    threshold: BlobThreshold,
) -> bool {
    let takes = |value: Option<&&[u8]>| value.is_some_and(|v| threshold.takes_extent(v.len()));
    match id {
        CommandId::Set | CommandId::Setnx | CommandId::Getset | CommandId::Append => {
            takes(argv.get(2))
        }
        // Canary: an `MSET` is judged at each pair, as it writes it.
        CommandId::Mset if cfg!(inf_canary_mset_judged_at_pair) => false,
        CommandId::Mset => argv.iter().skip(2).step_by(2).any(|value| takes(Some(value))),
        // An empty patch is a read of the length.
        CommandId::Setrange => match (argv.get(2).and_then(|a| parse_i64(a)), argv.get(3)) {
            (Some(offset), Some(patch)) if !patch.is_empty() => usize::try_from(offset)
                .is_ok_and(|offset| threshold.takes_extent(offset.saturating_add(patch.len()))),
            _ => false,
        },
        _ => false,
    }
}
