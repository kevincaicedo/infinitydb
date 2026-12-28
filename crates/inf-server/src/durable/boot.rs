//! The boot's barriers (ADR-0243 D2, D6): the directories', the log segments
//! no stamp attests, and the active segment's, at the ledger's head.

use inf_foundation::time::Nanos;
use inf_log::fs::{SegmentDir, SegmentFile, SegmentFs};
use inf_log::limits::LEDGER_BOOT_RUN_ENTRIES;
use inf_log::{BootDirs, FsyncTicket, LedgerClass, Lsn, SegmentId};
use inf_runtime::{IoClass, IoOp, LoopCx};

use super::{DurableCell, fsync_token};
use crate::recover::{Unattested, UnsyncedRest};

/// The boot's barriers have all returned: what an unlink on the replay's word
/// takes (ADR-0243 D2). A record the replay read may be in the cache alone,
/// so a cut before then takes the record back and leaves the unlink.
///
/// It has one maker, `BootDurable::of`, which takes the run spent: no
/// receipt stands on a segment whose sync is out or owed.
#[derive(Debug)]
pub(crate) struct BootDurable(());

impl BootDurable {
    fn of(_run: SpentRun) -> BootDurable {
        BootDurable(())
    }

    /// The receipt of a test that boots no log.
    #[cfg(test)]
    pub(crate) fn of_no_log() -> BootDurable {
        BootDurable(())
    }
}

/// A run with no sync out and no segment owed: `BootRun::spent` makes it.
struct SpentRun(());

/// The cell's boot barriers, from their arm to their last fold.
#[derive(Debug, Default)]
pub(super) struct BootBarriers {
    state: BootState,
    /// The un-attested segments at the arm.
    segments: u32,
    armed_at: Nanos,
    /// The report the board has read last was the final one.
    reported: bool,
}

#[derive(Debug)]
enum BootState {
    Out(BootRun),
    Returned { receipt: BootDurable, took: Nanos },
}

impl Default for BootState {
    fn default() -> BootState {
        BootState::Out(BootRun::default())
    }
}

impl BootBarriers {
    pub(super) fn receipt(&self) -> Option<&BootDurable> {
        match &self.state {
            BootState::Out(_) => None,
            BootState::Returned { receipt, .. } => Some(receipt),
        }
    }

    fn run_mut(&mut self) -> Option<&mut BootRun> {
        match &mut self.state {
            BootState::Out(run) => Some(run),
            BootState::Returned { .. } => None,
        }
    }

    /// The ledger holds no boot entry any more: the receipt, if the run is
    /// spent. One that is not keeps its state, and no unlink is given.
    fn settle(&mut self, now: Nanos) {
        let BootState::Out(run) = &mut self.state else { return };
        self.state = match std::mem::take(run).spent() {
            Ok(spent) => BootState::Returned {
                receipt: BootDurable::of(spent),
                took: now.saturating_sub(self.armed_at),
            },
            Err(run) => BootState::Out(run),
        };
    }

    /// What the node's board shows of these barriers: a sample at each call
    /// while they are out, the final one once, then nothing.
    pub(super) fn report(&mut self, now: Nanos) -> Option<BootReport> {
        if self.reported {
            return None;
        }
        let (durable, took) = match &self.state {
            BootState::Out(_) => (false, now.saturating_sub(self.armed_at)),
            BootState::Returned { took, .. } => (true, *took),
        };
        self.reported = durable;
        Some(BootReport { durable, ms: took.as_millis(), run_segments: self.segments })
    }
}

/// One cell's boot barriers as `INFO persistence` shows them.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct BootReport {
    /// The barriers have all returned.
    pub durable: bool,
    /// Loop-clock time since their arm, up to the last one's return.
    pub ms: u64,
    /// The replayed segments no stamp attested.
    pub run_segments: u32,
}

