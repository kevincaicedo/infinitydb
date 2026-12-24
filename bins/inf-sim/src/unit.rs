//! The harness's own reader of a checkpoint's unit: what a shard's directory
//! names on the simulated disk. It is a second implementation on purpose: of
//! the engine it takes the types a fact is held in and none of its reader's
//! code or constants, so an oracle that reads the unit judges the engine's
//! writer and not the engine's own answer.
//! Each of the simulator's readers takes [`read_unit`]; the engine's
//! constructor is refused in this crate by `scripts/check-cell-denylist.sh`.
//!
//! The file is `magic "INFMETA1" · len u32 · payload · crc u32`, `crc` being
//! CRC32C over all before it. The payload is `magic "INFMAN1\0" · epoch u32 ·
//! image u64 · start u64 · key-hash id u64`, then the tail's segments, a
//! `count u32` and its `u32`s, then the tier sections, a `count u32` and for
//! each `ns u32 · watermark u64 · count u32` and its files, `id u32 · base u64
//! · length u64`. Every integer is little-endian.
//!
//! The format's bounds are stated here again, for a boot refuses a unit past
//! one: read as sound, it would hide that its shard never opens.

use std::io;
use std::path::Path;

use inf_log::fs::sim::SimDisk;
use inf_log::fs::{SegmentFile, SegmentFs};
use inf_log::{Lsn, SegmentId, TierNames};
use inf_store::NsId;

use crate::root_judge::reader::crc32c;

/// The bytes of a whole file.
const FILE_BYTES_MAX: u64 = 64 << 20;
/// The tail's segments a unit names.
const SEGMENTS_MAX: u32 = 1 << 20;
/// Its tier sections.
const SECTIONS_MAX: u32 = 1 << 16;
/// The files of one section.
const FILES_MAX: u32 = 1 << 20;
/// One past a tier's last address: a watermark lies below it.
const ADDRESS_END: u64 = 1 << 48;

/// A tier file the unit names, with the range it states of it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct NamedFile {
    pub(crate) id: u32,
    pub(crate) base: u64,
    pub(crate) len: u64,
}

/// The files the unit names for one tiered namespace, ascending by id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NamedTier {
    pub(crate) ns: NsId,
    pub(crate) files: Vec<NamedFile>,
}

impl NamedTier {
    /// What the store's map of the namespace takes of it.
    pub(crate) fn names(&self) -> TierNames {
        TierNames { ns: self.ns, files: self.files.iter().map(|file| file.id).collect() }
    }

    /// One past the last address a named file holds; 0 with none.
    pub(crate) fn end(&self) -> u64 {
        self.files.last().map_or(0, |file| file.base + file.len)
    }
}

/// A unit, as the disk holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Unit {
    /// The image it names, `ckpt-{id}.ick`.
    pub(crate) image: Option<u64>,
    /// The position the log is replayed from.
    pub(crate) start: Lsn,
    /// The tail's named segments, ascending from the start's.
    pub(crate) segments: Vec<SegmentId>,
    pub(crate) tiers: Vec<NamedTier>,
    /// The identity of the secret its refs were placed under.
    pub(crate) key_hash: u64,
}

impl Unit {
    /// The segment of the start: the log's floor.
    pub(crate) fn floor(&self) -> SegmentId {
        self.start.segment
    }

    /// The section of namespace `ns`.
    pub(crate) fn tier(&self, ns: NsId) -> Option<&NamedTier> {
        self.tiers.iter().find(|tier| tier.ns == ns)
    }
}

/// The unit `shard` names on `disk`; `None` where it names none.
pub(crate) fn read_unit(disk: &SimDisk, shard: &Path) -> Result<Option<Unit>, String> {
    read_file(disk, &shard.join("MANIFEST"))
}

/// The unit staged in `shard` for a swap that has not committed; `None` where
/// none stands.
pub(crate) fn read_staged(disk: &SimDisk, shard: &Path) -> Result<Option<Unit>, String> {
    read_file(disk, &shard.join("MANIFEST.new"))
}

