//! A checkpoint's unit as its readers take it, and as a test writes one.
//!
//! [`RecoveredUnit`] is what a shard's directory names as durable: the
//! image, the position its log is replayed from, the tail's last named
//! segment, each tiered namespace's files and the secret they were placed
//! under. [`RecoveredUnit::read`] is its one constructor, and the decoder
//! behind it is private to this module's parent, so no other code reads a unit
//! by it: a second reader would be a second decoder. Each fact is one the
//! shard's root states too (ADR-0225 D2): a MANIFEST's list of segments, its
//! tier files' ranges and its flushed watermark are not here, since no open
//! reads them (ADR-0247 D4.1).
//!
//! [`write_unit`] is the one writer a test or a bench calls; a node's is its
//! checkpoint's swap.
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
use std::path::Path;

use inf_foundation::KeyHashId;

use super::{MANIFEST_FILE, MANIFEST_STAGING_FILE, Manifest, TierFileRange, TierNsManifest};
use crate::fs::SegmentFs;
use crate::lsn::{Lsn, SegmentId};
use crate::meta::{read_envelope, write_envelope};
use crate::record::NsId;

/// The tier files a unit names for one tiered namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierNames {
    /// The namespace.
    pub ns: NsId,
    /// Its files' ids, strictly ascending. A file's range is what its own
    /// header and footer state.
    pub files: Vec<u32>,
}

impl TierNames {
    /// The namespace's names where the unit names no file of it.
    #[must_use]
    pub fn none(ns: NsId) -> TierNames {
        TierNames { ns, files: Vec::new() }
    }

    /// Whether the unit names file `id`.
    #[must_use]
    pub fn names(&self, id: u32) -> bool {
        self.files.binary_search(&id).is_ok()
    }
}

impl From<&TierNsManifest> for TierNames {
    fn from(section: &TierNsManifest) -> TierNames {
        let files = section.files.iter().map(|file| file.id).collect();
        TierNames { ns: NsId(section.ns), files }
    }
}

/// The unit a shard's directory names, read whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveredUnit {
    key_hash: KeyHashId,
    image: Option<u64>,
    start: Lsn,
    last_segment: Option<SegmentId>,
    tiers: Vec<TierNames>,
}

impl RecoveredUnit {
    /// Reads the unit `shard_dir` names; `None` where it names none, and the
    /// whole retained log is then the unit.
    ///
    /// # Errors
    /// `InvalidData` where the file is damaged or states what no unit can:
    /// a boot refuses on it, and never takes it for an absent one. Any other
    /// I/O failure unchanged.
    pub fn read<F: SegmentFs>(fs: &F, shard_dir: &Path) -> io::Result<Option<RecoveredUnit>> {
        let Some(payload) = read_envelope(fs, &shard_dir.join(MANIFEST_FILE))? else {
            return Ok(None);
        };
        Manifest::decode(&payload)
            .map(|manifest| Some(RecoveredUnit::of(&manifest)))
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))
    }

    pub(super) fn of(manifest: &Manifest) -> RecoveredUnit {
        RecoveredUnit {
            key_hash: manifest.key_hash_id,
            image: Some(manifest.ckpt_id),
            start: manifest.begin_lsn,
            last_segment: manifest.segments.last().copied(),
            tiers: manifest.tiers.iter().map(TierNames::from).collect(),
        }
    }

    /// The canary's: an orphan image as a unit no file names.
    #[cfg(inf_canary_ckpt_orphan_loaded)]
    #[must_use]
    pub fn of_orphan(image: u64, start: Lsn, key_hash: KeyHashId) -> RecoveredUnit {
        let (image, last_segment) = (Some(image), Some(start.segment));
        RecoveredUnit { key_hash, image, start, last_segment, tiers: Vec::new() }
    }

    /// The identity of the secret the unit's refs were placed under
    /// (ADR-0232 D6).
    #[must_use]
    pub fn key_hash(&self) -> KeyHashId {
        self.key_hash
    }

    /// The image the unit names, `ckpt-{id}.ick`; `None` where it names none
    /// and all of it is the log from [`start`](Self::start).
    #[must_use]
    pub fn image(&self) -> Option<u64> {
        self.image
    }

    /// The position the log is replayed from.
    #[must_use]
    pub fn start(&self) -> Lsn {
        self.start
    }

    /// The log's floor: the segment of the start. Each segment below it is
    /// truncatable.
    #[must_use]
    pub fn floor(&self) -> SegmentId {
        self.start.segment
    }

    /// The last segment of the tail the unit names.
    #[must_use]
    pub fn last_segment(&self) -> Option<SegmentId> {
        self.last_segment
    }

    /// The tiered namespaces' files, strictly ascending by namespace.
    #[must_use]
    pub fn tiers(&self) -> &[TierNames] {
        &self.tiers
    }

    /// Namespace `ns`'s files, where the unit has a section of it.
    #[must_use]
    pub fn tier(&self, ns: NsId) -> Option<&TierNames> {
        self.tiers.iter().find(|tier| tier.ns == ns)
    }
}

/// A unit a test or a bench writes.
#[derive(Clone, Debug)]
pub struct UnitFixture {
    /// The image it names.
    pub image: u64,
    /// The position its log is replayed from.
    pub start: Lsn,
    /// The last segment of the tail it names, from the start's.
    pub last_segment: SegmentId,
    /// The tier files it names: a table's own statement of its commit, or
    /// [`UnitFixture::tier`]'s.
    pub tiers: Vec<TierNsManifest>,
    /// The secret its refs were placed under.
    pub key_hash: KeyHashId,
}