/// What an entry of the run waits for.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum RunEntry {
    /// The sync of the segment it holds.
    Sync(FsyncTicket),
    /// MAINTAIN, to open this segment and sync it under the same ticket.
    Open(FsyncTicket, SegmentId),
}

/// The run while its syncs are out: at most `LEDGER_BOOT_RUN_ENTRIES`
/// segments at once, under as many ledger entries, whatever the run's length.
#[derive(Debug, Default)]
pub(super) struct BootRun {
    entries: [Option<RunEntry>; LEDGER_BOOT_RUN_ENTRIES as usize],
    rest: UnsyncedRest,
}

impl BootRun {
    /// The sync under `ticket` returned: whether its entry goes on with the
    /// run's next segment. The entry folds with the last segment it carries,
    /// so no acknowledgment passes one whose sync is still owed.
    fn goes_on(&mut self, ticket: FsyncTicket) -> bool {
        let Some(slot) = self.entries.iter_mut().find(|e| **e == Some(RunEntry::Sync(ticket)))
        else {
            return false;
        };
        // Canary: a segment past the first two is dropped with no sync.
        let next =
            if cfg!(inf_canary_boot_run_third_dropped) { None } else { self.rest.take_oldest() };
        *slot = next.map(|segment| RunEntry::Open(ticket, segment));
        slot.is_some()
    }

    /// The run spent, or itself while a sync is out or a segment owed.
    fn spent(self) -> Result<SpentRun, BootRun> {
        let out = self.entries.iter().any(Option::is_some);
        if out || !self.rest.is_empty() { Err(self) } else { Ok(SpentRun(())) }
    }
}

impl<F: SegmentFs> DurableCell<F> {
    /// Arms the boot's barriers, each a driver-ridden fdatasync registered at
    /// the head of the commit ledger, so the done-prefix rule fences every
    /// durable ack and every manifest publication behind them: one a boot
    /// directory, one for each of the two oldest segments no stamp attests,
    /// and the active segment's, last. Boot-ready never waits on them: a
    /// blocking sync could stall the reactor behind foreign journal writeback
    /// (ADR-0022 D7). A failure is an fsync-error CQE, so a fail-stop.
    ///
    /// The watermark moves at each entry's fold and a frame's stamp is the
    /// watermark at its seal, so the last entry alone covers the replay's end;
    /// each ahead of it covers nothing. A stamp of that end ahead of the last
    /// fold would attest a segment whose sync has not returned, and a later
    /// boot would trust it.
    pub fn arm_boot_barriers(
        &mut self,
        cx: &mut LoopCx<'_>,
        dirs: Option<BootDirs<F::File>>,
        unattested: Unattested<F::File>,
    ) {
        // Canary: the append cursor, past the last byte read where the log
        // resumes in an empty segment.
        let end = if cfg!(inf_canary_boot_floor_at_cursor) {
            self.rotor.append_cursor()
        } else {
            unattested.replayed_end()
        };
        // Canary: every entry covers the end, the first fold a stamp of it.
        let nothing = Lsn::new(SegmentId(0), 0);
        let ahead = if cfg!(inf_canary_boot_floor_at_first_fold) { end } else { nothing };
        for handle in dirs.into_iter().flat_map(BootDirs::into_handles) {
            self.arm_boot_dir_barrier(cx, ahead, handle);
        }
        self.boot.armed_at = cx.now;
        self.boot.segments = unattested.segments();
        let (oldest, rest) = unattested.into_parts();
        let mut run = BootRun::default();
        for (slot, file) in oldest.into_iter().enumerate() {
            let ticket = file.and_then(|file| self.arm_boot_barrier(cx, ahead, file));
            run.entries[slot] = ticket.map(RunEntry::Sync);
        }
        // A tier with no descriptor owes no segment a sync, as it arms none.
        if let Some(fd) = self.rotor.active_raw_fd() {
            run.rest = rest;
            let ticket = self.commit.register_boot_barrier(end, None, cx.now);
            self.push_boot_sync(cx, IoOp::Fdatasync { fd, token: fsync_token(ticket) });
        }
        self.boot.state = BootState::Out(run);
        self.settle_boot_barriers(cx.now);
    }

