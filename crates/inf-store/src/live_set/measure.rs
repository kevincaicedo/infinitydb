//! The measure (ADR-0058 A1.4): a recovered file whose dead bytes are a lower
//! bound is read once, whole, and its count set from what the index names of
//! it. Which file is next, how far its scan is and what ends it are here; the
//! table asks the index of each record, and the plane reads.
//!
//! The state lives as long as the scan: a file that empties, that a checkpoint
//! retires or whose node stops takes it along, and a count it did not finish
//! stays the bound it was. A checkpoint's walk stands the scan still, since the
//! bytes of a settle under one come to the count as the walk ends.

use inf_foundation::LogicalAddr;

use super::{FileLiveSet, LiveSet};

/// How often one chunk of a file may come back bad, by the device's error or a
/// frame that fails its check, before the file is passed over.
pub(crate) const MEASURE_ASKS_MAX: u8 = 8;

/// Whether the measure leaves a file alone, and until when.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum PassedOver {
    No,
    /// Its bytes did not come: a landing offers it again.
    UntilLanding,
    /// Its records are not those its slots name: no later scan would differ.
    ThisLife,
}

/// One file's scan.
#[derive(Copy, Clone, Debug)]
pub(super) struct Measure {
    file_id: u32,
    /// Bad reads of the chunk at `at`.
    asks: u8,
    /// Below it every record is counted, in `dead` or in `live`.
    at: u64,
    /// Bytes of the records below `at` that no slot names.
    dead: u64,
    /// Records below `at` that a slot names.
    live: u64,
}

impl Measure {
    fn of(file: &FileLiveSet) -> Measure {
        Measure { file_id: file.id, asks: 0, at: file.base, dead: 0, live: 0 }
    }

    /// The slot of `file`'s record at `addr` is gone. A scan past the record has
    /// counted it live; one that is not will find it dead. A file that no slot
    /// names has no use for its scan.
    pub(super) fn note_slot_gone(
        scan: &mut Option<Measure>,
        file: &FileLiveSet,
        addr: u64,
        len: u64,
    ) {
        let Some(measure) = scan.as_mut().filter(|measure| measure.file_id == file.id) else {
            return;
        };
        if file.live_count == 0 {
            *scan = None;
            return;
        }
        // The planted canaries lose the record behind the scan, or count the one
        // ahead of it, which the scan counts again.
        let behind = addr < measure.at && !cfg!(inf_canary_measure_forgets_below);
        if behind || (addr >= measure.at && cfg!(inf_canary_measure_counts_above)) {
            measure.dead += len;
            measure.live = measure.live.saturating_sub(1);
        }
    }
}

/// What the measures of one life did, for `INFO` (ADR-0058 A1.4).
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct MeasureStats {
    /// Bytes read and counted.
    pub bytes: u64,
    /// Scans that found another number of live records than the file has slots:
    /// each set nothing.
    pub disagreed: u64,
    /// The files that the measure passes over now: those, and the ones whose
    /// bytes did not come.
    pub passed: u64,
}

/// What a chunk under measure held: its whole records.
#[derive(Copy, Clone, Default, Debug)]
pub(crate) struct Measured {
    /// Their bytes.
    pub bytes: u64,
    /// The bytes of those that no slot names.
    pub dead: u64,
    /// How many a slot names.
    pub live: u64,
}

impl FileLiveSet {
    /// Whether the count may be short of a dead byte: the file is not empty and
    /// no scan has made it whole.
    fn is_low(&self) -> bool {
        self.recovered && !self.byte_exact && self.live_count > 0
    }

    /// Whether the file is owed a scan that is not given up.
    pub(crate) fn awaits_measure(&self) -> bool {
        self.is_low() && self.passed == PassedOver::No
    }

    /// The greatest share of the file that may be dead, in 2⁻³² of it: the bytes
    /// counted and, of the rest, as much as the boot took of its slots. A guess
    /// that orders the measure and nothing else: it is the truth where a file's
    /// records are of one length (ADR-0058 A1.1).
    fn share(&self) -> u128 {
        // A slot names a record of a low file, so there are bytes and slots.
        let (len, taken) = (u128::from(self.data_len), u128::from(self.taken));
        let slots = taken + u128::from(self.live_count);
        let known = u128::from(self.dead_bytes);
        // The planted canary orders by what is counted, as the pressure arm does.
        if cfg!(inf_canary_measure_order_by_floor) {
            return (known << 32) / len;
        }
        // 48 bits of address and 2⁴¹ slots leave the shift its room.
        let rest = u128::from(self.copy_bytes()) * taken / slots;
        ((known + rest) << 32) / len
    }
}

