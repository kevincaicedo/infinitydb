//! The rooms of a disk budget (ADR-0266 D2): one sum, and a line on it for the
//! writes that add live bytes and one for the rewrites, which add none.

use inf_foundation::LogicalAddr;

use super::TieredTable;
use crate::limits::{disk_adds_line_bytes, disk_rewrite_room_bytes, disk_rewrites_line_bytes};

/// By which line a placement asks for its bytes. A rewrite is made from the record
/// it displaces alone, so no write that adds live bytes asks the higher line.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct DiskLine {
    rewrites: bool,
}

impl DiskLine {
    /// A new key, a longer value, a promotion, or a write whose key is not known
    /// to be held.
    pub(super) const ADDS: DiskLine = DiskLine { rewrites: false };

    /// The rewrites' line itself, for the question of a refused one's room.
    pub(super) const REWRITES: DiskLine = DiskLine { rewrites: true };

    /// `bytes` on the disk in the place of a record that takes `displaced`.
    const fn over(displaced: u64, bytes: u64) -> DiskLine {
        // The planted canary has a longer value for a rewrite.
        DiskLine { rewrites: bytes <= displaced || cfg!(inf_canary_growth_as_a_rewrite) }
    }

    pub(super) const fn rewrites(self) -> bool {
        self.rewrites
    }
}

/// What the disk holds and is owed, against the settings, as of one look.
#[derive(Copy, Clone, Debug)]
pub(super) struct DiskSums {
    pub budget: u64,
    /// `r`, the rewrite room.
    pub room: u64,
    /// The bytes on the disk and those that no file holds yet.
    pub gross: u64,
    /// Those on their way out: what a copy and its source both hold until a landing
    /// gives the source up, and then all of the source until its unlink is done.
    pub coming: u64,
    /// The dead bytes of the mutable region.
    pub region_dead: u64,
    /// The live bytes of the file taken past the budget, till it has left the disk.
    pub past: u64,
    /// What the scan under way may still copy.
    pub left_to_copy: u64,
}

/// `line − sum`, below 0 where the sum stands above the line. Each is taken as at
/// most a quarter of the 64-bit range, so that a difference of two rooms has a value.
fn below(line: u64, sum: u64) -> i64 {
    const MOST: i64 = i64::MAX / 2;
    let part = |bytes: u64| i64::try_from(bytes).map_or(MOST, |bytes| bytes.min(MOST));
    part(line) - part(sum)
}

impl DiskSums {
    /// The bytes that writes which add live bytes may still take. The dead bytes
    /// of the region stand against none; those behind it do, since they are about
    /// to be filed.
    pub(super) fn room_for_adds(&self) -> i64 {
        // Canaries: the region's dead bytes count as bytes to come, and a slice of
        // the capacity goes to the rewrites before copies have files of their own.
        let dead = if cfg!(inf_canary_region_dead_counted) { 0 } else { self.region_dead };
        let lowered = if cfg!(inf_canary_adds_line_lowered) { self.room } else { 0 };
        let line = disk_adds_line_bytes(self.budget) - lowered;
        let net = below(line, self.gross - dead);
        if cfg!(inf_canary_net_alone) {
            return net;
        }
        net.min(below(disk_rewrites_line_bytes(self.budget), self.gross))
    }

    /// The bytes that rewrites may still take. While a refused add `waits` they
    /// stop the rewrite room above the adds' line, or steady ones would take all
    /// that a landing gives between the two lines.
    pub(super) fn room_for_rewrites(&self, waits: bool) -> i64 {
        let mut line = disk_rewrites_line_bytes(self.budget);
        if waits && !cfg!(inf_canary_rewrites_starve_adds) {
            line = line.min(disk_adds_line_bytes(self.budget).saturating_add(self.room));
        }
        let net = below(line.saturating_add(self.coming), self.gross);
        if cfg!(inf_canary_caps_no_copies) {
            return net;
        }
        net.min(below(self.top(), self.gross))
    }

