//! The table's half of the measure (ADR-0058 A1.4): whose turn the one read
//! chain is, what a chunk's records are by the index, and what an entry of a
//! checkpoint's live-set section says. It moves nothing and frees nothing, so
//! the worst a wrong count costs is a wrong pick.

use inf_foundation::LogicalAddr;
use inf_log::LiveSetFileEntry;

use super::TieredTable;
use super::compact::{CompactionApplied, CompactionWork};
use crate::live_set::Measured;

/// Whose the next turn of the read chain is where compaction and the measure
/// both have work: they alternate, so writes without end keep no count low for
/// good. While a write stands refused compaction has each turn it can use.
#[derive(Copy, Clone, Default, Debug)]
pub(super) struct Turns {
    /// Where compaction's read began, if the last turn was compaction's.
    copied: Option<(u32, LogicalAddr)>,
}

impl TieredTable {
    /// The turn's read: compaction's `copy`, or the measure's, of at most
    /// `max_bytes`. Asked with no walk out, which stands both still.
    pub(super) fn take_turn(&mut self, copy: CompactionWork, max_bytes: u64) -> CompactionWork {
        let asked = match copy {
            CompactionWork::Read { file_id, addr, .. } => Some((file_id, addr)),
            CompactionWork::Measure { .. } | CompactionWork::Idle => None,
        };
        // A copy that asks where it asked last had no use for its turn: no room
        // at the tail, or a chunk that came back bad.
        let refused = self.disk_admit.refused();
        let yields = asked.is_none()
            // The planted canary measures where compaction has no work alone.
            || (self.turns.copied.is_some_and(|last| !refused || asked == Some(last))
                && !cfg!(inf_canary_measure_waits_for_idle));
        if yields && let Some((file_id, at, end)) = self.live.measure_next() {
            self.turns.copied = None;
            let addr = LogicalAddr::from_raw(at).expect("scan cursor is 48-bit");
            return CompactionWork::Measure { file_id, addr, len: (end - at).min(max_bytes) };
        }
        self.turns.copied = asked;
        copy
    }

    /// Counts one chunk of the file under measure: its whole records, each live
    /// where a slot names it and dead where none does. The chunk must have been
    /// read for the scan that stands; one that comes back after its file emptied
    /// is `stale`, and one that comes back under a checkpoint's walk is read
    /// again after it. At the file's end its count is set
    /// ([`CompactionApplied::file_scanned`]).
    pub fn measure_apply(
        &mut self,
        file_id: u32,
        chunk_addr: LogicalAddr,
        bytes: &[u8],
    ) -> CompactionApplied {
        let mut applied = CompactionApplied::default();
        if !self.live.measure_stands_at(file_id, chunk_addr) {
            applied.stale = true;
            return applied;
        }
        // The planted canary counts on under a walk, which then adds what
        // settled under it to a count that has it.
        if self.space.walk_watermark().is_some() && !cfg!(inf_canary_measure_ends_under_walk) {
            applied.walk_out = true;
            return applied;
        }
        let Some((_, at, end)) = self.live.measure_next() else { return applied };
        let left = usize::try_from(end - at).unwrap_or(usize::MAX);
        // The last frame of a file is read whole: what is past its data is none.
        let window = bytes.len().min(left);
        let mut chunk = Measured::default();
        let mut off = 0usize;
        while off + TieredTable::RECORD_HEADER_LEN <= window {
            let len = crate::record::encoded_len_from_header(&bytes[off..]);
            if off + len > left {
                return self.no_record_of_the_file();
            }
            if off + len > window {
                applied.need = len as u64;
                break;
            }
            let parts = TieredTable::decode_record(&bytes[off..off + len]);
            let addr = LogicalAddr::from_raw(at + off as u64).expect("in-range address");
            if self.index.contains_pair(self.hash_key(parts.key), addr) {
                chunk.live += 1;
            } else {
                chunk.dead += len as u64;
            }
            off += len;
        }
        // The last record ends where its file does: less than a header is none.
        if (1..TieredTable::RECORD_HEADER_LEN).contains(&(left - off)) {
            return self.no_record_of_the_file();
        }
        chunk.bytes = off as u64;
        applied.consumed = chunk.bytes;
        applied.file_scanned = self.live.note_measured(chunk);
        applied
    }

