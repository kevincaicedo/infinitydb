//! The extents a start writes (ADR-0257 D2, D3): the value of a stored
//! record too long for the ring its settings derive, met in a checkpoint or
//! in the log, under an id that names the checkpoint the start read.
//!
//! While the manifest stands at checkpoint `c`, nothing durable names an id
//! of `c`: a life that read `c` writes a checkpoint above it, and no log
//! record names a start's id. So the next start of `c` removes them all by
//! name, ahead of its replay, and dead starts leave one start's files at
//! most. Three barriers hold that: the directory of the manifest is synced
//! before the first extent, so a power cut takes `c` back no more; each
//! extent is synced before its reference counts; and the extents' directory
//! is synced at the hand-over, before a checkpoint can name one.
// ADR-0144 D2/D3: a decoder scope; docs/lint-scopes.tsv names its tier per lint family.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use std::io;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use super::{
    ExtentId, ExtentWriteFailure, ExtentWriter, START_ID_BIT, SealedExtent, extent_device_bytes,
    parse_extent_file_name, unlink_extent_file,
};
use crate::fault;
use crate::fs::{BatchEnd, DirStream, NameBatch, OpenedDir, SegmentFs, TierIoMode, remove_listed};
use crate::record::NsId;

/// The checkpoints a start's ids can name: below 2^31 (ADR-0257 D3).
const START_CKPTS: u64 = 1 << 31;
/// The bits of a start's count.
const START_COUNT_BITS: u32 = 32;

/// The ids of one start in one namespace of a cell: bit 63, the id of the
/// checkpoint the start read in 31 bits (0 with none), then a count from 1
/// in 32.
///
/// Width: 2^31 checkpoints of a shard and 2^32 - 1 long records of a start.
/// Past either, [`StartExtentError::IdsSpent`]: the boot refuses, typed, and
/// only one that has a long record asks.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct StartExtentIds {
    /// The id with a count of 0, which no extent takes.
    base: u64,
}

impl StartExtentIds {
    /// The ids of a start that read checkpoint `ckpt_id`, 0 with none.
    #[must_use]
    pub fn of(ckpt_id: u64) -> Option<StartExtentIds> {
        let base = START_ID_BIT | ckpt_id.checked_shl(START_COUNT_BITS)?;
        (ckpt_id < START_CKPTS).then_some(StartExtentIds { base })
    }

    /// The id of the start's extent `count`, from 1.
    #[must_use]
    pub fn id(self, count: u32) -> ExtentId {
        ExtentId(self.base | u64::from(count))
    }

    /// Every id of a start of this checkpoint, this one and those that died.
    #[must_use]
    pub fn all(self) -> RangeInclusive<u64> {
        self.id(0).0..=self.id(u32::MAX).0
    }

    /// Whether `id` was made by a start of this checkpoint.
    #[must_use]
    pub fn made(self, id: ExtentId) -> bool {
        self.all().contains(&id.0)
    }
}

/// Why a start could not give a record its extent, or make one durable.
#[derive(Debug)]
pub enum StartExtentError {
    /// Its checkpoint's number does not fit an id, or its count is at its
    /// end.
    IdsSpent { ckpt_id: u64, made: u32 },
    /// The device refused a create, a write, a sync or an unlink.
    Io(io::Error),
}

impl core::fmt::Display for StartExtentError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            StartExtentError::IdsSpent { ckpt_id, made } => {
                write!(f, "no extent id is left: checkpoint {ckpt_id}, {made} made by this start")
            }
            StartExtentError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for StartExtentError {}

impl From<ExtentWriteFailure> for StartExtentError {
    fn from(failure: ExtentWriteFailure) -> StartExtentError {
        match failure {
            // fsync-fail-stop-allow: carried, not handled: the boot it reaches refuses
            ExtentWriteFailure::Write(e) | ExtentWriteFailure::Fsync(e) => StartExtentError::Io(e),
        }
    }
}

/// What a start's extents have cost its device since last asked: the boot
/// charges it (ADR-0174 A1).
#[derive(Copy, Clone, Default, PartialEq, Eq, Debug)]
pub struct StartIoSpent {
    /// Bytes written: headers and frames.
    pub bytes: u64,
    /// Syncs, of a file or of a directory.
    pub barriers: u64,
    /// Creates, directory makes and unlinks.
    pub file_ops: u64,
}

/// Where a start writes one namespace's extents.
#[derive(Clone, Debug)]
pub struct StartIo {
    /// The directory of the shard's manifest (`shard-N/`). The namespace's
    /// is a name in it.
    pub unit_dir: PathBuf,
    /// The namespace's (`shard-N/ns-K/`).
    pub ns_dir: PathBuf,
    pub cell: u32,
    pub ns: NsId,
    pub mode: TierIoMode,
    /// The checkpoint this start read, 0 with none.
    pub ckpt_id: u64,
}