    /// Where the disk ends for a rewrite: the budget with the larger of the
    /// rewrite room and the file taken past it, less what the scan under way will
    /// still add. Never below the adds' line, which takes no part of a copy off.
    fn top(&self) -> u64 {
        // The planted canary leaves the rest of a copy to the rewrites.
        let left = if cfg!(inf_canary_scan_left_uncounted) { 0 } else { self.left_to_copy };
        let top = self.budget.saturating_add(self.room.max(self.past)).saturating_sub(left);
        top.max(disk_adds_line_bytes(self.budget))
    }

    /// The same, once the region's dead bytes are gone.
    fn without_the_regions_dead(self) -> DiskSums {
        DiskSums { gross: self.gross - self.region_dead, region_dead: 0, ..self }
    }
}

impl TieredTable {
    /// The sums at `used` bytes on the disk, as the last look counted them. A byte
    /// below the end of what was filed then is in `used`, claimed by a frame or not.
    pub(super) fn disk_sums(&self, used: u64) -> DiskSums {
        // The planted canary counts the open file's last round twice.
        let filed = if cfg!(inf_canary_round_counted_twice) {
            self.space.flushed().to_raw()
        } else {
            self.disk_admit.filed
        };
        // The planted canary has the source off the disk at its landing.
        let given_up =
            if cfg!(inf_canary_landing_ends_the_file) { 0 } else { self.disk_admit.given_up() };
        DiskSums {
            budget: self.disk_budget_bytes,
            room: self.disk_rewrite_room(),
            gross: used.saturating_add(self.space.tail().to_raw() - filed),
            coming: self.live.coming_bytes().saturating_add(given_up),
            region_dead: self.region_dead,
            past: self.live.past_bytes(),
            left_to_copy: self.compact.map_or(0, |cur| self.live.left_to_copy(cur.file())),
        }
    }

    /// Record bytes alive in this table, its extents' device bytes with them. A
    /// pass over the files, the extents and what died between the seal and the
    /// files, so asked of a refused write and never of one let in.
    fn disk_live(&self) -> u64 {
        let (filed, tail) = (self.live.filed_end(), self.space.tail().to_raw());
        // The region's dead are a count: asked each turn a write stands refused,
        // the spans of a whole region would be walked each time.
        let sealed_dead = self.live.pending_dead_in(filed, self.space.ro_boundary().to_raw());
        let unfiled = (tail - filed) - sealed_dead - self.region_dead;
        let extents = self.extents.live_disk_bytes();
        self.live.filed_live_bytes().saturating_add(unfiled).saturating_add(extents)
    }

    /// Whether a write of `bytes` fits its line once all that is dead is given
    /// back: what is asked before one is remembered as refused, and at each turn
    /// it stays so (ADR-0266 D6). Judged of the live bytes at the turn's first
    /// question.
    pub(super) fn dead_bytes_would_do(&mut self, bytes: u64, line: DiskLine) -> bool {
        // The planted canary remembers each refused write.
        if cfg!(inf_canary_remembers_what_nothing_lets_in) {
            return bytes <= disk_adds_line_bytes(self.disk_budget_bytes);
        }
        let limit = match line.rewrites() {
            true => disk_rewrites_line_bytes(self.disk_budget_bytes),
            false => disk_adds_line_bytes(self.disk_budget_bytes),
        };
        let live = self.disk_admit.live.unwrap_or_else(|| self.disk_live());
        self.disk_admit.live = Some(live);
        live.saturating_add(bytes) <= limit
    }

    /// Whether a refused write goes in once the region's dead bytes alone are
    /// gone, and no sealed byte is left for a flush to file first: the region is
    /// cut for that and for nothing else, since each hot key leaves with it
    /// (ADR-0266 D6).
    pub(super) fn the_regions_dead_would_do(&self) -> bool {
        // The planted canary cuts it for a table that is all live.
        if cfg!(inf_canary_cuts_for_all_live) {
            return self.disk_admit.refused_add.max(self.disk_admit.refused_rewrite) > 0;
        }
        if self.region_dead == 0 || self.space.flush_work_at(self.live.filed_end()) {
            return false;
        }
        let without = self.disk_sums(self.disk_admit.used).without_the_regions_dead();
        let (add, rewrite) = (self.disk_admit.refused_add, self.disk_admit.refused_rewrite);
        let fits = |bytes: u64, room: i64| bytes > 0 && i128::from(bytes) <= i128::from(room);
        fits(add, without.room_for_adds()) || fits(rewrite, without.room_for_rewrites(add > 0))
    }