    /// The scan met what is no record of its file, whose slots cannot be told
    /// from what is read: the file is passed over in this life.
    fn no_record_of_the_file(&mut self) -> CompactionApplied {
        self.live.measure_disagrees();
        CompactionApplied { file_scanned: true, ..CompactionApplied::default() }
    }

    /// The chunk read for the scan of file `file_id` at `addr` came back bad: the
    /// device erred, or a frame failed its check. After eight the file is passed
    /// over until the next landing. A place refused in the queue, a paced turn
    /// and a walk are none, or load alone would pass over a sound file.
    pub fn measure_read_bad(&mut self, file_id: u32, addr: LogicalAddr) {
        self.live.measure_read_bad(file_id, addr);
    }

    /// The entries of a checkpoint's live-set section, from file `from` on in the
    /// order of their ids: the one place an entry is made, since what its flag
    /// says is the walk's to know (ADR-0058 A1.3).
    ///
    /// # Panics
    /// Panics when no walk is pinned
    /// ([`begin_ckpt_walk`](Self::begin_ckpt_walk) first).
    pub fn live_set_entries(&self, from: u32) -> impl Iterator<Item = LiveSetFileEntry> + '_ {
        let latch = self.walk_latch();
        let files = self.live.files();
        let files = &files[files.partition_point(|file| file.id < from)..];
        files.iter().map(move |file| file.entry(latch.refs_end(), latch.winners()))
    }
}

#[cfg(test)]
mod tests {
    use inf_log::TierFlush;
    use inf_log::fs::mem::MemFs;

    use super::*;
    use crate::live_set::MeasureStats;
    use crate::tiered::TierFileBytes;
    use crate::tiered::compact::CompactionConfig;
    use crate::tiered::compact::tests::{Cold, PAGE, cold_table_missing, recovered_flush};
    use crate::tiered::replay::Displaced;

    /// A table after a crash: tier files of strings, the slots of which replay
    /// took some, and the turns of its one read chain.
    struct Boot {
        table: TieredTable,
        flush: TierFlush<MemFs>,
        cold: Vec<Cold>,
        /// Each file's end in `cold`.
        ends: Vec<usize>,
        bytes: Vec<u8>,
        /// How much a turn reads.
        turn_bytes: u64,
    }

    /// A turn: whose it was, and the file and address it read at.
    #[derive(Copy, Clone, PartialEq, Eq, Debug)]
    enum Turn {
        Copy(u32, u64),
        Measure(u32, u64),
        Idle,
    }

    impl Boot {
        /// `files`, a string of each length in each.
        fn of(files: &[&[usize]]) -> Boot {
            Boot::missing(files, |_| false)
        }

        /// The same, of which the checkpoint names no `missing` record.
        fn missing(files: &[&[usize]], missing: impl Fn(usize) -> bool) -> Boot {
            let (table, cold) = cold_table_missing(63 * PAGE, files, missing);
            let ends: Vec<usize> = files
                .iter()
                .scan(0, |end, file| {
                    *end += file.len();
                    Some(*end)
                })
                .collect();
            let mut boot = Boot {
                table,
                flush: recovered_flush(&[]),
                bytes: cold.iter().flat_map(|record| record.image.clone()).collect(),
                cold,
                ends,
                turn_bytes: 1 << 20,
            };
            let lens: Vec<u64> = (0..files.len()).map(|file| boot.file_bytes(file)).collect();
            boot.flush = recovered_flush(&lens);
            boot
        }

