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

impl LeftBy {
    /// Why a write that needs the old value leaves where its resolve meets an
    /// extent: judged here, where the write's own arguments do not size it.
    pub(super) fn at_resolve(value: ValueSpec) -> LeftBy {
        if value.sized_by_arguments() { LeftBy::Extent } else { LeftBy::Judged }
    }
}

/// The task a command runs on, by what it does where the command would wait
/// for an extent.
pub(in crate::plane) trait Seat: Copy {
    /// What a command that leaves the seat gives its caller; a seat that may
    /// wait has none.
    type Leave;
    /// Whether [`Seat::stay`] gives the word.
    const WAITS: bool;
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
    const WAITS: bool = true;

    fn stay(self, _: LeftBy) -> Result<MayWait, Self::Leave> {
        Ok(self)
    }
}

impl Seat for OnPump {
    type Leave = LeftBy;
    const WAITS: bool = false;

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
    /// Why it leaves where its resolve meets an extent.
    pub(super) at_resolve: LeftBy,
}

/// Whether a command writes a blob by its own arguments: the head's rule of
/// what leaves a pump (ADR-0255 D2). `value` is the command's registry entry:
/// which argument it stores, so no command is named here. An `MSET` is judged
/// whole, before its first pair applies. An argument the command will refuse
/// is not judged here: it answers where it runs.
pub(super) fn writes_blob_by_arguments(
    value: ValueSpec,
    argv: &[&[u8]],
    threshold: BlobThreshold,
) -> bool {
    let argument = |at: u8| argv.get(usize::from(at)).copied();
    let takes = |value: Option<&[u8]>| value.is_some_and(|v| threshold.takes_extent(v.len()));
    match value {
        ValueSpec::None => false,
        ValueSpec::Whole(at) | ValueSpec::Suffix(at) => takes(argument(at)),
        // Canary: an `MSET` is judged at each pair, as it writes it.
        ValueSpec::EachPair if cfg!(inf_canary_mset_judged_at_pair) => false,
        ValueSpec::EachPair => argv.iter().skip(2).step_by(2).any(|value| takes(Some(value))),
        // An empty patch is a read of the length.
        ValueSpec::Patch(at) => match (argument(at - 1).and_then(parse_i64), argument(at)) {
            (Some(offset), Some(patch)) if !patch.is_empty() => usize::try_from(offset)
                .is_ok_and(|offset| threshold.takes_extent(offset.saturating_add(patch.len()))),
            _ => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The head's rule over the registry's own rows, at a threshold of 8: each
    /// place a value has, one byte short of it and at it, a key as long as a
    /// blob, a second pair, and what is no blob write whatever its length.
    #[test]
    fn a_command_writes_a_blob_by_the_argument_its_row_stores() {
        let threshold =
            inf_store::BlobConfig { threshold_bytes: 8, max_bytes: 1 << 20 }.threshold();
        let judge = |command: &str| {
            let argv: Vec<&[u8]> = command.split(' ').map(str::as_bytes).collect();
            let meta = inf_wire::lookup(argv[0]).expect("registered");
            assert!(inf_wire::arity_ok(meta, argv.len()), "{command}");
            writes_blob_by_arguments(meta.value, &argv, threshold)
        };
        for writes in [
            "SET k 12345678",
            "SET k 12345678 NX",
            "SETNX k 12345678",
            "GETSET k 12345678",
            "APPEND k 12345678",
            "MSET a 1 b 12345678",
            "MSET a 12345678 b 1",
            "SETRANGE k 5 123",
            "SETRANGE k 9223372036854775807 1",
        ] {
            assert!(judge(writes), "{writes}");
        }
        for writes_none in [
            "SET k 1234567",
            "SET 12345678 1 PX 12345678",
            "SETNX k 1234567",
            "GETSET k 1234567",
            "APPEND 12345678 1234567",
            "MSET 12345678 1 b 1234567",
            "SETRANGE k 4 123",
            "SETRANGE k 12345678 ",
            "SETRANGE k -1 12345678",
            "SETRANGE k 1x 12345678",
            "GET 12345678",
            "DEL a 12345678 c",
            "INCRBY k 12345678",
            "JSON.SET k $ 12345678",
        ] {
            assert!(!judge(writes_none), "{writes_none}");
        }
    }

    /// Only the writes an owner alone sizes are judged, so counted against the
    /// lanes an origin may have (ADR-0255 D3).
    #[test]
    fn an_append_and_a_setrange_are_judged_where_their_resolve_stops() {
        let at_resolve = |name: &str| {
            LeftBy::at_resolve(inf_wire::lookup(name.as_bytes()).expect("registered").value)
        };
        for judged in ["APPEND", "SETRANGE"] {
            assert_eq!(at_resolve(judged), LeftBy::Judged, "{judged}");
        }
        for reads in ["GET", "SET", "GETSET", "INCR", "INCRBYFLOAT", "MGET", "GETRANGE"] {
            assert_eq!(at_resolve(reads), LeftBy::Extent, "{reads}");
        }
    }
}
