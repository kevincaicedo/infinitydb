//! Whoever is refused room at the tail leaves its need, and MAINTAIN goes to
//! it (ADR-0257 D4): the region is sealed past the mutable region, the active
//! file is sealed where the need stands on its last record, and the head is
//! released to it. One table and its reactor-drive pipeline over a simulated
//! device, driven as the cell drives them; every claim is a count.

use std::path::Path;

use inf_foundation::bounded::CapCensus;
use inf_foundation::{CellId, KeyHasher, LogicalAddr};
use inf_log::fs::sim::SimDisk;
use inf_log::tier::SealReason;
use inf_log::{NsId, TierDrive, TierFlush, TierFlushConfig, TierIoMode};
use inf_store::{
    AddressSpaceConfig, CompactionApplied, CompactionConfig, CompactionWork, DemotionConfig,
    InstanceIssuer, MAX_KEY_LEN, OpError, TieredLookup, TieredTable,
};
use proptest::prelude::*;

const NS: NsId = NsId(16);
const PAGE: u64 = 4 << 10;
/// A record beside its value: the header, and a key of the longest length, so
/// that the longest value makes a record of exactly the tail's bound.
const OVERHEAD: usize = TieredTable::RECORD_HEADER_LEN + MAX_KEY_LEN;

struct Rig {
    disk: SimDisk,
    table: TieredTable,
    flush: TierFlush<SimDisk>,
    hasher: KeyHasher,
    /// Reads copy-forward asked for.
    reads: u32,
}

impl Rig {
    /// A table whose window is `window_pages` pages, `permille` of its budget
    /// mutable.
    fn new(window_pages: u64, permille: u32) -> Rig {
        Rig::with(demotion(window_pages, permille))
    }