        fn records(&self, file: usize) -> std::ops::Range<usize> {
            let start = file.checked_sub(1).map_or(0, |before| self.ends[before]);
            start..self.ends[file]
        }

        fn len(&self, record: usize) -> u64 {
            self.cold[record].image.len() as u64
        }

        fn file_bytes(&self, file: usize) -> u64 {
            self.records(file).map(|record| self.len(record)).sum()
        }

        /// Replay takes the slot of `record`: its marker says no length.
        fn take(&mut self, record: usize) {
            let Cold { hash, addr, .. } = self.cold[record];
            assert_eq!(self.table.replay_displace(hash, addr), Displaced::Removed);
        }

        /// The running node's own delete of `record`, wherever it lies now.
        fn delete(&mut self, record: usize) {
            let Cold { hash, addr, .. } = self.cold[record];
            self.table.delete(hash, addr, self.cold[record].image.len());
        }

        /// The bytes of `file` that no slot names, from the records themselves.
        fn truth(&self, file: usize) -> u64 {
            let named = |record: &usize| {
                let Cold { hash, addr, .. } = self.cold[*record];
                self.table.contains_pair(hash, addr)
            };
            self.records(file).filter(|record| !named(record)).map(|record| self.len(record)).sum()
        }

        /// The count of `file`, and whether it is exact.
        fn count(&self, file: usize) -> (u64, bool) {
            let file = &self.table.live_set().files()[file];
            (file.dead_bytes, file.is_byte_exact())
        }

        fn ask(&mut self, pressure: bool) -> CompactionWork {
            self.table.compaction_work(&self.flush, pressure, self.turn_bytes)
        }

        fn chunk(&self, addr: LogicalAddr, len: u64) -> Vec<u8> {
            let at = usize::try_from(addr.to_raw()).expect("fits");
            self.bytes[at..at + usize::try_from(len).expect("fits")].to_vec()
        }

        fn turn(&mut self, pressure: bool) -> Turn {
            match self.ask(pressure) {
                CompactionWork::Read { file_id, addr, len } => {
                    let chunk = self.chunk(addr, len);
                    self.table.compaction_apply(file_id, addr, &chunk);
                    Turn::Copy(file_id, addr.to_raw())
                }
                CompactionWork::Measure { file_id, addr, len } => {
                    let chunk = self.chunk(addr, len);
                    self.table.measure_apply(file_id, addr, &chunk);
                    Turn::Measure(file_id, addr.to_raw())
                }
                CompactionWork::Idle => Turn::Idle,
            }
        }

        /// A table whose compaction starts at `pct` dead.
        fn dead_ratio(&mut self, pct: u8) {
            let slice_bytes = self.table.compaction_config().slice_bytes;
            self.table.set_compaction_config(CompactionConfig { dead_ratio_pct: pct, slice_bytes });
        }
    }

    /// After a crash the count of a file is its floor; one read of it, a chunk a
    /// turn, makes it the bytes that no slot names, and it is read no more
    /// (ADR-0058 A1.4). A record longer than a turn is read whole.
    #[test]
    fn a_file_that_replay_took_from_is_counted_whole_by_one_read() {
        let mut boot = Boot::of(&[&[1, 40, 300, 7, 1000, 90], &[5; 4]]);
        [1, 4].into_iter().for_each(|record| boot.take(record));
        boot.dead_ratio(100);
        boot.turn_bytes = 128;
        assert_eq!(boot.count(0), (16, false), "two slots, eight bytes each");
        let mut turns = 0;
        while let CompactionWork::Measure { file_id, addr, len } = boot.ask(false) {
            let applied = boot.table.measure_apply(file_id, addr, &boot.chunk(addr, len));
            // As the pump does: a record longer than the chunk is asked for alone.
            if applied.need > 0 {
                let next = addr.to_raw() + applied.consumed;
                let addr = LogicalAddr::from_raw(next).expect("48-bit");
                let whole = boot.chunk(addr, applied.need);
                let applied = boot.table.measure_apply(file_id, addr, &whole);
                assert_eq!((applied.consumed, applied.need), (whole.len() as u64, 0));
            }
            turns += 1;
        }
        assert!(turns > 3, "VACUOUS: {turns} turns");
        assert_eq!(boot.count(0), (boot.truth(0), true));
        assert_eq!(boot.count(0).0, boot.len(1) + boot.len(4));
        // The other file is low too: the boot had no entry for it.
        assert_eq!(boot.count(1), (0, true));
        let read = boot.file_bytes(0) + boot.file_bytes(1);
        let stats = MeasureStats { bytes: read, disagreed: 0, passed: 0 };
        assert_eq!(boot.table.live_set().measure_stats(), stats, "each byte once");
        assert_eq!((boot.turn(false), boot.turn(false)), (Turn::Idle, Turn::Idle));
    }

