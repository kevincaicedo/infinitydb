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

/// The apply pump of this origin: a queue its other connections stand in. The
/// pump alone makes one, and what is said of a pump's state asks for it, so no
/// command that runs elsewhere speaks for its origin's pump.
#[derive(Copy, Clone)]
pub(in crate::plane) struct OnPump(CellId);

impl OnPump {
    /// For the pump that serves `origin`.
    pub(in crate::plane) const fn serving(origin: CellId) -> OnPump {
        OnPump(origin)
    }

    pub(in crate::plane) const fn origin(self) -> CellId {
        self.0
    }
}

/// Why a command left its pump.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(in crate::plane) enum LeftBy {
    /// Its own arguments write a value at or over the threshold.
    Arguments,
    /// It needs the bytes of an extent that its resolve met.
    Extent,
    /// An `APPEND` or a `SETRANGE` whose value only this cell can size.
    Judged,
    /// It reads the head of the cold record it displaces (ADR-0278 D9).
    Read,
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
    /// Where a write that has done nothing reads its key's cold record: here,
    /// but for a pump, which gives the leave while `free` says that a lane is.
    fn read_here(self, _free: impl FnOnce() -> bool) -> Result<(), Self::Leave> {
        Ok(())
    }
    /// The pump, where the seat is one.
    fn pump(self) -> Option<OnPump>;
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

    fn pump(self) -> Option<OnPump> {
        None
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

    fn read_here(self, free: impl FnOnce() -> bool) -> Result<(), LeftBy> {
        if free() { Err(LeftBy::Read) } else { Ok(()) }
    }

    fn pump(self) -> Option<OnPump> {
        Some(self)
    }
}

/// A tiered namespace as a command's head read it: a namespace is tiered for
/// its life, and the threshold is the command's own while the tail takes the
/// records it leaves inline (ADR-0255 A2).
#[derive(Copy, Clone)]
pub(in crate::plane) struct TieredNs {
    pub(super) ns: NsId,
    pub(in crate::plane) threshold: BlobThreshold,
}

impl TieredNs {
    /// `None` for a namespace that has no extents.
    #[inline]
    pub(in crate::plane) fn of(ks: &Keyspace, ns: NsId) -> Option<TieredNs> {
        let threshold = ks.tiered_store(ns)?.blob_config().threshold();
        Some(TieredNs { ns, threshold })
    }

    #[cfg(test)]
    pub(in crate::plane) fn for_test(ns: NsId, blob: &inf_store::BlobConfig) -> TieredNs {
        TieredNs { ns, threshold: blob.threshold() }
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
    /// A `SET` that asks nothing: it may leave its pump to read the cold record
    /// it displaces (ADR-0278 D9).
    pub(super) plain_set: bool,
}

/// Whether a command writes a blob by its own arguments: the head's rule of
/// what leaves a pump (ADR-0255 D2). `value` is the command's registry entry:
/// which argument it stores, so no command is named here. An `MSET` is judged
/// whole, before its first pair applies. An argument the command will refuse
/// is not judged here: it answers where it runs.
pub(in crate::plane) fn writes_blob_by_arguments(
    value: ValueSpec,
    argv: &[&[u8]],
    threshold: BlobThreshold,
) -> bool {
    let argument = |at: u8| argv.get(usize::from(at)).copied();
    let takes = |value: Option<&[u8]>| value.is_some_and(|v| threshold.takes_extent(v.len()));
    match value {
        ValueSpec::None | ValueSpec::Computed => false,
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

    /// The head's rule at a threshold of 8, over each place a row may state: a
    /// value one byte short of it and at it, a key as long as a blob, a second
    /// pair, and what is no blob write whatever its length.
    #[test]
    fn a_command_writes_a_blob_by_the_argument_its_row_states() {
        let threshold =
            inf_store::BlobConfig { threshold_bytes: 8, max_bytes: 1 << 20 }.threshold();
        let judge = |value: ValueSpec, command: &str| {
            let argv: Vec<&[u8]> = command.split(' ').map(str::as_bytes).collect();
            writes_blob_by_arguments(value, &argv, threshold)
        };
        for (value, writes) in [
            (ValueSpec::Whole(2), "SET k 12345678"),
            (ValueSpec::Whole(2), "SET k 12345678 NX"),
            (ValueSpec::Whole(3), "SETEX k 5 12345678"),
            (ValueSpec::Suffix(2), "APPEND k 12345678"),
            (ValueSpec::EachPair, "MSET a 1 b 12345678"),
            (ValueSpec::EachPair, "MSET a 12345678 b 1"),
            (ValueSpec::Patch(3), "SETRANGE k 5 123"),
            (ValueSpec::Patch(3), "SETRANGE k 9223372036854775807 1"),
        ] {
            assert!(judge(value, writes), "{writes}");
        }
        for (value, writes_none) in [
            (ValueSpec::Whole(2), "SET k 1234567"),
            (ValueSpec::Whole(2), "SET 12345678 1 PX 12345678"),
            (ValueSpec::Whole(3), "SETEX 12345678 12345678 1"),
            (ValueSpec::Suffix(2), "APPEND 12345678 1234567"),
            (ValueSpec::EachPair, "MSET 12345678 1 b 1234567"),
            (ValueSpec::Patch(3), "SETRANGE k 4 123"),
            (ValueSpec::Patch(3), "SETRANGE k 12345678 "),
            (ValueSpec::Patch(3), "SETRANGE k -1 12345678"),
            (ValueSpec::Patch(3), "SETRANGE k 1x 12345678"),
            (ValueSpec::None, "GET 12345678"),
            (ValueSpec::None, "DEL a 12345678 c"),
            (ValueSpec::Computed, "INCRBY k 12345678"),
            (ValueSpec::Computed, "JSON.SET k $ 12345678"),
        ] {
            assert!(!judge(value, writes_none), "{writes_none}");
        }
    }

    /// Only the writes an owner alone sizes are judged, so counted against the
    /// lanes an origin may have (ADR-0255 D3).
    #[test]
    fn a_write_its_arguments_do_not_size_is_judged_where_its_resolve_stops() {
        for judged in [ValueSpec::Suffix(2), ValueSpec::Patch(3)] {
            assert_eq!(LeftBy::at_resolve(judged), LeftBy::Judged, "{judged:?}");
        }
        let sized =
            [ValueSpec::None, ValueSpec::Computed, ValueSpec::Whole(2), ValueSpec::EachPair];
        for reads in sized {
            assert_eq!(LeftBy::at_resolve(reads), LeftBy::Extent, "{reads:?}");
        }
    }
}