fn read_file(disk: &SimDisk, path: &Path) -> Result<Option<Unit>, String> {
    let file = match disk.open_read(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    let size = file.file_size().map_err(|err| err.to_string())?;
    if size > FILE_BYTES_MAX {
        return Err(format!("the file is {size} bytes, past {FILE_BYTES_MAX}"));
    }
    let mut bytes = vec![0; usize::try_from(size).map_err(|err| err.to_string())?];
    let mut at = 0;
    while at < bytes.len() {
        match file.read_at(at as u64, &mut bytes[at..]).map_err(|err| err.to_string())? {
            0 => return Err(format!("the file ends at {at} of {size} bytes")),
            read => at += read,
        }
    }
    decode(&bytes).map(Some)
}

/// The fields of a file, taken front to back.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let (taken, rest) = self.0.split_at_checked(len).ok_or("cut short")?;
        self.0 = rest;
        Ok(taken)
    }

    fn u32(&mut self) -> Result<u32, String> {
        self.take(4).map(|field| u32::from_le_bytes(field.try_into().expect("four bytes")))
    }

    fn u64(&mut self) -> Result<u64, String> {
        self.take(8).map(|field| u64::from_le_bytes(field.try_into().expect("eight bytes")))
    }

    /// How many `what` follow, `max` at most.
    fn count(&mut self, what: &str, max: u32) -> Result<u32, String> {
        let count = self.u32()?;
        if count <= max { Ok(count) } else { Err(format!("{count} {what}, past {max}")) }
    }

    fn expect(&mut self, what: &str, bytes: &[u8]) -> Result<(), String> {
        let found = self.take(bytes.len())?;
        if found == bytes { Ok(()) } else { Err(format!("{what} {found:02x?}")) }
    }
}

fn decode(file: &[u8]) -> Result<Unit, String> {
    let (covered, crc) = file.split_last_chunk::<4>().ok_or("no checksum")?;
    if crc32c(covered) != u32::from_le_bytes(*crc) {
        return Err("its checksum fails".into());
    }
    let mut fields = Fields(covered);
    fields.expect("the file's magic is", b"INFMETA1")?;
    if fields.u32()? as usize != fields.0.len() {
        return Err("its length is not its payload's".into());
    }
    decode_payload(fields)
}

fn decode_payload(mut fields: Fields<'_>) -> Result<Unit, String> {
    fields.expect("the payload's magic is", b"INFMAN1\0")?;
    fields.expect("the format epoch is", &3_u32.to_le_bytes())?;
    let image = Some(fields.u64()?);
    let start = Lsn::from_u64(fields.u64()?);
    let key_hash = fields.u64()?;
    let mut segments = Vec::new();
    for _ in 0..fields.count("segments", SEGMENTS_MAX)? {
        segments.push(SegmentId(fields.u32()?));
    }
    if segments.first() != Some(&start.segment) || !segments.is_sorted_by(|a, b| a < b) {
        return Err(format!("the segments {segments:?} do not ascend from {start:?}"));
    }
    let mut tiers = Vec::<NamedTier>::new();
    for _ in 0..fields.count("tier sections", SECTIONS_MAX)? {
        tiers.push(decode_tier(&mut fields)?);
    }
    if !tiers.is_sorted_by(|a, b| a.ns < b.ns) {
        return Err("the tier sections do not ascend".into());
    }
    if !fields.0.is_empty() {
        return Err(format!("{} bytes past its last field", fields.0.len()));
    }
    Ok(Unit { image, start, segments, tiers, key_hash })
}

fn decode_tier(fields: &mut Fields<'_>) -> Result<NamedTier, String> {
    let (ns, watermark) = (NsId(fields.u32()?), fields.u64()?);
    if watermark >= ADDRESS_END {
        return Err(format!("{ns:?}: the watermark {watermark} is no address"));
    }
    let mut files = Vec::<NamedFile>::new();
    let mut end = 0_u64;
    for _ in 0..fields.count("tier files", FILES_MAX)? {
        let file = NamedFile { id: fields.u32()?, base: fields.u64()?, len: fields.u64()? };
        let ascends = files.last().is_none_or(|before| before.id < file.id) && file.base >= end;
        let file_end = file.base.checked_add(file.len).filter(|&past| past <= watermark);
        let Some(file_end) = file_end.filter(|_| ascends && file.len > 0) else {
            return Err(format!("{ns:?}: {file:?} past {end}, under the watermark {watermark}"));
        };
        end = file_end;
        files.push(file);
    }
    Ok(NamedTier { ns, files })
}

#[cfg(test)]
mod tests {
    use inf_log::{TierFileRange, TierNsManifest, UnitFixture, write_unit};
    use inf_store::KeyHasher;

    use super::*;

    const SHARD: &str = "node/shard-0";