    fn with(demote: DemotionConfig) -> Rig {
        let census = CapCensus::new(CellId(0)).0;
        let table = TieredTable::new(
            AddressSpaceConfig {
                reserve_bytes: demote.ring_reserve_bytes().expect("a valid budget"),
                page_bytes: PAGE as usize,
                life_origin: LogicalAddr::ZERO,
            },
            demote,
            1024,
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .expect("the ring reserves");
        let disk = SimDisk::new();
        let config = TierFlushConfig {
            shard_dir: Path::new("shard-0").to_path_buf(),
            cell: 0,
            ns: NS,
            mode: TierIoMode::Buffered,
            file_capacity: 64 << 20,
            slice_bytes: PAGE,
            record_len_max: table.record_len_max().bytes(),
        };
        let mut flush = TierFlush::new(disk.clone(), config, 0, &census);
        flush.set_drive(TierDrive::Reactor);
        Rig { disk, table, flush, hasher: KeyHasher::default(), reads: 0 }
    }

    /// The largest value that a record of this table holds inline, under the
    /// settings in force.
    fn longest(&self) -> usize {
        usize::try_from(self.table.record_len_max().bytes()).expect("fits") - OVERHEAD
    }

    /// One turn of the cell: a seal step, a round if one is due, a release
    /// step. Whether anything moved.
    fn turn(&mut self) -> bool {
        let sealed = if self.table.demote_due() { self.table.seal_slice() } else { 0 };
        let round = self.table.flush_pending(&self.flush);
        self.table.stage_flush_round(&mut self.flush).expect("the round stages");
        assert_eq!(round, self.flush.round_active(), "the gate is the stage's own work test");
        if round {
            self.run_round();
        }
        sealed + self.table.release_slice() > 0 || round
    }

    /// Executes the staged round as the cell's writer does, then its effects.
    fn run_round(&mut self) {
        for index in 0..self.flush.round_op_count() {
            let op = self.flush.round_op(index);
            if op.is_barrier {
                self.disk.driver_fdatasync(op.fd).expect("a barrier");
            } else {
                self.disk.driver_write_at(op.fd, op.offset, op.bytes).expect("a write");
            }
        }
        let _ = self.table.complete_flush_round(&mut self.flush);
    }

    /// Turns until nothing moves: an idle cell.
    fn idle(&mut self) -> u32 {
        let mut turns = 0;
        while self.turn() {
            turns += 1;
            assert!(turns < 10_000, "an idle cell never comes to rest");
        }
        turns
    }

    /// One `SET` of a new key: its address, or the address a refused one
    /// waits for.
    fn set(&mut self, key: u32, len: usize) -> Result<LogicalAddr, Option<LogicalAddr>> {
        let key = format!("{key:0width$}", width = MAX_KEY_LEN).into_bytes();
        let value = vec![b'v'; len];
        match self.table.insert(&key, &value, self.hasher.hash(&key)) {
            Ok(addr) => Ok(addr),
            Err(OpError::OutOfMemory) => Err(self.table.write_stall_target(&key, &value)),
            Err(other) => panic!("a write of {len} bytes: {other:?}"),
        }
    }

    /// [`set`](Self::set), waiting as the plane's write does: woken at each
    /// turn, it asks again. A need above the tail ends the wait unserved. In
    /// any other wait each turn moves something, or the write is stalled for
    /// good: nothing but a turn moves the head.
    fn set_waiting(&mut self, key: u32, len: usize) -> Result<LogicalAddr, LogicalAddr> {
        loop {
            let need = match self.set(key, len) {
                Ok(addr) => return Ok(addr),
                Err(need) => need.expect("the space has no end here"),
            };
            if need > self.table.space().tail() {
                return Err(need);
            }
            let moved = self.turn();
            let head = self.table.space().head();
            assert!(
                moved || head >= need,
                "no room for {len} bytes: {head:?} rests below {need:?}"
            );
        }
    }

    /// Writes of one page each until the tail stands at `page`.
    fn pages_to(&mut self, key: u32, page: u64) {
        for key in key.. {
            if self.table.space().tail().to_raw() == page * PAGE {
                break;
            }
            assert!(self.set_waiting(key, PAGE as usize - OVERHEAD).is_ok());
            assert!(self.table.space().tail().to_raw() <= page * PAGE, "pages, whole");
        }
    }

    /// Rounds alone, until all that is sealed is written.
    fn write_sealed(&mut self) {
        while self.flush.append_cursor() != Some(self.table.space().ro_boundary().to_raw()) {
            self.table.stage_flush_round(&mut self.flush).expect("stages");
            self.run_round();
        }
    }

    /// Seals the active file as a checkpoint's commit does, by rounds alone.
    fn commit_seal(&mut self, ckpt: u64) {
        self.table.begin_ckpt_walk(ckpt);
        self.table.end_ckpt_walk();
        let owed = self.table.request_commit_seal(&mut self.flush, ckpt);
        assert_eq!(owed, 1, "VACUOUS: the commit asks no seal");
        while self.flush.commit_seals_owed() > 0 {
            assert!(self.turn(), "a commit's mark opens a round by itself");
        }
    }

    /// Deletes the cold record of `key`, whose value is `len` bytes.
    fn delete_cold(&mut self, key: u32, len: usize) {
        let key = format!("{key:0width$}", width = MAX_KEY_LEN).into_bytes();
        let hash = self.hasher.hash(&key);
        let TieredLookup::Cold(addr) = self.table.lookup(&key, hash, &[]) else { panic!("cold") };
        self.table.delete(hash, addr, len + OVERHEAD);
    }

    fn stall_seals(&self) -> u64 {
        self.table.need_counters().files_sealed
    }

    /// Applies one read of copy-forward, or none where it asks for none.
    fn compact_turn(&mut self) -> Option<CompactionApplied> {
        let CompactionWork::Read { file_id, addr, len } =
            self.table.compaction_work(&self.flush, false, 1 << 30)
        else {
            return None;
        };
        self.reads += 1;
        let meta = self.flush.sealed().iter().find(|m| m.id == file_id).expect("a sealed file");
        let bytes = data_of(&self.disk, &meta.path, addr.to_raw() - meta.base.to_raw(), len);
        Some(self.table.compaction_apply(file_id, addr, &bytes))
    }
}

fn demotion(window_pages: u64, permille: u32) -> DemotionConfig {
    let budget = (window_pages - 1) * PAGE;
    DemotionConfig { mutable_permille: permille, ..DemotionConfig::for_budget(budget, PAGE) }
}

/// `len` data bytes of a tier file from its data offset `from`.
fn data_of(disk: &SimDisk, path: &Path, from: u64, len: u64) -> Vec<u8> {
    let image = disk.contents(path).expect("the file stands");
    (from..from + len)
        .map(|at| {
            let frame = inf_log::tier_frame_offset(at / inf_log::TIER_FRAME_DATA as u64);
            image[(frame + at % inf_log::TIER_FRAME_DATA as u64) as usize]
        })
        .collect()
}

/// A record longer than the window less the mutable region stands last in the
/// tail: no record start lies past its need, so the seal goes to the tail, the
/// file it is alone in is sealed, and the head passes it. The writes behind it
/// then cost no file.
#[test]
fn a_need_under_the_last_record_seals_to_the_tail() {
    let mut rig = Rig::new(16, 250);
    let long = rig.longest();
    rig.set(0, long).expect("the first long record fits");
    rig.table.set_demotion(demotion(4, 250)).expect("a budget inside the ring");
    assert_eq!(rig.set_waiting(1, 100).map(|_| ()), Ok(()));
    assert_eq!(rig.stall_seals(), 1, "one file, the long record's");
    let sealed = rig.flush.sealed();
    assert_eq!(sealed.iter().map(|file| file.reason).collect::<Vec<_>>(), [SealReason::Stall]);
    assert_eq!(sealed[0].data_len, (long + OVERHEAD) as u64, "it is alone in its file");
    for key in 2..1_000 {
        assert!(rig.set_waiting(key, 100).is_ok(), "write {key}");
    }
    assert_eq!(rig.stall_seals(), 1, "small records behind it wait for no file's seal");
}

/// The seal goes to the first record start at or past the need and no
/// further: what stands above it stays mutable.
#[test]
fn a_need_leaves_the_records_above_it_mutable() {
    let mut rig = Rig::new(8, 999);
    let mut starts = Vec::new();
    let need = loop {
        let key = u32::try_from(starts.len()).expect("few");
        match rig.set(key, 1_000) {
            Ok(addr) => starts.push(addr),
            Err(need) => break need.expect("a full window"),
        }
    };
    assert_eq!(rig.table.space().ro_boundary(), LogicalAddr::ZERO, "all of it is mutable");
    assert_eq!(need.to_raw(), PAGE, "a page is what one record needs");
    rig.idle();
    let landing = starts.iter().find(|&&start| start >= need).expect("records above the need");
    assert_eq!(rig.table.space().ro_boundary(), *landing, "the seal lands past the need");
    assert_eq!(rig.table.space().head(), *landing, "and the head is there");
    assert_eq!(rig.stall_seals(), 1);
}

/// A writer that hung up leaves its need, and it ends by itself: the head
/// reaches it, by one file at most, and the idle cell then rests. The next
/// writes find the room.
#[test]
fn a_need_nobody_waits_on_ends_by_itself() {
    let mut rig = Rig::new(8, 250);
    let long = rig.longest();
    let mut key = 0;
    let need = loop {
        match rig.set(key, long) {
            Ok(_) => key += 1,
            Err(need) => break need.expect("a full window"),
        }
    };
    // It asks again at each wake, and a short write asks less: the highest
    // need stands, and is counted once.
    assert_eq!(rig.set(key, long), Err(Some(need)));
    let short = (1_000..).find_map(|key| rig.set(key, 100).err()).flatten().expect("a full window");
    assert!(short < need, "VACUOUS: {short:?} is not below {need:?}");
    rig.idle();
    assert!(rig.table.space().head() >= need, "the head is at the need");
    let after = (rig.stall_seals(), rig.table.space().counters().demote_slices);
    assert_eq!(rig.table.need_counters().left, 1, "one need was left");
    assert_eq!(after.0, 1, "for one file");
    assert_eq!(rig.idle(), 0, "nothing is left to do");
    assert_eq!((rig.stall_seals(), rig.table.space().counters().demote_slices), after);
    assert!(rig.set(key, long).is_ok(), "the room is there");
}

/// The region's seal reaches a need by steps of its slice, and the file is
/// sealed after the last one, whatever is written between them: one file,
/// however many the steps.
#[test]
fn a_need_the_seal_reaches_by_steps_costs_one_file() {
    let mut rig = Rig::with(DemotionConfig { slice_bytes: PAGE, ..demotion(16, 999) });
    let refused = (0..).find(|&key| rig.set(key, 1_000).is_err()).expect("a full window");
    let need = rig.set(refused, rig.longest()).expect_err("it is longer").expect("a need");
    rig.table.seal_slice();
    rig.write_sealed();
    assert!(rig.table.space().ro_boundary() < need, "VACUOUS: one step");
    assert!(!rig.table.flush_pending(&rig.flush), "the file is sealed before its region is");
    rig.idle();
    let steps = rig.table.space().counters().demote_slices;
    assert!(steps > 3, "VACUOUS: the seal took {steps} steps");
    assert!(rig.table.space().head() >= need);
    assert_eq!(rig.stall_seals(), 1);
}

/// With no need, the seal takes a record that starts exactly at the mutable
/// region's edge, and the cell rests there: nothing is due.
#[test]
fn a_seal_reaches_the_mutable_regions_edge() {
    let mut rig = Rig::new(9, 500);
    rig.pages_to(0, 6);
    while rig.table.seal_slice() > 0 {}
    assert_eq!(rig.table.space().ro_boundary().to_raw(), 2 * PAGE, "four pages are mutable");
    rig.idle();
    assert!(!rig.table.demote_due(), "the idle cell's next turn seals nothing");
}

/// The step that lands at the tail is its own: the seal stops at the last
/// record's start first, so that a step is a slice or one record.
#[test]
fn a_seal_step_takes_a_slice_or_one_record() {
    let mut rig = Rig::with(DemotionConfig { slice_bytes: PAGE, ..demotion(16, 999) });
    rig.pages_to(0, 2);
    let last = rig.set(4, rig.longest()).expect("fits");
    rig.table.set_demotion(DemotionConfig { slice_bytes: PAGE, ..demotion(4, 999) }).expect("fits");
    rig.set(5, 100).expect_err("no room").expect("a need under the last record");
    let mut landed = Vec::new();
    while rig.table.seal_slice() > 0 {
        landed.push(rig.table.space().ro_boundary());
    }
    let page = LogicalAddr::from_raw(PAGE).expect("fits");
    assert_eq!(landed, [page, last, rig.table.space().tail()]);
}

/// A file that a commit marked is not sealed for a stall as well: one seal,
/// the commit's.
#[test]
fn a_file_a_commit_seals_is_counted_for_no_stall() {
    let mut rig = Rig::new(8, 250);
    let long = rig.longest();
    rig.set(0, 100).expect("a record that is claimed before the last one");
    let need = (1..).find_map(|key| rig.set(key, long).err()).flatten().expect("a full window");
    while rig.table.space().ro_boundary() < need {
        assert!(rig.table.seal_slice() > 0);
    }
    rig.write_sealed();
    assert_eq!(rig.stall_seals(), 0, "the next round is the stall's");
    rig.commit_seal(1);
    let sealed: Vec<_> = rig.flush.sealed().iter().map(|file| file.reason).collect();
    assert_eq!(sealed, [SealReason::Commit]);
    rig.idle();
    assert_eq!(rig.stall_seals(), 0);
}

/// A need exactly at the tail is one a seal meets: the seal lands on the tail
/// and the head follows. The window is a page past half its ring: at the
/// ring's last page a long record skips it, and needs all that stands.
#[test]
fn a_need_at_the_tail_is_left_and_met() {
    let mut rig = Rig::new(9, 250);
    let long = rig.longest();
    assert!(rig.set_waiting(0, long).is_ok(), "half the ring");
    rig.pages_to(1, 15);
    let need = rig.set(1_000, long).expect_err("no room").expect("a need");
    assert_eq!(need, rig.table.space().tail(), "VACUOUS");
    assert!(rig.set_waiting(1_000, long).is_ok());
}

/// A need above the tail is left by nobody: no seal meets it, and only a
/// longer tail does. Left, it would seal the hot tail behind each small write,
/// a file each time. The window is a page past half its ring, so a long record
/// that skips the ring's top needs more than the tail holds.
#[test]
fn a_need_above_the_tail_is_left_by_nobody() {
    let mut rig = Rig::new(9, 250);
    let long = rig.longest();
    assert!(rig.set_waiting(0, long).is_ok(), "half the ring");
    let mut key = 1;
    while rig.table.space().tail().to_raw() < 11 * PAGE {
        assert!(rig.set_waiting(key, 1_000).is_ok());
        key += 1;
    }
    rig.idle();
    let need = rig.set(1_000, long).expect_err("past the ring's top").expect("a need");
    let tail = rig.table.space().tail();
    assert!(need > tail, "VACUOUS: {need:?} is not above {tail:?}");
    let before = rig.table.need_counters();
    while rig.table.space().tail() < need {
        assert!(rig.set_waiting(key, 100).is_ok());
        key += 1;
        rig.idle();
    }
    let after = rig.table.need_counters();
    assert!(key > 40, "engagement: {key} writes");
    assert_eq!(after.files_sealed, before.files_sealed, "a file is sealed for it");
}

/// A move refused room leaves its need as a write does, reads nothing while
/// it waits, and moves its record once the head is there: two reads, where
/// the file is sealed for it. The need stands until the head reaches it:
/// ended at the seal, nobody is left to seal the file, and the move waits for
/// good.
#[test]
fn a_move_refused_room_reads_nothing_until_the_head_is_there() {
    let mut rig = Rig::new(8, 250);
    let long = rig.longest();
    rig.table.set_compaction_config(CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 30 });
    rig.set(0, long).expect("fits");
    for key in 1..4 {
        assert!(rig.set_waiting(key, long).is_ok());
    }
    let refused = loop {
        let applied = rig.compact_turn().expect("VACUOUS: copy-forward has nothing to move");
        if applied.stalled {
            break rig.reads;
        }
        assert!(rig.reads < 16, "VACUOUS: no move was refused room");
    };
    let mut turns = 0;
    let applied = loop {
        rig.turn();
        turns += 1;
        assert!(turns < 200, "the move waits for a head that nothing moves");
        if let Some(applied) = rig.compact_turn() {
            break applied;
        }
    };
    assert_eq!(rig.reads, refused + 1);
    assert!(applied.relocated > 0, "it read its record again before it had room: {applied:?}");
    assert!(turns > 1, "VACUOUS: the room was there at the next turn");
}

