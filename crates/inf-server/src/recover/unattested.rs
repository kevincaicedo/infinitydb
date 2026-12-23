//! What no stamp attests (ADR-0243 D6): the segments of the replayed prefix
//! whose bytes no barrier is known to have covered. The boot syncs them
//! before anything is acknowledged over them.
//!
//! A frame's `covered_lsn` is its writer's word that a barrier had completed
//! over every byte below it, so the greatest one among the applied frames
//! parts the log: a segment whose data ends at or below it was covered by a
//! life that saw the barrier return, and each later one was not. The later
//! ones are a run, from the oldest to the last with data, less the segment
//! the log resumes in, whose barrier is the boot's own.

use std::io;

use inf_log::fs::SegmentFs;
use inf_log::limits::LEDGER_BOOT_RUN_ENTRIES;
use inf_log::{FrameStamp, Lsn, SegmentId, SegmentRotor};

/// The greatest `covered_lsn` of the frames the replay applied: an exclusive
/// end, 0 while none attests. [`AttestedEnd::raise`] is its one maker, called
/// by the stamp walk where it admits a frame, so no frame behind a hole, of a
/// discarded life or of another segment counts, and the audit's evidence has
/// no way into it:
///
/// ```compile_fail,E0277
/// fn of_the_audit(evidence: inf_log::RegionEvidence) -> inf_server::AttestedEnd {
///     evidence.into()
/// }
/// ```
///
/// nor has a bare LSN:
///
/// ```compile_fail,E0423
/// let _ = inf_server::AttestedEnd(7);
/// ```
///
/// Public for these two tests alone.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct AttestedEnd(u64);

impl AttestedEnd {
    /// The greatest and not the last: a later life stamps 0 again until its
    /// boot's barriers fold, and an earlier one's word stays true.
    pub(super) fn raise(&mut self, stamp: FrameStamp) {
        self.0 = self.0.max(stamp.covered_lsn);
    }
}

/// The un-attested segments, oldest first, not yet synced: `next..=last`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SegmentRun {
    next: SegmentId,
    last: SegmentId,
}

impl SegmentRun {
    /// The run of a replay whose segments ended at `ends`, less the segment
    /// `resume` the log goes on in. The scan's ids are contiguous, so two ids
    /// name the run whatever its length.
    fn of(
        segments: &[SegmentId],
        ends: impl Iterator<Item = u32>,
        attested: AttestedEnd,
        resume: SegmentId,
    ) -> Option<SegmentRun> {
        // Canary: the boot syncs the segment it resumes in and no other.
        if cfg!(inf_canary_boot_run_skipped) {
            return None;
        }
        let mut run: Option<SegmentRun> = None;
        // Bound: the retained segments, one comparison each.
        for (&id, end) in segments.iter().zip(ends) {
            if end == 0 || id == resume || Lsn::new(id, end).to_u64() <= attested.0 {
                continue;
            }
            // Canary: the last segment with data alone.
            let newest_only = cfg!(inf_canary_boot_run_newest_only);
            let next = run.filter(|_| !newest_only).map_or(id, |run| run.next);
            run = Some(SegmentRun { next, last: id });
        }
        run
    }

    /// The segments left in the run.
    fn count(&self) -> u32 {
        self.last.0.saturating_sub(self.next.0).saturating_add(1)
    }

    /// The oldest segment, taken off the run; `None` past its last.
    fn take_oldest(run: &mut Option<SegmentRun>) -> Option<SegmentId> {
        let SegmentRun { next, last } = run.take()?;
        if next < last {
            *run = Some(SegmentRun { next: next.next(), last });
        }
        Some(next)
    }
}

/// The run as the finish hands it out: its two oldest segments open, the rest
/// as two ids, and the end of what the replay applied. It is made once and
/// spent by the boot's barriers (`DurableCell::arm_boot_barriers` takes it by
/// value).
#[derive(Debug)]
pub struct Unattested<File> {
    replayed_end: Lsn,
    oldest: [Option<File>; LEDGER_BOOT_RUN_ENTRIES as usize],
    rest: Option<SegmentRun>,
}

impl<File> Unattested<File> {
    /// A log with nothing to attest: a fresh cell's.
    pub(super) fn none() -> Unattested<File> {
        Unattested { replayed_end: Lsn::new(SegmentId(0), 0), oldest: [None, None], rest: None }
    }

    /// The exclusive end of what the replay applied, which the boot's last
    /// barrier covers. Not the append cursor: at the start of an empty
    /// segment the cursor is past the last byte read, and a stamp of it would
    /// attest what is not there, so a cut of this life's first frame would
    /// read as a loss of covered bytes.
    pub(crate) fn replayed_end(&self) -> Lsn {
        self.replayed_end
    }

    /// The un-attested segments, open and not.
    pub(crate) fn segments(&self) -> u32 {
        let open = self.oldest.iter().flatten().count() as u32; // at most two
        open.saturating_add(self.rest.as_ref().map_or(0, SegmentRun::count))
    }

    /// The run's oldest segments, open, and the segments behind them.
    pub(crate) fn into_parts(
        self,
    ) -> ([Option<File>; LEDGER_BOOT_RUN_ENTRIES as usize], UnsyncedRest) {
        (self.oldest, UnsyncedRest(self.rest))
    }
}