impl LiveSet {
    /// The scan to go on with, begun where none is under way: its file, where it
    /// stands and where the file ends. `None` where no file is owed one.
    pub(crate) fn measure_next(&mut self) -> Option<(u32, u64, u64)> {
        if self.measure.is_none() {
            if self.measured_all {
                return None;
            }
            let waiting = self.files.iter().filter(|file| file.awaits_measure());
            // The lowest base of those with the greatest share.
            let shares = waiting.map(|file| (file.share(), file));
            let next = shares.reduce(|a, b| if b.0 > a.0 { b } else { a });
            self.measured_all = next.is_none();
            self.measure = next.map(|(_, file)| Measure::of(file));
        }
        let measure = self.measure?;
        let file = self.by_id(measure.file_id)?;
        Some((file.id, measure.at, file.base + file.data_len))
    }

    /// Whether the scan stands at `addr` of file `id`, which a chunk was read
    /// for: its file may have emptied in the meantime.
    pub(crate) fn measure_stands_at(&self, id: u32, addr: LogicalAddr) -> bool {
        self.measure.is_some_and(|scan| scan.file_id == id && scan.at == addr.to_raw())
    }

    /// The scan is past the `chunk` that began where it stood. At the file's end
    /// the count is set, and set only where the scan found as many live records
    /// as the file has slots. Whether that was the end.
    pub(crate) fn note_measured(&mut self, chunk: Measured) -> bool {
        let Some(measure) = &mut self.measure else { return false };
        if chunk.bytes > 0 {
            measure.asks = 0;
        }
        measure.at += chunk.bytes;
        measure.dead += chunk.dead;
        measure.live += chunk.live;
        self.measured_bytes += chunk.bytes;
        let measure = *measure;
        let Some(file) = self.by_id_mut(measure.file_id) else { return false };
        if measure.at < file.base + file.data_len {
            return false;
        }
        if measure.live == file.live_count {
            file.dead_bytes = measure.dead;
            file.byte_exact = true;
        } else {
            file.passed = PassedOver::ThisLife;
            self.disagreed += 1;
        }
        self.measure = None;
        true
    }

    /// The scan met what is no record of the file: it sets nothing, as one that
    /// found another number of live records.
    pub(crate) fn measure_disagrees(&mut self) {
        self.disagreed += 1;
        self.pass_over(PassedOver::ThisLife);
    }

    /// The chunk that the scan of file `id` stands at came back bad.
    pub(crate) fn measure_read_bad(&mut self, id: u32, addr: LogicalAddr) {
        if !self.measure_stands_at(id, addr) {
            return;
        }
        let Some(measure) = &mut self.measure else { return };
        measure.asks = measure.asks.saturating_add(1);
        // The planted canary asks on, for as long as the file stands.
        if measure.asks >= MEASURE_ASKS_MAX && !cfg!(inf_canary_measure_asks_for_ever) {
            self.pass_over(PassedOver::UntilLanding);
        }
    }

    fn pass_over(&mut self, until: PassedOver) {
        let Some(measure) = self.measure.take() else { return };
        if let Some(file) = self.by_id_mut(measure.file_id) {
            file.passed = until;
        }
    }

    /// A landing offers the measure the files again that it passed over for
    /// their bad reads.
    pub(super) fn offer_passed_over(&mut self) {
        for file in &mut self.files {
            if file.passed == PassedOver::UntilLanding {
                file.passed = PassedOver::No;
                self.measured_all = false;
            }
        }
    }

    fn by_id(&self, id: u32) -> Option<&FileLiveSet> {
        let at = self.files.binary_search_by_key(&id, |file| file.id).ok()?;
        self.files.get(at)
    }

    fn by_id_mut(&mut self, id: u32) -> Option<&mut FileLiveSet> {
        let at = self.files.binary_search_by_key(&id, |file| file.id).ok()?;
        self.files.get_mut(at)
    }

    /// The files whose dead bytes are a lower bound, those passed over with
    /// them, and what is left to read of them. One pass over the table, for
    /// `INFO`.
    #[must_use]
    pub fn low_files(&self) -> (usize, u64) {
        let low = self.files.iter().filter(|file| file.is_low());
        let read = |file: &FileLiveSet| {
            self.measure
                .filter(|scan| scan.file_id == file.id)
                .map_or(0, |scan| scan.at - file.base)
        };
        low.fold((0, 0), |(files, bytes), file| (files + 1, bytes + file.data_len - read(file)))
    }