/// A move whose need is above the tail waits for the tail, reads nothing and
/// seals nothing for it; once the tail is there, its need is one the head can
/// meet, and it is a move refused room as any other.
#[test]
fn a_move_whose_need_is_above_the_tail_waits_for_the_tail() {
    let mut rig = Rig::new(9, 250);
    let long = rig.longest();
    rig.table.set_compaction_config(CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 30 });
    assert!(rig.set_waiting(0, long).is_ok(), "half the ring");
    rig.pages_to(1, 11);
    rig.idle();
    assert!(rig.compact_turn().expect("the long record's file").stalled, "past the ring's top");
    let before = rig.stall_seals();
    for page in 12..15 {
        rig.pages_to(100 * page, u64::from(page));
        rig.idle();
        assert!(rig.compact_turn().is_none(), "it reads again with the tail at page {page}");
    }
    assert_eq!(rig.stall_seals(), before, "a file is sealed for a need nobody can meet");
    rig.pages_to(1_500, 15);
    assert!(rig.compact_turn().expect("the tail is there").stalled, "its need is the tail");
    assert!(rig.compact_turn().is_none(), "it waits for the head now");
    rig.idle();
    assert!(rig.compact_turn().expect("the head is there").relocated > 0);
    assert_eq!(rig.reads, 3);
}

