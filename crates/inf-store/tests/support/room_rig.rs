//! One tiered table over a simulated disk, driven as its cell drives it: what the
//! tests of the tail's room and of the disk's share. Included by `#[path]`.
#![allow(dead_code, reason = "a target that includes the helper uses a part of it")]

use std::path::Path;

use inf_foundation::bounded::CapCensus;
use inf_foundation::{CellId, KeyHasher, LogicalAddr};
use inf_log::flush::unlink_tier_file;
use inf_log::fs::sim::SimDisk;
use inf_log::{NsId, TierDrive, TierFlush, TierFlushConfig, TierIoMode};
use inf_store::{
    AddressSpaceConfig, CompactionApplied, CompactionWork, DemotionConfig, InstanceIssuer,
    MAX_KEY_LEN, OpError, TierFileBytes, TieredLookup, TieredTable,
};

pub const NS: NsId = NsId(16);
pub const PAGE: u64 = 4 << 10;
/// A record beside its value: the header, and a key of the longest length, so
/// that the longest value makes a record of exactly the tail's bound.
pub const OVERHEAD: usize = TieredTable::RECORD_HEADER_LEN + MAX_KEY_LEN;

pub struct Rig {
    pub disk: SimDisk,
    pub table: TieredTable,
    pub flush: TierFlush<SimDisk>,
    pub hasher: KeyHasher,
    /// Reads copy-forward asked for.
    pub reads: u32,
}

impl Rig {
    /// A table whose window is `window_pages` pages, `permille` of its budget
    /// mutable.
    pub fn new(window_pages: u64, permille: u32) -> Rig {
        Rig::with(demotion(window_pages, permille))
    }

    /// The same under `demote`, its files sealed by a landing alone.
    pub fn with(demote: DemotionConfig) -> Rig {
        Rig::with_files_of(demote, 64 << 20)
    }