    /// Records that die while their file is under measure, behind the scan and
    /// ahead of it, at each step: the count at its end is the truth, and as each
    /// later one dies it stays so.
    #[test]
    fn records_that_die_under_a_measure_are_counted_once() {
        const RECORDS: usize = 12;
        for (step, dies) in (0..RECORDS).flat_map(|step| (0..RECORDS).map(move |d| (step, d))) {
            let mut boot = Boot::of(&[&[30; RECORDS]]);
            boot.take(5);
            boot.dead_ratio(100);
            boot.turn_bytes = boot.len(0);
            for _ in 0..step {
                assert!(matches!(boot.turn(false), Turn::Measure(..)));
            }
            if dies != 5 {
                boot.delete(dies);
            }
            while boot.turn(false) != Turn::Idle {}
            assert_eq!(boot.count(0), (boot.truth(0), true), "record {dies} at step {step}");
            boot.delete(usize::from(dies == 0));
            assert_eq!(boot.count(0), (boot.truth(0), true));
        }
    }

    /// Compaction takes the file that is under measure: what it moves out is a
    /// slot gone, behind the scan as ahead of it. Once it moved the last one the
    /// scan is gone too, and its late chunk counts nothing.
    #[test]
    fn a_file_that_compaction_empties_takes_its_measure_along() {
        let mut boot = Boot::of(&[&[30; 8]]);
        boot.take(0);
        boot.turn_bytes = 2 * boot.len(0);
        let mut turns: Vec<Turn> = (0..5).map(|_| boot.turn(true)).collect();
        turns.retain(|turn| matches!(turn, Turn::Measure(..)));
        assert_eq!(turns.len(), 2, "VACUOUS: the scan stands at its file's middle");
        let CompactionWork::Measure { file_id, addr, len } = boot.ask(true) else {
            panic!("the measure has every other turn")
        };
        let late = boot.chunk(addr, len);
        assert_eq!(boot.turn(true), Turn::Copy(0, 6 * boot.len(0)));
        assert!(boot.table.measure_apply(file_id, addr, &late).stale, "its file is dead");
        assert_eq!(boot.turn(true), Turn::Idle);
        assert_eq!(boot.count(0), (boot.file_bytes(0), true), "an empty file needs no read");
        assert_eq!(boot.table.live_set().measure_stats().disagreed, 0);
    }

    /// A chunk that comes back after every record of its file died is counted for
    /// no other file, whose scan has its own first chunk to read.
    #[test]
    fn a_chunk_of_a_file_that_died_counts_for_no_other() {
        let mut boot = Boot::of(&[&[30; 2], &[30; 2]]);
        boot.take(0);
        boot.dead_ratio(100);
        let CompactionWork::Measure { file_id, addr, len } = boot.ask(false) else {
            panic!("the file is low")
        };
        let late = boot.chunk(addr, len);
        boot.delete(1);
        assert!(boot.table.measure_apply(file_id, addr, &late).stale);
        assert_eq!(boot.table.live_set().measure_stats().bytes, 0, "nothing was counted");
        let CompactionWork::Measure { file_id: 1, addr, len } = boot.ask(false) else {
            panic!("the other file has its turn")
        };
        let padded = [boot.chunk(addr, len), vec![0; 512]].concat();
        assert!(boot.table.measure_apply(1, addr, &padded).file_scanned);
        assert_eq!(boot.count(1), (0, true), "a file's padding is no record of it");
        // The checkpoint's section resumes at the file it stopped before.
        boot.table.begin_ckpt_walk(1);
        for (from, ids) in [(0, &[0, 1][..]), (1, &[1]), (2, &[])] {
            let entries = boot.table.live_set_entries(from).map(|entry| entry.file_id);
            assert_eq!(entries.collect::<Vec<_>>(), ids, "from file {from}");
        }
    }