    fn fixture() -> UnitFixture {
        let file = |id, base, durable_len| TierFileRange { id, base, durable_len };
        let start = Lsn::new(SegmentId(3), 0x40);
        UnitFixture {
            last_segment: SegmentId(5),
            tiers: vec![
                TierNsManifest {
                    ns: 16,
                    flushed: 90,
                    files: vec![file(1, 0, 40), file(4, 50, 40)],
                },
                TierNsManifest { ns: 17, flushed: 0, files: Vec::new() },
            ],
            ..UnitFixture::new(7, start, KeyHasher::default().identity())
        }
    }

    fn written() -> SimDisk {
        let disk = SimDisk::new();
        disk.create_dir_all(Path::new(SHARD)).expect("the shard");
        write_unit(&disk, Path::new(SHARD), &fixture()).expect("the unit");
        disk
    }

    fn bytes_of(disk: &SimDisk) -> Vec<u8> {
        let file = disk.open_read(&Path::new(SHARD).join("MANIFEST")).expect("the unit");
        let mut bytes = vec![0; file.file_size().expect("a size") as usize];
        assert_eq!(file.read_at(0, &mut bytes).expect("a read"), bytes.len());
        bytes
    }

    /// `bytes` with `edit` made and the checksum that covers it.
    fn resealed(bytes: &[u8], edit: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut covered = bytes[..bytes.len() - 4].to_vec();
        edit(&mut covered);
        let len = (covered.len() - 12) as u32;
        covered[8..12].copy_from_slice(&len.to_le_bytes());
        let crc = crc32c(&covered);
        covered.extend_from_slice(&crc.to_le_bytes());
        covered
    }

    #[test]
    fn the_harness_reads_what_the_engine_writes() {
        let disk = written();
        let unit = read_unit(&disk, Path::new(SHARD)).expect("reads").expect("a unit");
        let want = fixture();
        let segments: Vec<SegmentId> = (3..=5).map(SegmentId).collect();
        assert_eq!((unit.image, unit.start), (Some(want.image), want.start));
        assert_eq!((unit.key_hash, &unit.segments), (want.key_hash.to_u64(), &segments));
        assert_eq!(unit.floor(), SegmentId(3));
        assert_eq!(unit.tiers.len(), want.tiers.len());
        for (read, wrote) in unit.tiers.iter().zip(&want.tiers) {
            let files: Vec<TierFileRange> = (read.files.iter())
                .map(|file| TierFileRange { id: file.id, base: file.base, durable_len: file.len })
                .collect();
            assert_eq!((read.ns.0, &files), (wrote.ns, &wrote.files));
            assert_eq!(read.names(), TierNames::from(wrote));
            assert_eq!(read.end(), wrote.files.last().map_or(0, TierFileRange::end));
            assert_eq!(unit.tier(read.ns), Some(read));
        }
        assert_eq!(unit.tier(NsId(99)), None);
        assert_eq!(read_staged(&disk, Path::new(SHARD)), Ok(None), "nothing is staged");
        assert_eq!(read_unit(&disk, Path::new("node/shard-1")), Ok(None), "no unit, no error");
    }

    /// A disk that fails the read says nothing of the unit: never an absence.
    #[test]
    fn a_failed_read_is_no_absence() {
        let disk = written();
        disk.cut_after_ops(0);
        assert!(disk.create_dir_all(Path::new(SHARD)).is_err(), "VACUOUS: the disk still serves");
        assert!(read_unit(&disk, Path::new(SHARD)).is_err());
        assert!(read_unit(&disk, Path::new("node/shard-1")).is_err());
    }

    /// No damaged file reads: a bit turned anywhere, or the file cut short.
    #[test]
    fn a_damaged_file_is_refused() {
        let bytes = bytes_of(&written());
        assert!(decode(&bytes).is_ok(), "VACUOUS: the file does not read whole");
        for bit in 0..bytes.len() * 8 {
            let mut turned = bytes.clone();
            turned[bit / 8] ^= 1 << (bit % 8);
            assert!(decode(&turned).is_err(), "bit {bit}");
        }
        for len in 0..bytes.len() {
            assert!(decode(&bytes[..len]).is_err(), "cut at {len}");
        }
    }

