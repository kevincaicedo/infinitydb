//! Who waits for room at the tail, and what the wait asks of MAINTAIN
//! (ADR-0257 D4).
//!
//! A write or a move refused room leaves its *need*, the address the head
//! must reach before it fits, and the table keeps the highest. The seal of
//! the region goes to it past the mutable region, the active file is sealed
//! where the need stands on its unclaimed end, and the release follows. The
//! need stands until the head is there, whoever still waits: a client that
//! hung up leaves one seal of the region and one file at most.
//!
//! Every comparison is against a watermark the head never passes, so a need
//! that is met reads as none and nobody has to clear it.

use super::*;

/// What the refusals of one table have left.
#[derive(Copy, Clone, Debug, Default)]
pub(super) struct RoomNeed {
    /// The highest need, 0 before the first: at or below the tail it was
    /// left under.
    address: u64,
    /// The refused move, `None` where copy-forward waits for nothing.
    move_wait: Option<MoveWait>,
    counters: NeedCounters,
}

/// A refused move, and what it waits for before it reads its record again.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct MoveWait {
    /// The record's hash and address: the wait is its own, and ends with it.
    record: (u64, LogicalAddr),
    until: MoveUntil,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum MoveUntil {
    /// The head to reach its need.
    Head(u64),
    /// The tail to reach it: no flush and no release meets a need above the
    /// tail.
    Tail(u64),
}

/// What the needs of a table cost (`INFO tiering`).
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct NeedCounters {
    /// Needs left above every one before: one a record that waited, and not
    /// one a wake.
    pub left: u64,
    /// Tier files sealed early, each for a need that stood on its last
    /// record.
    pub files_sealed: u64,
}

impl NeedCounters {
    /// Adds another table's.
    pub fn add(&mut self, other: NeedCounters) {
        self.left += other.left;
        self.files_sealed += other.files_sealed;
    }
}

impl TieredTable {
    /// The address a refused write of `len` waits for, and its need left.
    /// `None` where no progress of the head helps.
    pub(super) fn wait_for_room(&mut self, len: &PlaceableLen) -> Option<LogicalAddr> {
        let need = self.space.stall_target(len)?;
        self.leave_need(need);
        Some(need)
    }

    /// The one place a need is left: a write's, a move's, or that of the picker
    /// for the end of an open file whose dead bytes a refused write waits on.
    pub(super) fn leave_need(&mut self, need: LogicalAddr) {
        // Nobody leaves a need above the tail: no seal meets it, and it would
        // seal the hot tail at each turn, a file each. The planted canary
        // leaves it.
        if need > self.space.tail() && !cfg!(inf_canary_need_above_tail) {
            return;
        }
        if need.to_raw() > self.need.address {
            self.need.address = need.to_raw();
            self.need.counters.left += 1;
        }
    }

    /// Whether a need stands above `address`, one of the table's watermarks.
    #[inline]
    pub(super) fn need_above(&self, address: u64) -> bool {
        self.need.address > address && !cfg!(inf_canary_seal_no_need)
    }

    /// The seal reached `ro`. The planted canary ends the need here, so nobody
    /// is left to seal the file that holds it.
    pub(super) fn note_sealed_to(&mut self, ro: u64) {
        if cfg!(inf_canary_need_ends_at_seal) && ro >= self.need.address {
            self.need.address = 0;
        }
    }

    /// Whether the active file is sealed for the need: the region's seal
    /// passed it, all that is sealed is written, and what the file has not
    /// claimed, its last record's frame, is what the need stands on.
    pub(super) fn stall_seal_due<F: SegmentFs>(&self, flush: &TierFlush<F>) -> bool {
        self.need_above(self.space.flushed().to_raw())
            && !self.need_above(self.space.ro_boundary().to_raw())
            && !self.space.flush_work_at(self.flush_start_cursor(flush))
            && !cfg!(inf_canary_no_file_seal)
    }

    /// Marks the active file where [`stall_seal_due`](Self::stall_seal_due),
    /// once a file.
    pub(super) fn mark_stall_seal<F: SegmentFs>(&mut self, flush: &mut TierFlush<F>) {
        if self.stall_seal_due(flush) && flush.seal_marked().is_none() {
            flush.request_stall_seal();
            self.need.counters.files_sealed += 1;
        }
    }

    /// Copy-forward was refused room for the record of `hash` at `addr`: it
    /// leaves `need` as a write does, and its cursor is offered to nobody
    /// until the head is there, or the tail where the need was above it (for
    /// good where there is no such address), or the record is dead.
    pub(super) fn move_waits(&mut self, hash: u64, addr: LogicalAddr, need: Option<LogicalAddr>) {
        let until = match need {
            Some(need) if need <= self.space.tail() => MoveUntil::Head(need.to_raw()),
            Some(need) => MoveUntil::Tail(need.to_raw()),
            None => MoveUntil::Tail(u64::MAX),
        };
        if let Some(need) = need {
            self.leave_need(need);
        }
        // The planted canary reads its record again each turn, and then asks.
        let wait = MoveWait { record: (hash, addr), until };
        self.need.move_wait = (!cfg!(inf_canary_move_reads_then_asks)).then_some(wait);
    }

    /// Whether copy-forward still waits for room. A record that died waits for
    /// none: the scan passes it. A namespace over its disk budget takes
    /// deletes alone, so its tail may stand until compaction goes on.
    pub(super) fn move_waiting(&self) -> bool {
        let Some(MoveWait { record: (hash, addr), until }) = self.need.move_wait else {
            return false;
        };
        let short = match until {
            MoveUntil::Head(need) => self.space.head().to_raw() < need,
            MoveUntil::Tail(need) => self.space.tail().to_raw() < need,
        };
        short && self.index.contains_pair(hash, addr)
    }

    /// The settings that sized the wait moved, or its scan ended: the next
    /// move asks for itself.
    pub(super) fn end_move_wait(&mut self) {
        self.need.move_wait = None;
    }

    /// What the refusals of this table have left, and what they cost.
    #[must_use]
    pub fn need_counters(&self) -> NeedCounters {
        self.need.counters
    }
}