    /// A walk that begins while a chunk is read stands the measure still, and
    /// what settles under it is counted by the file's own count alone until it
    /// ends (ADR-0260 D9). The scan then goes on where it stood.
    #[test]
    fn a_walk_stands_the_measure_still() {
        let mut boot = Boot::of(&[&[30; 4]]);
        boot.take(3);
        boot.dead_ratio(100);
        let CompactionWork::Measure { file_id, addr, len } = boot.ask(false) else {
            panic!("the file is low")
        };
        let chunk = boot.chunk(addr, len);
        boot.table.begin_ckpt_walk(1);
        let settled = &boot.cold[1];
        let (hash, at, bytes) = (settled.hash, settled.addr, settled.image.len() as u64);
        assert!(boot.table.index.remove_if_present(hash, at));
        boot.table.live.note_settled_under_walk(at.to_raw(), bytes);
        let applied = boot.table.measure_apply(file_id, addr, &chunk);
        assert_eq!((applied.walk_out, applied.consumed), (true, 0), "UNDER A WALK");
        assert_eq!(boot.turn(false), Turn::Idle, "UNDER A WALK: a chunk is asked for");
        boot.table.end_ckpt_walk();
        assert_eq!(boot.turn(false), Turn::Measure(0, 0));
        assert_eq!(boot.count(0), (boot.truth(0), true));
    }

    /// Bytes that are no record of the file: the scan is given up at once, and
    /// no count is set of them.
    #[test]
    fn a_record_past_its_files_end_ends_the_scan() {
        let mut boot = Boot::of(&[&[30; 2], &[300]]);
        boot.take(0);
        boot.dead_ratio(100);
        let CompactionWork::Measure { file_id, addr, .. } = boot.ask(false) else {
            panic!("the file is low")
        };
        let longer = boot.cold[2].image.clone();
        let applied = boot.table.measure_apply(file_id, addr, &longer);
        assert!(applied.ends_chain() && applied.consumed == 0, "{applied:?}");
        assert_eq!(boot.count(0), (8, false), "the floor stands");
        let stats = boot.table.live_set().measure_stats();
        assert_eq!((stats.disagreed, stats.passed), (1, 1));
        assert!(matches!(boot.turn(false), Turn::Measure(1, _)), "the next file has its turn");
    }