/// A wait is its record's: the record deleted while its move waits for the
/// tail, copy-forward passes it at once. A namespace over its disk budget
/// takes deletes alone, so its tail stands until compaction frees the disk,
/// and a wait that outlives its record is one for good.
#[test]
fn a_wait_ends_with_the_record_it_was_for() {
    let mut rig = Rig::new(9, 250);
    let long = rig.longest();
    rig.table.set_compaction_config(CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 30 });
    assert!(rig.set_waiting(0, long).is_ok(), "half the ring");
    rig.pages_to(1, 11);
    rig.idle();
    assert!(rig.compact_turn().expect("the long record's file").stalled, "past the ring's top");
    assert!(rig.compact_turn().is_none(), "VACUOUS: it does not wait");
    rig.delete_cold(0, long);
    let applied = rig.compact_turn().expect("it waits for the room of a dead record");
    assert_eq!(
        (applied.dead_skipped_bytes, applied.file_scanned),
        ((long + OVERHEAD) as u64, true)
    );
}

/// A wait ends with what sized it: a budget raised under a waiting move, with
/// the bound of a move or under the same one, or its file's last record dead
/// and the file retired, and copy-forward reads at once, the head where it
/// was.
#[test]
fn a_waiting_move_is_let_go_by_a_new_budget_and_by_its_files_end() {
    let waiting = |window: u64, records: u32, pages: u64| {
        let mut rig = Rig::new(16, 250);
        let every = CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 30 };
        rig.table.set_compaction_config(every);
        rig.table.set_demotion(demotion(window, 250)).expect("a budget inside the ring");
        let len = (pages * PAGE) as usize - OVERHEAD;
        for key in 0..records {
            assert!(rig.set_waiting(key, len).is_ok());
        }
        if rig.flush.sealed().is_empty() {
            // No record met the ring's top or stood on a need: a commit seals.
            rig.commit_seal(1);
            rig.idle();
        }
        while rig.set(1_000 + rig.table.len() as u32, len).is_ok() {}
        while !rig.compact_turn().expect("VACUOUS: nothing to move").stalled {}
        assert!(rig.compact_turn().is_none(), "it waits");
        rig
    };
    for (window, records, pages, raised) in [(8, 4, 4, 16), (12, 12, 2, 14)] {
        let mut rig = waiting(window, records, pages);
        let (head, bound) = (rig.table.space().head(), rig.table.record_len_max());
        rig.table.set_demotion(demotion(raised, 250)).expect("a budget inside the ring");
        assert_eq!(rig.table.record_len_max() > bound, raised == 16, "VACUOUS: the bound's part");
        let applied = rig.compact_turn().expect("it waits in a window that has the room");
        assert!(applied.relocated > 0, "{applied:?}");
        assert_eq!(rig.table.space().head(), head);
    }

    let mut rig = waiting(8, 4, 4);
    let head = rig.table.space().head();
    let file = rig.table.live_set().files()[0].clone();
    assert_eq!((file.dead_bytes, rig.reads), (0, 1), "the lowest file, its one record refused");
    let key = format!("{:0width$}", 0, width = MAX_KEY_LEN).into_bytes();
    let hash = rig.hasher.hash(&key);
    let TieredLookup::Cold(addr) = rig.table.lookup(&key, hash, &[]) else { panic!("cold") };
    rig.table.delete(hash, addr, usize::try_from(file.data_len).expect("fits"));
    rig.table.begin_ckpt_walk(1);
    rig.table.end_ckpt_walk();
    assert_eq!(rig.table.retire_scan(1, &rig.flush), 1, "the file retires under its scan");
    rig.compact_turn().expect("the next file is read at once");
    assert_eq!(rig.table.space().head(), head);
}