    /// By which line `bytes` are asked in the place of `old`, where one is held.
    pub(super) fn line_of(&self, old: Option<(LogicalAddr, usize)>, bytes: u64) -> DiskLine {
        old.map_or(DiskLine::ADDS, |old| self.line_over(old, bytes))
    }

    /// By which line `bytes` in the place of `old`, a record's address and length,
    /// are asked: in device bytes, an extent's with its record's.
    pub(super) fn line_over(&self, old: (LogicalAddr, usize), bytes: u64) -> DiskLine {
        let (addr, len) = (old.0, old.1 as u64);
        if bytes <= len {
            return DiskLine::over(len, bytes);
        }
        let extent = self.extents.sole_device_bytes_at(addr.to_raw());
        DiskLine::over(len.saturating_add(extent), bytes)
    }

    /// The seal passes the region's oldest bytes, up to `to`: what is dead among
    /// them is on its way to a file.
    pub(super) fn advance_region(&mut self, to: LogicalAddr) {
        let ro = self.space.ro_boundary().to_raw();
        self.region_dead -= self.live.pending_dead_in(ro, to.to_raw());
        self.space.advance_ro_boundary(to);
    }

    /// Dead record bytes of the mutable region (`INFO tiering`).
    #[must_use]
    pub fn disk_region_dead(&self) -> u64 {
        self.region_dead
    }

    /// Where a write that adds live bytes stops, in bytes of this cell; 0 without
    /// a budget (`INFO tiering`).
    #[must_use]
    pub fn disk_adds_limit(&self) -> u64 {
        disk_adds_line_bytes(self.disk_budget_bytes)
    }

    /// The rewrite room of the settings in force, 0 without a budget
    /// (`INFO tiering`).
    #[must_use]
    pub fn disk_rewrite_room(&self) -> u64 {
        disk_rewrite_room_bytes(self.disk_budget_bytes, self.demote.mutable_target_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The difference of two rooms has a value, whatever a counter holds.
    #[test]
    fn a_room_has_a_value_at_the_ends_of_the_counters() {
        let ends = [0, i64::MAX as u64, u64::MAX];
        for [line, sum] in ends.into_iter().flat_map(|line| ends.map(|sum| [line, sum])) {
            assert!(below(line, sum).checked_sub(below(sum, line)).is_some(), "{line} {sum}");
        }
    }

    /// Rewrites go on to their own line, and stop the rewrite room above the adds'
    /// one only while a refused add waits (ADR-0266 D2).
    #[test]
    fn rewrites_stop_short_of_their_line_for_an_add_that_waits_alone() {
        let sums = DiskSums {
            budget: 1_000,
            room: 10,
            gross: 955,
            coming: 0,
            region_dead: 0,
            past: 0,
            left_to_copy: 0,
        };
        assert_eq!([false, true].map(|waits| sums.room_for_rewrites(waits)), [35, 5]);
        assert_eq!(sums.room_for_adds(), -5);
    }

    /// Beside files that wait copied for their landing the disk's top is what binds
    /// the rewrites, and a copy under way still has to add its rest below it
    /// (ADR-0266 D3): that much is not theirs. What the top never takes is a room
    /// that the adds' line leaves.
    #[test]
    fn a_copy_under_way_keeps_the_rest_of_its_bytes_from_the_rewrites() {
        let sums = DiskSums {
            budget: 1_000,
            room: 100,
            gross: 1_000,
            coming: 300,
            region_dead: 0,
            past: 0,
            left_to_copy: 0,
        };
        assert_eq!(sums.room_for_rewrites(false), 100, "VACUOUS: the top does not bind");
        let under_way = DiskSums { left_to_copy: 80, ..sums };
        assert_eq!(under_way.room_for_rewrites(false), 20, "GIVEN AWAY: the rest of a copy");
        let long = DiskSums { left_to_copy: 500, gross: 940, ..sums };
        assert_eq!(long.room_for_rewrites(false), 10, "below the adds' line");
        // One file taken past the budget may add all that lives in it.
        let past = DiskSums { past: 250, left_to_copy: 80, ..sums };
        assert_eq!(past.room_for_rewrites(false), 170);
    }
}
