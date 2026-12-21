//! The boot's barriers (ADR-0243 D2, D6): the directories', the log segments
//! no stamp attests, and the active segment's, at the ledger's head.

use inf_log::fs::{SegmentFile, SegmentFs};
use inf_log::limits::LEDGER_BOOT_RUN_ENTRIES;
use inf_log::{BootDirs, FsyncTicket, Lsn, SegmentId};
use inf_runtime::{IoClass, IoOp, LoopCx};

use super::{DurableCell, fsync_token};
use crate::recover::{Unattested, UnsyncedRest};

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
            self.arm_boot_barrier(cx, ahead, handle);
        }
        let (oldest, rest) = unattested.into_parts();
        self.boot_run.rest = rest;
        for (slot, file) in oldest.into_iter().enumerate() {
            let ticket = file.and_then(|file| self.arm_boot_barrier(cx, ahead, file));
            self.boot_run.entries[slot] = ticket.map(RunEntry::Sync);
        }
        if let Some(fd) = self.rotor.active_raw_fd() {
            let ticket = self.commit.register_boot_barrier(end, None, cx.now);
            self.push_boot_sync(cx, fd, ticket);
        }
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
        self.push_boot_sync(cx, fd, ticket);
        Some(ticket)
    }

    fn push_boot_sync(&mut self, cx: &mut LoopCx<'_>, fd: std::os::fd::RawFd, ticket: FsyncTicket) {
        self.budget.charge(IoClass::LogFrame, 0, 1); // ledger-class barrier (ADR-0088 D7)
        cx.push(IoOp::Fdatasync { fd, token: fsync_token(ticket) });
    }

    /// Whether `ticket`'s sync was one of the run's with a segment still
    /// owed: the entry stays open, its handle dropped, for MAINTAIN.
    pub(super) fn boot_run_goes_on(&mut self, ticket: FsyncTicket) -> bool {
        let goes_on = self.boot_run.goes_on(ticket);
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
        for slot in 0..self.boot_run.entries.len() {
            let Some(RunEntry::Open(ticket, segment)) = self.boot_run.entries[slot] else {
                continue;
            };
            let file = match self.rotor.open_segment_read(segment) {
                Ok(file) => file,
                Err(err) => self.fail_stop("boot segment open", &err.to_string()),
            };
            // A tier with no descriptor arms no entry, so none waits here.
            let Some(fd) = file.raw_fd() else {
                self.fail_stop("boot segment open", "the file has no descriptor");
            };
            self.commit.hold_boot_segment(ticket, file);
            self.push_boot_sync(cx, fd, ticket);
            self.boot_run.entries[slot] = Some(RunEntry::Sync(ticket));
        }
    }
}