    /// Each field's own rule, under a checksum that holds. The payload begins
    /// at 12: the segments' count is at 48, their ids at 52, 56 and 60, the
    /// sections' count at 64, the first section at 68 and its files at 84.
    #[test]
    fn a_file_that_breaks_the_format_is_refused() {
        let bytes = bytes_of(&written());
        assert_eq!(decode(&resealed(&bytes, |_| ())), decode(&bytes), "VACUOUS: the reseal");
        let puts: [(&str, usize, &[u8]); 12] = [
            ("the file's magic", 0, b"X"),
            ("the payload's magic", 12, b"X"),
            ("the epoch", 20, &[2]),
            ("a first segment that is not the start's", 52, &[2]),
            ("a segment twice", 56, &[3]),
            ("a section twice", 124, &[16]),
            ("a file's id twice", 104, &[1]),
            ("a file that overlaps the one before it", 108, &[39]),
            ("a file of no byte", 116, &[0]),
            ("a file past the watermark", 116, &[41]),
            ("a file past the address space", 108, &[0xFF; 8]),
            ("a watermark past the address space", 72, &(1_u64 << 48).to_le_bytes()),
        ];
        for (what, at, put) in puts {
            let broken = resealed(&bytes, |file| file[at..at + put.len()].copy_from_slice(put));
            assert_ne!(broken, bytes, "VACUOUS: {what}");
            assert!(decode(&broken).is_err(), "{what} was read");
        }
        assert!(decode(&resealed(&bytes, |file| file.push(0))).is_err(), "a byte past the end");
        let mut lies = bytes.clone();
        lies[8] ^= 1;
        let end = lies.len() - 4;
        let crc = crc32c(&lies[..end]);
        lies[end..].copy_from_slice(&crc.to_le_bytes());
        assert!(decode(&lies).is_err(), "a length that is not the payload's");
    }

    /// A boot refuses a unit past one of the format's bounds, so an oracle
    /// that called it sound would judge a shard that never opens. Each list is
    /// read at its bound and refused one past it.
    #[test]
    fn a_list_past_its_bound_is_refused() {
        let bytes = bytes_of(&written());
        let ids = |count: u32| (3..3 + count).flat_map(u32::to_le_bytes).collect::<Vec<u8>>();
        let segments = |count: u32| {
            resealed(&bytes, |file| {
                file.splice(48..64, [&count.to_le_bytes()[..], &ids(count)].concat());
            })
        };
        let sections = |count: u32| {
            let section = |ns: u32| [&ns.to_le_bytes()[..], &[0; 12]].concat();
            let list: Vec<u8> = (0..count).flat_map(section).collect();
            resealed(&bytes, |file| {
                file.splice(64.., [&count.to_le_bytes()[..], &list].concat());
            })
        };
        let files = |count: u32| {
            let file = |id: u32| {
                let base = u64::from(id).to_le_bytes();
                [&id.to_le_bytes()[..], &base, &1_u64.to_le_bytes()].concat()
            };
            let list: Vec<u8> = (0..count).flat_map(file).collect();
            let head = [&1_u32.to_le_bytes()[..], &16_u32.to_le_bytes()].concat();
            let mark = u64::from(count).to_le_bytes();
            resealed(&bytes, |file| {
                file.splice(64.., [&head[..], &mark, &count.to_le_bytes(), &list].concat());
            })
        };
        let judged = |what: &str, bound: u32, of: &dyn Fn(u32) -> Vec<u8>| {
            assert!(decode(&of(bound)).is_ok(), "VACUOUS: {bound} {what}");
            assert!(decode(&of(bound + 1)).is_err(), "{bound} {what} and one were read");
        };
        judged("segments", 1 << 20, &segments);
        judged("sections", 1 << 16, &sections);
        judged("files", 1 << 20, &files);
    }

    /// The file's size is judged before a byte of it is read.
    #[test]
    fn a_file_past_the_envelopes_bound_is_refused_by_its_size() {
        let disk = SimDisk::new();
        disk.create_dir_all(Path::new(SHARD)).expect("the shard");
        let mut file = disk.create_meta(&Path::new(SHARD).join("MANIFEST")).expect("a file");
        file.write_at((64 << 20) - 1, &[0]).expect("a file at the bound");
        let refused = read_unit(&disk, Path::new(SHARD)).expect_err("zeros are no unit");
        assert!(refused.contains("checksum"), "refused before it was read: {refused}");
        file.write_at(64 << 20, &[0]).expect("a byte past the bound");
        let refused = read_unit(&disk, Path::new(SHARD)).expect_err("no unit is so long");
        assert!(refused.contains("67108865 bytes"), "refused for another reason: {refused}");
    }
}