impl UnitFixture {
    /// A unit of an image and the tail in the start's own segment, which
    /// names no tier file.
    #[must_use]
    pub fn new(image: u64, start: Lsn, key_hash: KeyHashId) -> UnitFixture {
        UnitFixture { image, start, last_segment: start.segment, tiers: Vec::new(), key_hash }
    }

    /// A statement that names `files` of namespace `ns` by their ids alone:
    /// the ranges it carries are placeholders the encoder takes, a byte a
    /// file, which no open reads (ADR-0247 D4.1).
    #[must_use]
    pub fn tier(ns: NsId, files: &[u32]) -> TierNsManifest {
        let files: Vec<TierFileRange> = (0u64..)
            .zip(files)
            .map(|(base, &id)| TierFileRange { id, base, durable_len: 1 })
            .collect();
        TierNsManifest { ns: ns.0, flushed: files.len() as u64, files }
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            ckpt_id: self.image,
            begin_lsn: self.start,
            segments: (self.start.segment.0..=self.last_segment.0).map(SegmentId).collect(),
            tiers: self.tiers.clone(),
            key_hash_id: self.key_hash,
        }
    }
}

/// Makes `unit` the one `shard_dir` names, by the steps of the
/// [`crate::meta`] swap: on return it survives a power cut, and a crash at an
/// earlier step leaves the unit before it whole. A node publishes through its
/// checkpoint's swap alone; this is a test's (ADR-0221 D5).
///
/// # Errors
/// Any step's I/O failure, unchanged.
pub fn write_unit<F: SegmentFs>(fs: &F, shard_dir: &Path, unit: &UnitFixture) -> io::Result<()> {
    let payload = unit.manifest().encode();
    write_envelope(fs, shard_dir, MANIFEST_STAGING_FILE, MANIFEST_FILE, &payload)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: its fixtures' own MANIFEST (ADR-0221 D5)")]
mod tests {
    use inf_foundation::KeyHasher;

    use super::*;
    use crate::fs::mem::MemFs;

    /// What a fixture states is what a reader takes, each fact by its own
    /// accessor: two namespaces, one of them with no file.
    #[test]
    fn a_reader_takes_what_a_fixture_states() {
        let (fs, shard) = (MemFs::new(), Path::new("/shard-0"));
        fs.create_dir_all(shard).expect("the shard");
        assert_eq!(RecoveredUnit::read(&fs, shard).expect("no file"), None);

        let secret = KeyHasher::from_keys(7, 9).identity();
        let start = Lsn::new(SegmentId(3), 64);
        let mut fixture = UnitFixture::new(11, start, secret);
        write_unit(&fs, shard, &fixture).expect("a unit");
        let unit = RecoveredUnit::read(&fs, shard).expect("whole").expect("named");
        assert_eq!((unit.image(), unit.start(), unit.key_hash()), (Some(11), start, secret));
        assert_eq!((unit.floor(), unit.last_segment()), (SegmentId(3), Some(SegmentId(3))));
        assert!(unit.tiers().is_empty() && unit.tier(NsId(16)).is_none());

        fixture.last_segment = SegmentId(5);
        fixture.tiers =
            vec![UnitFixture::tier(NsId(16), &[2, 4, 7]), UnitFixture::tier(NsId(20), &[])];
        write_unit(&fs, shard, &fixture).expect("the next unit");
        let unit = RecoveredUnit::read(&fs, shard).expect("whole").expect("named");
        assert_eq!((unit.floor(), unit.last_segment()), (SegmentId(3), Some(SegmentId(5))));
        let tier = unit.tier(NsId(16)).expect("its section");
        assert_eq!(tier.files, [2, 4, 7]);
        assert_eq!(
            [1, 2, 3, 4, 7, 8].map(|id| tier.names(id)),
            [false, true, false, true, true, false]
        );
        assert_eq!(unit.tier(NsId(20)), Some(&TierNames::none(NsId(20))));
        assert_eq!(unit.tiers().len(), 2);
        assert!(unit.tier(NsId(17)).is_none());
    }

    /// A crash ahead of a first swap's rename leaves its staging file alone,
    /// whole: the shard names no unit until the rename.
    #[test]
    fn a_staged_unit_is_not_named() {
        let (fs, shard) = (MemFs::new(), Path::new("/shard-0"));
        fs.create_dir_all(shard).expect("the shard");
        let secret = KeyHasher::from_keys(7, 9).identity();
        let fixture = UnitFixture::new(11, Lsn::new(SegmentId(3), 64), secret);
        write_unit(&fs, shard, &fixture).expect("a unit");
        assert!(RecoveredUnit::read(&fs, shard).expect("whole").is_some(), "VACUOUS: no unit");
        fs.rename(&shard.join(MANIFEST_FILE), &shard.join(MANIFEST_STAGING_FILE))
            .expect("the name taken back");
        assert_eq!(RecoveredUnit::read(&fs, shard).expect("no unit"), None);
    }

    /// A file that is there and is not a unit is a refusal, never an absence.
    #[test]
    fn a_damaged_unit_is_refused_and_never_absent() {
        let (fs, shard) = (MemFs::new(), Path::new("/shard-0"));
        fs.create_dir_all(shard).expect("the shard");
        let unit = Manifest {
            ckpt_id: 1,
            begin_lsn: Lsn::new(SegmentId(3), 64),
            // The floor's segment is not the first the list names.
            segments: vec![SegmentId(4)],
            tiers: Vec::new(),
            key_hash_id: KeyHasher::from_keys(7, 9).identity(),
        };
        write_envelope(&fs, shard, MANIFEST_STAGING_FILE, MANIFEST_FILE, &unit.encode())
            .expect("a sound envelope");
        let error = RecoveredUnit::read(&fs, shard).expect_err("no unit states it");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