/// Copy-forward is offered a file that is sealed and wholly below the head,
/// by its dead share and under pressure alike: not the one the flush appends
/// to, nor a sealed one whose last record is still in RAM.
#[test]
fn copy_forward_is_offered_no_file_before_its_seal_and_its_release() {
    let mut rig = Rig::new(8, 250);
    rig.table.set_compaction_config(CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 30 });
    for key in 0..20 {
        rig.set(key, 1_000).expect("fits");
    }
    rig.idle();
    let first = format!("{:0width$}", 0, width = MAX_KEY_LEN).into_bytes();
    let hash = rig.hasher.hash(&first);
    let TieredLookup::Cold(addr) = rig.table.lookup(&first, hash, &[]) else { panic!("cold") };
    rig.table.delete(hash, addr, 1_000 + OVERHEAD);

    let offered = |rig: &mut Rig| {
        [false, true].map(|pressure| {
            let work = rig.table.compaction_work(&rig.flush, pressure, PAGE);
            matches!(work, CompactionWork::Read { .. })
        })
    };
    let end = |rig: &Rig| {
        let file = &rig.table.live_set().files()[0];
        assert!(file.dead_bytes > 0, "VACUOUS: nothing for the pressure's arm");
        LogicalAddr::from_raw(file.base + file.data_len).expect("fits")
    };
    assert!(rig.flush.active().is_some(), "VACUOUS");
    assert_eq!(offered(&mut rig), [false; 2], "the flush appends to it");

    rig.table.begin_ckpt_walk(1);
    rig.table.end_ckpt_walk();
    assert!(!rig.table.flush_pending(&rig.flush), "VACUOUS: work beside the mark");
    while rig.table.request_commit_seal(&mut rig.flush, 1) > 0 {
        assert!(rig.table.flush_pending(&rig.flush), "a commit's mark opens a round by itself");
        rig.table.stage_flush_round(&mut rig.flush).expect("stages");
        rig.run_round();
    }
    assert!(end(&rig) > rig.table.space().head(), "VACUOUS: nothing of it is left in RAM");
    assert_eq!(offered(&mut rig), [false; 2], "its last record is in RAM");
    rig.idle();
    assert_eq!(offered(&mut rig), [true; 2]);
}