    /// Makes the receipt once the ledger has folded its last boot entry: at
    /// that entry's completion, or at the arm where no file has a descriptor.
    pub(super) fn settle_boot_barriers(&mut self, now: Nanos) {
        if self.boot.receipt().is_none() && self.commit.class_unfolded(LedgerClass::Boot) == 0 {
            self.boot.settle(now);
        }
    }

    /// This cell's boot barriers for the node's board, `None` once the board
    /// holds the last word on them.
    pub(crate) fn boot_report(&mut self, now: Nanos) -> Option<BootReport> {
        self.boot.report(now)
    }

    /// One barrier on a file the ledger holds. A tier with no descriptor
    /// (`MemFs`) has a kill's physics, completed writes surviving by
    /// construction, so it carries none.
    fn arm_boot_barrier(
        &mut self,
        cx: &mut LoopCx<'_>,
        covers: Lsn,
        file: F::File,
    ) -> Option<FsyncTicket> {
        let fd = file.raw_fd()?;
        let ticket = self.commit.register_boot_barrier(covers, Some(file), cx.now);
        self.push_boot_sync(cx, IoOp::Fdatasync { fd, token: fsync_token(ticket) });
        Some(ticket)
    }

    /// As [`Self::arm_boot_barrier`], one on a boot directory: a full sync,
    /// routed with the ledger's others (ADR-0261 D1).
    fn arm_boot_dir_barrier(&mut self, cx: &mut LoopCx<'_>, covers: Lsn, dir: SegmentDir<F::File>) {
        let Some(fd) = dir.dir_fd() else { return };
        let ticket = self.commit.register_boot_dir_barrier(covers, dir, cx.now);
        self.push_boot_sync(cx, IoOp::DirSync { fd, token: fsync_token(ticket) });
    }

    fn push_boot_sync(&mut self, cx: &mut LoopCx<'_>, sync: IoOp) {
        self.budget.charge(IoClass::LogFrame, 0, 1); // ledger-class barrier (ADR-0088 D7)
        cx.push(sync);
    }

    /// Whether `ticket`'s sync was one of the run's with a segment still
    /// owed: the entry stays open, its handle dropped, for MAINTAIN.
    pub(super) fn boot_run_goes_on(&mut self, ticket: FsyncTicket) -> bool {
        let goes_on = self.boot.run_mut().is_some_and(|run| run.goes_on(ticket));
        if goes_on {
            self.commit.release_boot_handle(ticket);
        }
        goes_on
    }

    /// MAINTAIN: opens the next segment of each entry that waits for one and
    /// syncs it under the entry's ticket. At most two opens a slice. A
    /// segment that does not open stops the node, as a next segment that
    /// cannot be made does.
    pub(super) fn sync_boot_run(&mut self, cx: &mut LoopCx<'_>) {
        for slot in 0..LEDGER_BOOT_RUN_ENTRIES as usize {
            let owed = self.boot.run_mut().and_then(|run| run.entries[slot]);
            let Some(RunEntry::Open(ticket, segment)) = owed else { continue };
            let file = match self.rotor.open_segment_read(segment) {
                Ok(file) => file,
                Err(err) => self.fail_stop("boot segment open", &err.to_string()),
            };
            // A tier with no descriptor arms no entry, so none waits here.
            let Some(fd) = file.raw_fd() else {
                self.fail_stop("boot segment open", "the file has no descriptor");
            };
            self.commit.hold_boot_segment(ticket, file);
            self.push_boot_sync(cx, IoOp::Fdatasync { fd, token: fsync_token(ticket) });
            if let Some(run) = self.boot.run_mut() {
                run.entries[slot] = Some(RunEntry::Sync(ticket));
            }
        }
    }
}