/// The extents of one start in one namespace, with the directory syncs they
/// owe. The caller holds which references stand; this knows the files.
#[derive(Debug)]
pub struct StartExtents {
    at: StartIo,
    /// Creates tried, each under an id of its own.
    tried: u32,
    /// Extents written and synced.
    made: u64,
    /// Those the start has not removed, and their bytes on the device.
    standing: u64,
    standing_bytes: u64,
    /// A name in the extents' directory waits for the hand-over's syncs.
    owed: bool,
    spent: StartIoSpent,
}

impl StartExtents {
    #[must_use]
    pub fn new(at: StartIo) -> StartExtents {
        StartExtents {
            at,
            tried: 0,
            made: 0,
            standing: 0,
            standing_bytes: 0,
            owed: false,
            spent: StartIoSpent::default(),
        }
    }

    /// The ids of this checkpoint's starts, `None` past their end.
    #[must_use]
    pub fn ids(&self) -> Option<StartExtentIds> {
        StartExtentIds::of(self.at.ckpt_id)
    }

    /// Extents written and synced by this start.
    #[must_use]
    pub fn made(&self) -> u64 {
        self.made
    }

    /// The extents the start still holds, and their bytes on the device.
    #[must_use]
    pub fn standing(&self) -> (u64, u64) {
        (self.standing, self.standing_bytes)
    }

    /// Canary: an id among those a log names, the greatest one the listing
    /// shows and one more, or past a gap at the start's first.
    #[cfg(any(inf_canary_start_ids_from_listing, inf_canary_start_ids_past_a_gap))]
    fn planted_id<F: SegmentFs>(&self, fs: &F) -> ExtentId {
        let past_a_gap = cfg!(inf_canary_start_ids_past_a_gap) && self.made == 0;
        let listed = super::list_extent_ids(fs, &self.at.ns_dir).unwrap_or_default();
        let last = listed.iter().map(|id| id.0).max().unwrap_or(0);
        ExtentId(last + if past_a_gap { 101 } else { 1 })
    }

    /// What they cost since last asked.
    pub fn take_spent(&mut self) -> StartIoSpent {
        std::mem::take(&mut self.spent)
    }

    /// Writes `value` to an extent of this start and syncs the file. Ahead
    /// of the start's first, the directory of the manifest is synced. The
    /// names stay owed to [`settle`](Self::settle).
    ///
    /// # Errors
    /// [`StartExtentError`]: the boot refuses, and [`discard_start_extents`]
    /// takes the start's files, a part of this one among them.
    pub fn write<F: SegmentFs>(
        &mut self,
        fs: &F,
        value: &[u8],
    ) -> Result<SealedExtent, StartExtentError> {
        let spent = StartExtentError::IdsSpent { ckpt_id: self.at.ckpt_id, made: self.tried };
        let (Some(ids), Some(count)) = (self.ids(), self.tried.checked_add(1)) else {
            return Err(spent);
        };
        let cold_dir = self.at.ns_dir.join("cold");
        if !self.owed {
            self.spent.file_ops = self.spent.file_ops.saturating_add(1);
            fs.create_dir_all(&cold_dir).map_err(StartExtentError::Io)?;
            // The planted canary writes under a checkpoint whose name a power
            // cut may take back.
            if !cfg!(inf_canary_start_ids_before_manifest) {
                self.sync_dir(fs, &self.at.unit_dir.clone())?;
            }
            self.owed = true;
        }
        self.tried = count;
        self.spent.file_ops = self.spent.file_ops.saturating_add(1);
        let StartIo { cell, ns, mode, .. } = self.at;
        let len = value.len() as u64;
        let id = ids.id(count);
        // The planted canaries number on from the listing.
        #[cfg(any(inf_canary_start_ids_from_listing, inf_canary_start_ids_past_a_gap))]
        let id = self.planted_id(fs);
        let mut writer = ExtentWriter::create_unnamed(fs, &cold_dir, id, cell, ns, len, mode)
            .map_err(StartExtentError::Io)?;
        writer.append_chunk(value).map_err(StartExtentError::Io)?;
        // The planted canary places the reference over bytes no barrier has
        // covered.
        let sealed = if cfg!(inf_canary_start_ref_before_sync) {
            writer.finish_deferred()?.0
        } else {
            writer.finish()?
        };
        self.spent.bytes = self.spent.bytes.saturating_add(sealed.device_bytes());
        self.spent.barriers = self.spent.barriers.saturating_add(1);
        self.made = self.made.saturating_add(1);
        self.standing = self.standing.saturating_add(1);
        self.standing_bytes = self.standing_bytes.saturating_add(sealed.device_bytes());
        Ok(sealed)
    }