    /// The same, a file sealed at `file_capacity` bytes too.
    pub fn with_files_of(demote: DemotionConfig, file_capacity: u64) -> Rig {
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
            file_capacity,
            slice_bytes: PAGE,
            record_len_max: table.record_len_max().bytes(),
        };
        let mut flush = TierFlush::new(disk.clone(), config, 0, &census);
        flush.set_drive(TierDrive::Reactor);
        Rig { disk, table, flush, hasher: KeyHasher::default(), reads: 0 }
    }

    /// A table with one round of `records` in its open file, whose end no frame
    /// claims, the first of them dead; four pages above it stay mutable.
    pub fn with_one_round_open(records: usize) -> Rig {
        let mut rig = Rig::new(9, 500);
        let len = PAGE as usize / records - OVERHEAD;
        let first = rig.set(0, len).expect("an empty window");
        for key in 1..records {
            rig.set(u32::try_from(key).expect("few"), len).expect("an empty window");
        }
        rig.pages_to(10, 5);
        rig.idle();
        let open = &rig.table.live_set().files()[0];
        assert_eq!((open.base, open.data_len), (0, PAGE), "VACUOUS: more than one round");
        assert_eq!(rig.table.space().flushed(), LogicalAddr::ZERO, "VACUOUS: a frame is claimed");
        rig.delete_at(0, first, len);
        assert_eq!(rig.table.live_set().files()[0].dead_bytes, PAGE / records as u64);
        rig
    }

    /// The largest value that a record of this table holds inline, under the
    /// settings in force.
    pub fn longest(&self) -> usize {
        usize::try_from(self.table.record_len_max().bytes()).expect("fits") - OVERHEAD
    }

    /// One turn of the cell: a seal step, a round if one is due, a release
    /// step where one is due. Whether anything moved.
    pub fn turn(&mut self) -> bool {
        let sealed = if self.table.demote_due() { self.table.seal_slice() } else { 0 };
        let round = self.table.flush_pending(&self.flush);
        self.table.stage_flush_round(&mut self.flush).expect("the round stages");
        assert_eq!(round, self.flush.round_active(), "the gate is the stage's own work test");
        if round {
            self.run_round();
        }
        sealed + self.table.release_if_due(self.flush.disk_bytes()) > 0 || round
    }

    /// Executes the staged round as the cell's writer does, then its effects.
    pub fn run_round(&mut self) {
        for index in 0..self.flush.round_op_count() {
            self.disk.driver_round_op(self.flush.round_op(index).op).expect("the driver's op");
        }
        let _ = self.table.complete_flush_round(&mut self.flush);
    }

    /// Turns until nothing moves: an idle cell.
    pub fn idle(&mut self) -> u32 {
        let mut turns = 0;
        while self.turn() {
            turns += 1;
            assert!(turns < 10_000, "an idle cell never comes to rest");
        }
        turns
    }

    /// [`idle`](Self::idle), then lets all that is flushed go, as under pressure:
    /// what the budget would hold is cold.
    pub fn idle_cold(&mut self) {
        self.idle();
        while self.table.release_slice() > 0 {}
    }

    /// One `SET` of a new key: its address, or the address a refused one
    /// waits for.
    pub fn set(&mut self, key: u32, len: usize) -> Result<LogicalAddr, Option<LogicalAddr>> {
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
    pub fn set_waiting(&mut self, key: u32, len: usize) -> Result<LogicalAddr, LogicalAddr> {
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
    pub fn pages_to(&mut self, key: u32, page: u64) {
        for key in key.. {
            if self.table.space().tail().to_raw() == page * PAGE {
                break;
            }
            assert!(self.set_waiting(key, PAGE as usize - OVERHEAD).is_ok());
            assert!(self.table.space().tail().to_raw() <= page * PAGE, "pages, whole");
        }
    }

    /// Rounds alone, until all that is sealed is written.
    pub fn write_sealed(&mut self) {
        while self.flush.append_cursor() != Some(self.table.space().ro_boundary().to_raw()) {
            self.table.stage_flush_round(&mut self.flush).expect("stages");
            self.run_round();
        }
    }

    /// Seals the active file as a checkpoint's commit does, by rounds alone.
    pub fn commit_seal(&mut self, ckpt: u64) {
        self.table.begin_ckpt_walk(ckpt);
        self.table.end_ckpt_walk();
        let owed = self.table.request_commit_seal(&mut self.flush, ckpt);
        assert_eq!(owed, 1, "VACUOUS: the commit asks no seal");
        while self.flush.commit_seals_owed() > 0 {
            assert!(self.turn(), "a commit's mark opens a round by itself");
        }
    }

    /// Deletes the cold record of `key`, whose value is `len` bytes.
    pub fn delete_cold(&mut self, key: u32, len: usize) {
        let key = format!("{key:0width$}", width = MAX_KEY_LEN).into_bytes();
        let hash = self.hasher.hash(&key);
        let TieredLookup::Cold(addr) = self.table.lookup(&key, hash, &[]) else { panic!("cold") };
        self.table.delete(hash, addr, len + OVERHEAD);
    }

    /// Deletes the record of `key` at `at`, whose value is `len` bytes.
    pub fn delete_at(&mut self, key: u32, at: LogicalAddr, len: usize) {
        let key = format!("{key:0width$}", width = MAX_KEY_LEN).into_bytes();
        self.table.delete(self.hasher.hash(&key), at, len + OVERHEAD);
    }

    /// What the disk holds, with all that is still to be filed.
    pub fn gross(&self) -> u64 {
        let unfiled = self.table.space().tail().to_raw() - self.table.live_set().filed_end();
        self.flush.disk_bytes() + unfiled
    }

    /// One new key refused at a budget that holds what stands and no byte more,
    /// and would hold the key in the place of the dead bytes.
    pub fn refuse_all(&mut self) {
        let standing = TierFileBytes::standing(self.flush.disk_bytes());
        self.table.set_disk_budget(self.gross() * 20 / 19 - 1);
        self.table.refresh_disk_admission(standing);
        let (key, value) = ([b'k'; MAX_KEY_LEN], [b'v'; 64]);
        let refused = self.table.insert(&key, &value, self.hasher.hash(&key));
        assert!(matches!(refused, Err(OpError::DiskFull(_))), "VACUOUS: {refused:?}");
        self.table.refresh_disk_admission(standing);
    }

    /// The picker's pass over the files where the budget is short.
    pub fn pass_under_pressure(&mut self) -> CompactionWork {
        let pressure = self.table.compaction_pressure(self.flush.disk_bytes());
        assert!(pressure, "VACUOUS: no pressure");
        self.table.compaction_work(&self.flush, pressure, 1 << 30)
    }

    /// The cell's compaction, one read chain to its end; whether it read.
    pub fn compact(&mut self) -> bool {
        let before = self.reads;
        while let CompactionWork::Read { file_id, addr, len } = self.pass_under_pressure() {
            self.reads += 1;
            let meta = self.flush.sealed().iter().find(|m| m.id == file_id).expect("sealed");
            let from = addr.to_raw() - meta.base.to_raw();
            let bytes = data_of(&self.disk, &meta.path, from, len);
            self.table.compaction_apply(file_id, addr, &bytes);
        }
        self.reads > before
    }

    /// A checkpoint from its walk to its landing, which gives the files that
    /// were emptied before it back.
    pub fn land(&mut self, ckpt: u64) {
        self.table.begin_ckpt_walk(ckpt);
        self.table.end_ckpt_walk();
        self.table.request_commit_seal(&mut self.flush, ckpt);
        while self.flush.commit_seals_owed() > 0 {
            assert!(self.turn(), "a commit's mark opens a round by itself");
        }
        self.table.retire_scan(ckpt, &self.flush);
        let _named = self.table.tier_manifest(NS.0, &self.flush);
        for id in self.table.commit_retirement() {
            let meta = self.flush.detach_sealed(id).expect("a retired file is sealed");
            #[allow(
                clippy::disallowed_methods,
                reason = "unlink: none needed: a test's disk, whose power is never cut"
            )]
            unlink_tier_file(&self.disk, &meta).expect("unlinks");
        }
    }

    pub fn stall_seals(&self) -> u64 {
        self.table.need_counters().files_sealed
    }

    /// Applies one read of copy-forward, or none where it asks for none.
    pub fn compact_turn(&mut self) -> Option<CompactionApplied> {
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

pub fn demotion(window_pages: u64, permille: u32) -> DemotionConfig {
    let budget = (window_pages - 1) * PAGE;
    DemotionConfig { mutable_permille: permille, ..DemotionConfig::for_budget(budget, PAGE) }
}

/// `len` data bytes of a tier file from its data offset `from`.
pub fn data_of(disk: &SimDisk, path: &Path, from: u64, len: u64) -> Vec<u8> {
    let image = disk.contents(path).expect("the file stands");
    (from..from + len)
        .map(|at| {
            let frame = inf_log::tier_frame_offset(at / inf_log::TIER_FRAME_DATA as u64);
            image[(frame + at % inf_log::TIER_FRAME_DATA as u64) as usize]
        })
        .collect()
}