    /// What the measures of this life did. One pass over the table.
    #[must_use]
    pub fn measure_stats(&self) -> MeasureStats {
        let passed = |file: &&FileLiveSet| file.is_low() && file.passed != PassedOver::No;
        let passed = self.files.iter().filter(passed).count() as u64;
        MeasureStats { bytes: self.measured_bytes, disagreed: self.disagreed, passed }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use inf_log::LiveSetFileEntry;
    use inf_log::flush::TierFileMeta;
    use inf_log::tier::SealReason;

    use super::*;

    const LEN: u64 = 1000;

    /// Files of ten records of 100 bytes, of which each names the slots that the
    /// boot found and those of them that replay took, from its first on.
    fn recovered(files: &[(u64, u64)]) -> LiveSet {
        let end = files.len() as u64 * LEN;
        let catalog: Vec<TierFileMeta> = (0..files.len() as u32)
            .map(|id| TierFileMeta {
                id,
                base: LogicalAddr::from_raw(u64::from(id) * LEN).expect("48-bit"),
                data_len: LEN,
                reason: SealReason::Capacity,
                path: PathBuf::from(format!("tier-{id:06}.itier")),
            })
            .collect();
        let mut live = LiveSet::new(end);
        live.seed_recovered(&catalog, end, 1);
        for (base, &(slots, taken)) in (0..).step_by(LEN as usize).zip(files) {
            assert!((0..slots).all(|at| live.note_ref(base + 100 * at)));
            (0..taken).for_each(|at| live.note_displaced(base + 100 * at));
        }
        live
    }

    /// A chunk of `records` records at the scan's place, of which `live` are.
    fn chunk(records: u64, live: u64) -> Measured {
        Measured { bytes: 100 * records, dead: 100 * (records - live), live }
    }

    fn state(live: &LiveSet, id: usize) -> (u64, bool) {
        let file = &live.files()[id];
        (file.dead_bytes, file.is_byte_exact())
    }

    /// The scan of a file sets its count at the file's end, and until then the
    /// floor stands. An exact file is read no more.
    #[test]
    fn a_whole_scan_sets_the_count_and_a_part_of_one_does_not() {
        let mut live = recovered(&[(10, 4), (10, 1)]);
        assert_eq!(live.low_files(), (2, 2 * LEN));
        assert_eq!(live.measure_next(), Some((0, 0, LEN)));
        assert!(!live.note_measured(chunk(9, 5)));
        let left = LEN + 100;
        assert_eq!((state(&live, 0), live.low_files()), ((32, false), (2, left)), "the floor");
        assert_eq!(live.measure_next(), Some((0, 900, LEN)), "it goes on where it stood");
        assert!(live.note_measured(chunk(1, 1)));
        assert_eq!((state(&live, 0), live.low_files()), ((400, true), (1, LEN)));
        assert_eq!(live.measure_next(), Some((1, LEN, 2 * LEN)), "AGAIN: file 0 is exact");
        assert!(live.note_measured(chunk(10, 9)));
        assert_eq!((state(&live, 1), live.low_files()), ((100, true), (0, 0)));
        assert_eq!(live.measure_next(), None, "AGAIN: an exact file is read again");
        let stats = MeasureStats { bytes: 2 * LEN, disagreed: 0, passed: 0 };
        assert_eq!(live.measure_stats(), stats);
    }

    /// A slot that goes behind the scan was counted live, and its record is dead
    /// now; one ahead of it the scan finds dead by itself (ADR-0058 A1.4). A
    /// slot of another file, below it or above, is none of the scan's.
    #[test]
    fn a_slot_that_goes_during_a_scan_is_counted_once() {
        for (addr, behind) in [(300, true), (400, true), (500, false), (900, false)] {
            let mut live = recovered(&[(10, 1), (10, 2), (10, 1)]);
            assert_eq!(live.measure_next(), Some((1, LEN, 2 * LEN)));
            live.note_measured(chunk(5, 3));
            for dies in [LEN + addr, addr, 2 * LEN + addr] {
                live.note_dead(dies, 100);
            }
            let ahead = u64::from(!behind);
            assert!(live.note_measured(chunk(5, 5 - ahead)));
            assert_eq!(state(&live, 1), (300, true), "the one at {addr}: {:?}", live.files());
        }
    }

    /// A scan that finds another number of live records than the file has slots
    /// sets nothing, and the file is not read again in this life, whatever lands.
    #[test]
    fn a_scan_that_disagrees_sets_nothing() {
        let mut live = recovered(&[(10, 4)]);
        assert!(live.measure_next().is_some());
        assert!(live.note_measured(chunk(10, 7)), "the file's end");
        assert_eq!(state(&live, 0), (32, false), "DISAGREED: a count was set");
        let stats = MeasureStats { bytes: LEN, disagreed: 1, passed: 1 };
        assert_eq!((live.measure_stats(), live.low_files().0), (stats, 1));
        live.commit_retirement();
        assert_eq!((live.measure_next(), live.files()[0].awaits_measure()), (None, false));
        (4..10).for_each(|at| live.note_dead(100 * at, 100));
        assert_eq!(live.measure_stats().passed, 0, "an empty file is owed no count");
    }

    /// Eight bad reads of one chunk, and no fewer, pass a file over until the
    /// next landing. A chunk that came between, or a read for another place,
    /// counts none.
    #[test]
    fn eight_bad_reads_of_a_chunk_pass_its_file_over_until_a_landing() {
        let mut live = recovered(&[(10, 4), (10, 1)]);
        let at = |addr: u64| LogicalAddr::from_raw(addr).expect("48-bit");
        assert_eq!(live.measure_next(), Some((0, 0, LEN)));
        for _ in 1..MEASURE_ASKS_MAX {
            live.measure_read_bad(0, at(0));
            live.measure_read_bad(0, at(100));
            live.measure_read_bad(1, at(0));
        }
        live.note_measured(Measured::default());
        live.note_measured(chunk(1, 0));
        for _ in 1..MEASURE_ASKS_MAX {
            live.measure_read_bad(0, at(100));
        }
        assert_eq!(live.measure_next(), Some((0, 100, LEN)), "seven are not enough");
        live.measure_read_bad(0, at(100));
        assert_eq!(live.measure_next(), Some((1, LEN, 2 * LEN)), "the next file has its turn");
        assert!(live.note_measured(chunk(10, 9)));
        assert_eq!((live.measure_next(), live.measure_stats().passed), (None, 1));
        assert!(!live.files()[0].awaits_measure(), "nobody waits for it");
        live.commit_retirement();
        assert!(live.files()[0].awaits_measure());
        assert_eq!(live.measure_next(), Some((0, 0, LEN)), "a landing offers it again, whole");
    }

    /// Bad reads count while nothing moved: a chunk that did come starts them
    /// again, one too short for a record does not.
    #[test]
    fn a_chunk_that_came_ends_the_count_of_bad_reads() {
        let mut live = recovered(&[(10, 4)]);
        assert!(live.measure_next().is_some());
        let start = LogicalAddr::from_raw(0).expect("48-bit");
        (1..MEASURE_ASKS_MAX).for_each(|_| live.measure_read_bad(0, start));
        live.note_measured(Measured::default());
        live.measure_read_bad(0, start);
        assert_eq!(live.measure_next(), None, "eight, and an empty chunk between");
    }

    /// The scan goes with its file: a file whose last slot went is dead, and no
    /// count of it is needed.
    #[test]
    fn the_last_slot_that_goes_takes_the_scan_along() {
        let mut live = recovered(&[(2, 1), (10, 1)]);
        assert_eq!(live.measure_next(), Some((0, 0, LEN)));
        live.note_dead(100, 100);
        assert!(!live.measure_stands_at(0, LogicalAddr::from_raw(0).expect("48-bit")));
        assert!(!live.note_measured(chunk(1, 1)), "a chunk that came late counts nothing");
        assert_eq!(live.measure_next(), Some((1, LEN, 2 * LEN)));
    }

    /// The file with the greatest share of its slots taken is read first: by the
    /// count alone it would be the one with the most dead bytes known, which
    /// says how long its records are and not how many went. The lowest base of
    /// two alike.
    #[test]
    fn the_file_with_the_greatest_share_taken_is_measured_first() {
        // By the floor, eight bytes a slot: 24, 16, 16 and 40 of a thousand. By
        // the share: 3 of 10 taken, 2 of 3, 2 of 3 and 5 of 10.
        let mut live = recovered(&[(10, 3), (3, 2), (3, 2), (10, 5)]);
        let mut order = Vec::new();
        while let Some((id, ..)) = live.measure_next() {
            order.push(id);
            let left = live.files()[id as usize].live_count;
            assert!(live.note_measured(chunk(10, left)));
        }
        assert_eq!(order, [1, 2, 3, 0], "ORDER: by what is counted, not by the share taken");
    }

    /// What the entry holds is dead whatever was taken: of two files that replay
    /// took alike the one with more known dead is read first.
    #[test]
    fn known_dead_bytes_add_to_the_share() {
        let mut live = recovered(&[(10, 1), (10, 1)]);
        let entry =
            LiveSetFileEntry { file_id: 1, data_len: LEN, dead_bytes: 500, byte_exact: false };
        live.restore_entry(&entry);
        assert_eq!(live.measure_next(), Some((1, LEN, 2 * LEN)));
        // A file of which every byte is counted dead beside a slot is a corrupt
        // image's: its share is whole and no more.
        let whole = LiveSetFileEntry { dead_bytes: LEN, ..entry };
        live.restore_entry(&whole);
        assert_eq!(live.files()[1].share(), 1 << 32);
    }
}