    /// Removes an extent of this start whose reference died in the replay.
    ///
    /// # Errors
    /// The device refused the unlink: the boot refuses, for a file that
    /// stays would be met by the next start of this checkpoint alone.
    pub fn remove<F: SegmentFs>(
        &mut self,
        fs: &F,
        id: ExtentId,
        data_len: u64,
    ) -> Result<(), StartExtentError> {
        debug_assert!(self.ids().is_some_and(|ids| ids.made(id)), "an extent of this start");
        self.spent.file_ops = self.spent.file_ops.saturating_add(1);
        #[allow(
            clippy::disallowed_methods,
            reason = "unlink: none needed: no log record and no checkpoint names a start's \
                      extent before its hand-over"
        )]
        unlink_extent_file(fs, &self.at.ns_dir, id).map_err(StartExtentError::Io)?;
        self.standing = self.standing.saturating_sub(1);
        self.standing_bytes = self.standing_bytes.saturating_sub(extent_device_bytes(data_len));
        Ok(())
    }

    /// The hand-over's syncs, once: the extents' directory, and the
    /// namespace's, which holds its name. The second is synced though this
    /// start found the directory, for a start that was killed may have made
    /// it in the cache alone. After it a checkpoint may name the extents.
    ///
    /// # Errors
    /// The device refused a sync: the boot refuses.
    pub fn settle<F: SegmentFs>(&mut self, fs: &F) -> Result<(), StartExtentError> {
        // The planted canary lets a checkpoint name extents whose names are in
        // the cache alone.
        if !self.owed || cfg!(inf_canary_start_hand_over_unsynced) {
            return Ok(());
        }
        let ns_dir = self.at.ns_dir.clone();
        self.sync_dir(fs, &ns_dir.join("cold"))?;
        self.sync_dir(fs, &ns_dir)?;
        self.owed = false;
        Ok(())
    }

    fn sync_dir<F: SegmentFs>(&mut self, fs: &F, dir: &Path) -> Result<(), StartExtentError> {
        self.spent.barriers = self.spent.barriers.saturating_add(1);
        if inf_foundation::fault::fire(fault::DIR_FSYNC_FAIL) {
            return Err(StartExtentError::Io(fault::injected(fault::DIR_FSYNC_FAIL)));
        }
        fs.sync_dir(dir).map_err(StartExtentError::Io)
    }
}