    /// Bytes that are no record of the file, at its end: a record that says it
    /// runs past it, and one that says it ends a few bytes before it. No scan
    /// goes on for ever and no count is set, so the write that a full table
    /// refused waits for no such file: the one beside it is copied out, and its
    /// landing lets the write in.
    #[test]
    fn a_file_whose_records_do_not_fill_it_holds_no_refused_write() {
        const LEN: usize = 30;
        for last in [LEN + 1, LEN + 200, LEN - 1, LEN - 7] {
            // Of the first file a record is dead, and nothing tells the boot.
            let mut boot = Boot::missing(&[&[LEN; 4], &[LEN; 4]], |record| record == 0);
            let end = usize::try_from(boot.file_bytes(0)).expect("fits");
            let key = TieredTable::decode_record(&boot.cold[3].image).key.to_vec();
            let spec = crate::record::RecordSpec {
                key: &key,
                value: &vec![b'v'; last],
                version: 1,
                expire_at_ms: None,
                kind: crate::record::RecordKind::String { raw: true },
            };
            let mut image = vec![0; spec.encoded_len()];
            spec.write(&mut image);
            image.resize(boot.cold[3].image.len(), 0);
            boot.bytes[end - image.len()..end].copy_from_slice(&image);
            [4, 5].into_iter().for_each(|record| boot.delete(record));

            boot.table.set_disk_budget(1 << 20);
            let full = boot.table.disk_adds_limit();
            boot.table.refresh_disk_admission(TierFileBytes::standing(full));
            assert!(
                boot.table.full_for(b"new", 30, true, None).is_some(),
                "VACUOUS: nothing is refused"
            );
            let turns: Vec<Turn> = (0..16).map(|_| boot.turn(true)).collect();
            assert_eq!(turns.last(), Some(&Turn::Idle), "WAITS: {last}: {turns:?}");
            let scans = turns.iter().filter(|turn| matches!(turn, Turn::Measure(0, _)));
            assert_eq!(scans.count(), 1, "{last}: {turns:?}");
            let stats = boot.table.live_set().measure_stats();
            assert_eq!((stats.disagreed, stats.passed), (1, 1), "{last}");
            assert_eq!(boot.count(0), (0, false), "the count stays what it was");
            assert_eq!(boot.count(1), (boot.file_bytes(1), true), "the other is copied out");
            assert!(boot.table.landing_owed().is_some(), "a landing gives it back");
            let left = full - boot.file_bytes(1);
            boot.table.refresh_disk_admission(TierFileBytes::standing(left));
            assert_eq!(
                boot.table.full_for(b"new", 30, true, None),
                None,
                "{last}: the write is let in"
            );
            // Unlike a file whose bytes did not come: it would read the same.
            boot.table.commit_retirement();
            assert_eq!(boot.turn(true), Turn::Idle, "AGAIN: {last}: a landing offers it");
        }
    }

    /// Compaction and the measure take turns, so a table that is always half
    /// dead somewhere has its other files counted. While a write stands refused
    /// compaction has every turn, but one that it could not use: its next chunk
    /// is the one it asked for before.
    #[test]
    fn the_measure_has_every_other_turn_and_none_beside_a_refused_write() {
        let half: &[usize] = &[30; 8];
        let boot = || {
            let mut boot = Boot::of(&[half, half, half]);
            (0..4).chain(8..12).for_each(|record| boot.delete(record));
            boot.take(16);
            boot.turn_bytes = 2 * boot.len(0);
            boot
        };
        let step = 2 * boot().len(0);
        let mut free = boot();
        let turns: Vec<Turn> = (0..5).map(|_| free.turn(false)).collect();
        let expect = [
            Turn::Copy(0, 0),
            Turn::Measure(0, 0),
            Turn::Copy(0, step),
            Turn::Measure(0, step),
            Turn::Copy(0, 2 * step),
        ];
        assert_eq!(turns, expect, "WAITS: the measure has no turn beside compaction");

        let mut refused = boot();
        refused.table.disk_admit.refused_add = 1;
        let turns: Vec<Turn> = (0..8).map(|_| refused.turn(false)).collect();
        assert!(turns.iter().all(|turn| matches!(turn, Turn::Copy(..))), "{turns:?}");
        assert_eq!(
            refused.turn(false),
            Turn::Measure(2, 16 * boot().len(0)),
            "it has no work left"
        );

        let mut stuck = boot();
        stuck.table.disk_admit.refused_add = 1;
        // Compaction's chunk comes back bad each time: it asks for it again.
        let asks: Vec<bool> =
            (0..4).map(|_| matches!(stuck.ask(false), CompactionWork::Measure { .. })).collect();
        assert_eq!(asks, [false, true, false, true], "a turn compaction could not use");
    }