/// A stall's seal inside a checkpoint's walk moves the commit's watermark by
/// nothing (ADR-0247 D3): the unit names the files its walk's references may
/// name, and none made after it began. A commit whose manifest's write was
/// refused is built again while the next stall's mark stands, and waits for
/// no seal but its own.
#[test]
fn a_stalls_seal_leaves_a_commit_the_files_its_walk_counted() {
    let mut rig = Rig::new(8, 250);
    let long = rig.longest();
    for key in 0..4 {
        assert!(rig.set_waiting(key, long / 2).is_ok());
    }
    rig.idle();
    let watermark = rig.table.begin_ckpt_walk(1);
    let begun = rig.flush.sealed().len() + usize::from(rig.flush.active().is_some());
    // Writes refused room under the pin leave their needs: files are sealed
    // for them, and release waits for the walk.
    let (mut key, mut small) = (4, 1_000);
    for _ in 0..2 {
        while rig.set(key, long / 2).is_ok() {
            key += 1;
        }
        rig.idle();
        while rig.set(small, 100).is_ok() {
            small += 1;
        }
        rig.idle();
    }
    assert!(rig.flush.sealed().len() > begun, "VACUOUS: no file was made during the walk");
    rig.table.end_ckpt_walk();

    let owed = rig.table.request_commit_seal(&mut rig.flush, 1);
    assert!(owed <= 1, "the commit asks for the file its walk left active");
    while rig.flush.commit_seals_owed() > 0 {
        rig.turn();
    }
    let named = rig.table.tier_manifest(NS.0, &rig.flush).files;
    assert!(
        named.len() <= begun && named.iter().all(|file| file.base < watermark.to_raw()),
        "the unit names a file made after its walk began, at {watermark:?}: {named:?}"
    );

    // The manifest's write was refused. A later stall marks the active file,
    // and the unit is built again while that file's round is in flight.
    let before = rig.stall_seals();
    for _ in 0..500 {
        if rig.set(key, long / 2).is_ok() {
            key += 1;
        }
        if rig.table.demote_due() {
            rig.table.seal_slice();
        }
        rig.table.stage_flush_round(&mut rig.flush).expect("the round stages");
        assert_eq!(rig.flush.commit_seals_owed(), 0, "the retried unit waits for a stall's seal");
        assert_eq!(rig.table.tier_manifest(NS.0, &rig.flush).files, named);
        if rig.stall_seals() > before {
            return;
        }
        if rig.flush.round_active() {
            rig.run_round();
        }
        rig.table.release_slice();
    }
    panic!("VACUOUS: no file was sealed for a stall beside the retry");
}