/// The run's segments past the ones the boot's entries opened: each waits for
/// an entry whose sync has returned.
#[derive(Debug, Default)]
pub(crate) struct UnsyncedRest(Option<SegmentRun>);

impl UnsyncedRest {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub(crate) fn take_oldest(&mut self) -> Option<SegmentId> {
        SegmentRun::take_oldest(&mut self.0)
    }
}

/// The finished replay's run, its two oldest segments opened through `rotor`.
/// One that does not open is a boot error: nothing was served.
pub(super) fn of_replay<F: SegmentFs>(
    segments: &[SegmentId],
    ends: impl Iterator<Item = u32>,
    attested: AttestedEnd,
    replayed_end: Lsn,
    rotor: &SegmentRotor<F>,
) -> io::Result<Unattested<F::File>> {
    let mut rest = SegmentRun::of(segments, ends, attested, rotor.active_segment());
    let mut oldest = [None, None];
    for file in &mut oldest {
        let Some(id) = SegmentRun::take_oldest(&mut rest) else { break };
        *file = Some(rotor.open_segment_read(id).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("segment {} of the replayed log does not open for its sync: {err}", id.0),
            )
        })?);
    }
    Ok(Unattested { replayed_end, oldest, rest })
}

/// The synchronous tier's sync of the whole run, as it syncs its directories:
/// it has no driver to ride.
#[cfg(feature = "test-support")]
pub(super) fn sync_inline<F: SegmentFs>(
    run: Unattested<F::File>,
    rotor: &SegmentRotor<F>,
) -> io::Result<()> {
    use inf_log::fs::SegmentFile as _;
    let Unattested { replayed_end: _, oldest, mut rest } = run;
    for mut file in oldest.into_iter().flatten() {
        file.sync_data()?;
    }
    while let Some(id) = SegmentRun::take_oldest(&mut rest) {
        rotor.open_segment_read(id).map_err(io::Error::other)?.sync_data()?;
    }
    Ok(())
}

#[cfg(test)]
#[cfg(not(any(inf_canary_boot_run_skipped, inf_canary_boot_run_newest_only)))]
mod tests {
    use super::*;

    fn stamp(covered: Lsn) -> FrameStamp {
        FrameStamp { epoch: 1, seq: 1, covered_lsn: covered.to_u64() }
    }

    fn attested(stamps: &[Lsn]) -> AttestedEnd {
        let mut end = AttestedEnd::default();
        for covered in stamps {
            end.raise(stamp(*covered));
        }
        end
    }

    /// The run of segments 3, 4, … with data ends `ends`, as `(first, last)`.
    fn run(ends: &[u32], stamps: &[Lsn], resume: u32) -> Option<(u32, u32)> {
        let segments: Vec<SegmentId> = (3..).take(ends.len()).map(SegmentId).collect();
        SegmentRun::of(&segments, ends.iter().copied(), attested(stamps), SegmentId(resume))
            .map(|run| (run.next.0, run.last.0))
    }

    fn lsn(segment: u32, offset: u32) -> Lsn {
        Lsn::new(SegmentId(segment), offset)
    }

    /// One comparison over the data ends decides the run: a stamp one byte
    /// below, at and past an end; no stamp; the greatest and not the last; an
    /// empty segment inside; the resumed segment, with data or empty.
    #[test]
    fn the_run_is_what_no_stamp_covers_less_the_resumed_segment() {
        let none = lsn(0, 0);
        for (what, ends, stamps, resume, want) in [
            ("a stamp one byte below the end", &[100, 0][..], &[lsn(3, 99)][..], 4, Some((3, 3))),
            ("a stamp at the end", &[100, 0], &[lsn(3, 100)], 4, None),
            ("a stamp at the next segment's start", &[100, 0], &[lsn(4, 0)], 4, None),
            ("every stamp 0", &[100, 0], &[none, none], 4, Some((3, 3))),
            ("a v1 log, no stamp", &[100, 80, 0], &[], 5, Some((3, 4))),
            ("a later life's 0", &[100, 80, 0], &[lsn(3, 100), none], 5, Some((4, 4))),
            ("an empty one inside", &[100, 0, 70, 0], &[none], 6, Some((3, 5))),
            ("the resumed one, with data", &[100, 80], &[lsn(3, 90)], 4, Some((3, 3))),
            ("the resumed one alone", &[100], &[none], 3, None),
            ("nothing replayed", &[0], &[], 3, None),
            ("two", &[9, 9, 9, 0], &[lsn(3, 9)], 6, Some((4, 5))),
            ("three", &[9, 9, 9, 9, 0], &[lsn(3, 9)], 7, Some((4, 6))),
            ("nine", &[9; 9], &[none], 12, Some((3, 11))),
        ] {
            assert_eq!(run(ends, stamps, resume), want, "{what}");
        }
    }

    /// The run hands out each segment once, oldest first.
    #[test]
    fn a_run_is_taken_oldest_first_to_its_last() {
        let mut run = Some(SegmentRun { next: SegmentId(7), last: SegmentId(9) });
        let taken: Vec<u32> =
            std::iter::from_fn(|| SegmentRun::take_oldest(&mut run)).map(|id| id.0).collect();
        assert_eq!(taken, [7, 8, 9]);
        assert_eq!(run, None);
    }
}