/// Removes the extents a start made under `ids` in the namespace's
/// directory, by their names: a boot that refuses gives the disk back. Best
/// effort, for the next start of the same checkpoint removes what stays.
pub fn discard_start_extents<F: SegmentFs>(fs: &F, ns_dir: &Path, ids: StartExtentIds) {
    let cold_dir = ns_dir.join("cold");
    let Ok(OpenedDir::Open(mut stream)) = fs.open_listing(&cold_dir) else { return };
    let mut batch = NameBatch::new();
    // Bound: the directory's names; each `More` batch holds one at least.
    while let Ok(end) = stream.next_batch(&mut batch) {
        for name in batch.iter() {
            let id = name.to_str().and_then(parse_extent_file_name);
            if id.is_some_and(|id| ids.made(id)) {
                #[allow(
                    clippy::disallowed_methods,
                    reason = "unlink: none needed: no log record and no checkpoint names a \
                              start's extent before its hand-over"
                )]
                let _ = remove_listed(fs, &cold_dir.join(name));
            }
        }
        match end {
            BatchEnd::More => {}
            BatchEnd::End => return,
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: a whole listing of a fixture directory")]
mod tests {
    use super::*;
    use crate::blob::{LifeExtentId, list_extent_ids, open_extent};
    use crate::fs::sim::SimDisk;
    use inf_foundation::fault::{FaultSpec, arm, disarm_all};

    const UNIT: &str = "/d/shard-0";
    const NS: &str = "/d/shard-0/ns-16";

    fn start(ckpt_id: u64) -> StartExtents {
        StartExtents::new(StartIo {
            unit_dir: UNIT.into(),
            ns_dir: NS.into(),
            cell: 0,
            ns: NsId(16),
            mode: TierIoMode::Buffered,
            ckpt_id,
        })
    }

    fn disk() -> SimDisk {
        let disk = SimDisk::default();
        disk.create_dir_all(Path::new(UNIT)).expect("the shard's directory");
        disk
    }

    fn stored(disk: &SimDisk, id: ExtentId, len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut reader =
            open_extent(disk, Path::new(NS), id, TierIoMode::Buffered).expect("the extent opens");
        for at in (0..len).step_by(crate::BLOB_CHUNK_BYTES) {
            let take = (len - at).min(crate::BLOB_CHUNK_BYTES);
            let read = reader.read(at as u64, take, &mut out).expect("the device reads");
            read.expect("every frame's CRC");
        }
        out
    }

    /// A start pays two directory syncs over its extents and one ahead of
    /// them, not two an extent, and each extent its own sync.
    #[test]
    fn a_starts_directories_are_synced_once() {
        let (disk, mut start) = (disk(), start(3));
        start.settle(&disk).expect("nothing is owed");
        assert_eq!((disk.sync_dir_calls(), start.take_spent()), (0, StartIoSpent::default()));
        let value = vec![7u8; 5000];
        for n in 1..=4 {
            let sealed = start.write(&disk, &value).expect("an extent");
            assert_eq!(sealed.extent_id(), start.ids().expect("31 bits").id(n));
            assert_eq!(disk.sync_dir_calls(), 1, "the manifest's directory, before the first");
        }
        start.settle(&disk).expect("the names");
        start.settle(&disk).expect("nothing is owed");
        assert_eq!(disk.sync_dir_calls(), 3);
        let spent = start.take_spent();
        assert_eq!((spent.barriers, spent.file_ops), (4 + 3, 4 + 1));
        assert_eq!(spent.bytes, 4 * extent_device_bytes(5000));
        assert_eq!(start.standing(), (4, 4 * extent_device_bytes(5000)));
        assert_eq!(start.made(), 4);
    }

    /// After the hand-over's syncs a power cut takes no extent of the start,
    /// though its directory was made by a start before it that was killed.
    #[test]
    fn a_settled_start_survives_a_cut_whole() {
        for seed in 0..64 {
            let (disk, mut start) = (disk(), start(0));
            disk.create_dir_all(&Path::new(NS).join("cold")).expect("a killed start's");
            let values: Vec<Vec<u8>> = (1..4u8).map(|n| vec![n; 9000 * usize::from(n)]).collect();
            let ids: Vec<ExtentId> = values
                .iter()
                .map(|value| start.write(&disk, value).expect("an extent").extent_id())
                .collect();
            let mut calls = disk.call_cursor();
            start.settle(&disk).expect("the names");
            // The simulator loses no directory's own name, so the call is
            // the evidence that the namespace's was synced.
            let synced: Vec<PathBuf> = calls.take().into_iter().map(|call| call.path).collect();
            assert_eq!(synced, [Path::new(NS).join("cold"), PathBuf::from(NS)]);
            disk.power_cut(seed);
            for (id, value) in ids.iter().zip(&values) {
                assert_eq!(&stored(&disk, *id, value.len()), value, "seed {seed}");
            }
        }
    }

    /// The value a start stores in a `cold/` it found: the life that made the
    /// directory ended at the failed sync of the namespace's, the flush round's
    /// (ADR-0084 D4). The start's own sync answers `Ok` and proves nothing of
    /// that name (ADR-0255 D8), and a power cut takes the value. A file system
    /// that keeps a journal has ended by then and refuses the start; one that
    /// keeps none may answer as this disk does.
    #[test]
    #[ignore = "a start takes the directory a failed sync left for durable once its own sync \
                answers, so a cut takes the extents under it"]
    fn a_start_keeps_its_values_under_a_directory_a_failed_sync_left() {
        let disk = disk();
        disk.create_dir_all(&Path::new(NS).join("cold")).expect("the first round's");
        let ns = disk.open_dir(Path::new(NS)).expect("the namespace's");
        arm(fault::TIER_DIR_SYNC_FAIL, FaultSpec::Nth(1));
        let failed = disk.driver_sync_directory(ns.dir_fd().expect("sim fd"));
        disarm_all();
        failed.expect_err("and that life ends");
        let mut next = start(3);
        let sealed = next.write(&disk, &[7; 5000]).expect("a stored value's extent");
        next.settle(&disk).expect("a checkpoint may name it");
        disk.power_cut(1);
        let left = list_extent_ids(&disk, Path::new(NS)).expect("lists");
        assert_eq!(left, [sealed.extent_id()], "A CUT TOOK A COMMITTED VALUE");
    }

    #[test]
    fn a_refused_start_leaves_no_file() {
        let (disk, mut start) = (disk(), start(9));
        for n in 1..=4 {
            start.write(&disk, &vec![n; 6000]).expect("an extent");
        }
        let _ = start.take_spent();
        let ids = start.ids().expect("31 bits");
        for dead in [2, 3] {
            start.remove(&disk, ids.id(dead), 6000).expect("its reference died");
        }
        let unlinks = StartIoSpent { file_ops: 2, ..StartIoSpent::default() };
        assert_eq!(start.take_spent(), unlinks);
        assert_eq!(start.standing(), (2, 2 * extent_device_bytes(6000)));
        let left = list_extent_ids(&disk, Path::new(NS)).expect("lists");
        assert_eq!(left, [ids.id(1), ids.id(4)]);
        let kept = StartExtentIds::of(8).expect("31 bits").id(1);
        let life = LifeExtentId::FIRST.id();
        for id in [kept, life] {
            let made = ExtentWriter::create(
                &disk,
                Path::new(NS),
                id,
                0,
                NsId(16),
                1,
                TierIoMode::Buffered,
            );
            made.expect("another's extent");
        }
        discard_start_extents(&disk, Path::new(NS), start.ids().expect("31 bits"));
        let mut left = list_extent_ids(&disk, Path::new(NS)).expect("lists");
        left.sort_unstable();
        assert_eq!(left, [life, kept], "no other's");
    }

    /// A refused directory sync and a value no extent holds refuse the
    /// write, ahead of its file.
    #[test]
    fn a_refused_write_makes_no_file() {
        let (disk, mut start) = (disk(), start(5));
        arm(fault::DIR_FSYNC_FAIL, FaultSpec::Nth(1));
        let refused = start.write(&disk, b"v").expect_err("the manifest's directory");
        disarm_all();
        assert!(matches!(refused, StartExtentError::Io(_)));
        let refused = start.write(&disk, b"").expect_err("no bytes");
        let StartExtentError::Io(refused) = refused else { panic!("{refused}") };
        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(list_extent_ids(&disk, Path::new(NS)).expect("lists"), []);
    }

    #[test]
    fn a_checkpoint_past_the_ids_is_refused_before_a_file() {
        let (disk, mut start) = (disk(), start(1 << 31));
        let refused = start.write(&disk, b"v").expect_err("no id");
        assert!(matches!(refused, StartExtentError::IdsSpent { ckpt_id: 0x8000_0000, made: 0 }));
        assert_eq!(disk.sync_dir_calls(), 0);
        let mut last = self::start((1 << 31) - 1);
        last.tried = u32::MAX - 1;
        last.write(&disk, b"v").expect("the last id");
        let refused = last.write(&disk, b"v").expect_err("past it");
        assert!(matches!(refused, StartExtentError::IdsSpent { made: u32::MAX, .. }));
    }

    #[test]
    fn an_id_is_a_lifes_or_a_starts() {
        assert_eq!(LifeExtentId::FIRST.id(), ExtentId(1));
        assert_eq!(LifeExtentId::FIRST.next().id(), ExtentId(2));
        let last = LifeExtentId::LAST;
        assert_eq!(last.id(), ExtentId((1 << 63) - 1));
        assert_eq!(last.next(), last, "past the last, the last: its create is refused");
        for ckpt_id in [0, 1, (1 << 31) - 1] {
            let ids = StartExtentIds::of(ckpt_id).expect("31 bits");
            for count in [0, 1, u32::MAX] {
                assert_eq!(LifeExtentId::of(ids.id(count)), None, "{ckpt_id} {count}");
            }
        }
        for raw in [0, 1, u64::from(u32::MAX) + 1, last.id().0] {
            assert_eq!(LifeExtentId::of(ExtentId(raw)).map(LifeExtentId::id), Some(ExtentId(raw)));
        }
    }

    #[test]
    fn a_start_numbers_its_extents_under_its_checkpoint() {
        let ids = StartExtentIds::of(5).expect("31 bits");
        assert_eq!(ids.id(1), ExtentId(1 << 63 | 5 << 32 | 1));
        assert!(ids.made(ids.id(1)) && ids.made(ids.id(u32::MAX)));
        let (below, above) = (StartExtentIds::of(4), StartExtentIds::of(6));
        assert!(!ids.made(below.expect("4").id(u32::MAX)), "the checkpoint before");
        assert!(!ids.made(above.expect("6").id(1)), "the checkpoint after");
        assert!(!ids.made(ExtentId(5 << 32 | 1)), "a life's");
        assert!(StartExtentIds::of((1 << 31) - 1).is_some());
        for ckpt_id in [1 << 31, 1 << 32, u64::MAX] {
            assert_eq!(StartExtentIds::of(ckpt_id), None, "{ckpt_id}");
        }
    }
}