#[derive(Clone, Copy, Debug)]
enum Step {
    /// A write of this share of the longest value, in permille.
    Set(u16),
    /// A budget of this window, in pages, where the ring holds it.
    Budget(u8),
    /// Turns with no write.
    Idle(u8),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => (900u16..=1000).prop_map(Step::Set),
        6 => (0u16..=1000).prop_map(Step::Set),
        3 => (0u16..=20).prop_map(Step::Set),
        1 => (4u8..=32).prop_map(Step::Budget),
        2 => (0u8..4).prop_map(Step::Idle),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 400,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// With no pin on the head, a write of any length that the tail takes gets
    /// its room within the turns its bytes take, wherever its need stands at
    /// or below the tail (ADR-0257 D4), at most one file is sealed early for
    /// each need, and one need is left a page of the tail's address. A budget
    /// lowered under it, any mutable fraction and any mix of lengths change
    /// nothing.
    #[test]
    fn a_write_whose_need_is_not_above_the_tail_gets_its_room(
        window in 4u64..=32,
        permille in prop_oneof![Just(1u32), Just(250), Just(900), Just(999), 1u32..=999],
        steps in prop::collection::vec(step(), 1..120),
    ) {
        let mut rig = Rig::new(window, permille);
        let (mut key, mut above) = (0, 0u32);
        for step in steps {
            match step {
                Step::Set(share) => {
                    let len = rig.longest() * usize::from(share) / 1000;
                    above += u32::from(rig.set_waiting(key, len).is_err());
                    key += 1;
                }
                Step::Budget(pages) => {
                    let _ = rig.table.set_demotion(demotion(u64::from(pages), permille));
                }
                Step::Idle(turns) => {
                    for _ in 0..turns {
                        rig.turn();
                    }
                }
            }
        }
        let needs = rig.table.need_counters();
        prop_assert!(needs.files_sealed <= needs.left, "{needs:?}, {above} above the tail");
        // Each need stands a page or more above the one before it: whatever
        // the lengths, no more than a file a page of address.
        let pages = rig.table.space().tail().to_raw() / PAGE;
        prop_assert!(needs.left <= pages, "{needs:?} within {pages} pages");
        rig.idle();
        prop_assert!(!rig.turn(), "an idle cell rests");
    }
}