    /// The image of an older binary says of a file nothing but its length: no
    /// slot was taken and no byte is counted dead, though half of it is. A table
    /// at its budget waits for its measure, and says that nothing is left only
    /// once the file is known.
    #[test]
    fn a_table_under_pressure_waits_for_a_file_not_yet_counted() {
        for dead in [2, 0] {
            let mut boot = Boot::missing(&[&[30; 4]], |record| record < dead);
            boot.table.set_disk_budget(1 << 20);
            boot.table.refresh_disk_admission(TierFileBytes::standing(1 << 20));
            boot.table.disk_admit.refused_add = 1;
            assert_eq!(boot.count(0), (0, false), "VACUOUS: a dead byte is counted");
            assert_eq!(boot.turn(true), Turn::Measure(0, 0));
            assert_eq!(boot.table.compact_idle_pressure(), 0, "NOTHING: beside an uncounted file");
            assert_eq!(boot.table.disk_admit.refused_add, 1, "NOTHING: the write is forgotten");
            assert_eq!(boot.count(0), (boot.truth(0), true));
            let (next, idle) = if dead > 0 { (Turn::Copy(0, 0), 0) } else { (Turn::Idle, 1) };
            assert_eq!((boot.turn(true), boot.table.compact_idle_pressure()), (next, idle));
        }
    }

    /// The same where a remembered refusal is all that presses: an eighth of the
    /// file decides, of its bytes and not of its floor, so the write waits for the
    /// measure. A thinner file is then left, and is not read again for a further
    /// refusal.
    #[test]
    fn a_remembered_refusal_waits_for_the_measure_and_then_an_eighth_decides() {
        const BUDGET: u64 = 100_000;
        // Under 7/8 of it, and under the 95 % that writes may fill.
        const USED: u64 = 87_000;
        const VALUE: usize = 8_000;
        for (records, dead, pays) in [(7, 1, true), (8, 1, true), (9, 1, false), (9, 0, false)] {
            let lens = vec![1_000; records];
            let mut boot = Boot::missing(&[&lens], |record| record < dead);
            boot.table.set_disk_budget(BUDGET);
            let write = |table: &mut TieredTable, used: u64| {
                table.refresh_disk_admission(TierFileBytes::standing(used));
                assert_eq!(table.disk_full(), None, "VACUOUS: no byte fits");
                let taken = table.insert(b"new", &[b'v'; VALUE], table.hash_key(b"new")).is_ok();
                table.refresh_disk_admission(TierFileBytes::standing(used));
                assert_eq!(table.compaction_pressure(used), !taken, "VACUOUS: what presses");
                taken
            };
            assert!(!write(&mut boot.table, USED), "VACUOUS: it is let in");
            assert_eq!(boot.count(0), (0, false), "VACUOUS: a dead byte is counted");
            assert_eq!(boot.turn(true), Turn::Measure(0, 0), "NOTHING: {dead} of {records}");
            assert_eq!(boot.table.compact_idle_pressure(), 0, "NOTHING: beside an uncounted file");
            assert!(boot.table.compaction_pressure(USED), "NOTHING: the write is forgotten");
            assert_eq!(boot.count(0), (boot.truth(0), true));
            if pays {
                assert_eq!(boot.turn(true), Turn::Copy(0, 0), "{dead} of {records}");
                assert_eq!(boot.turn(true), Turn::Idle, "{dead} of {records}");
                assert!(boot.table.landing_owed().is_some_and(|owed| owed.refused()));
                let left = USED - boot.file_bytes(0);
                assert!(write(&mut boot.table, left), "{dead} of {records}: refused behind it");
                continue;
            }
            for told in 1..4 {
                assert_eq!(boot.turn(true), Turn::Idle, "AGAIN: {dead} of {records}");
                assert_eq!(boot.table.compact_idle_pressure(), told);
                assert!(!boot.table.compaction_pressure(USED), "it asks no more");
                assert!(!write(&mut boot.table, USED), "VACUOUS: it is let in");
            }
        }
    }
}
