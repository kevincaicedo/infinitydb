//! Tiered-namespace boot recovery (ADR-0057 D6 as ADR-0247 D4 restates
//! it): consume one MANIFEST v2 tier section, for the ids it names alone,
//! and hand back a serving-ready pair — the table (new life at the named
//! files' greatest end) and the flush pipeline (catalog seeded, next file
//! id reserved). The composition:
//!
//! 1. **Map tier files** ([`NsTierMap`], a unit at a time). Each named
//!    file states its own range: `base` in its header, its length in its
//!    footer (two block reads — frame CRCs verify lazily on read; an eager
//!    pass would read the whole cold tier at boot). The section's `base`,
//!    `durable_len` and `flushed` are not read. A named file with no valid
//!    footer refuses the open: a unit names only sealed files, and nothing
//!    is recovered unsealed, so a boot that fits writes no tier byte
//!    (ADR-0247 D4.1, D4.2). Then `cold/` is listed a batch at a time:
//!    files on disk the manifest does not name, sealed or not, are
//!    dead-life garbage, deleted before any new flush; extent names are
//!    collected.
//! 2. **Seed the new life** at `life_origin` = the greatest end among the
//!    named files, 0 with none (ADR-0247 D4.4) — collision-free because
//!    no named file holds an address at or above it and every ref lies
//!    below it; a retired top file's addresses and a trailing gap's are
//!    minted again, and image records carry no addresses at all.
//! 3. The caller then loads the checkpoint (images re-append at the new
//!    tail; ref sections apply through [`apply_ref_section`], each ref
//!    checked below the origin) and replays the WAL tail through
//!    the replay machine ([`TierReplay`]) and the table's `replay_*`
//!    entries (ADR-0174 D3): a record the window cannot hold demotes
//!    through the boot pipeline instead of failing the boot (D1), and a
//!    record sealed by that step is settled against its cold twins by
//!    an identity-checked read through a held handle (R7).
//!
//! Fail-stop philosophy: the manifest is the only authority for which
//! files a unit holds — a named file that is missing, mis-identified,
//! unsealed, or whose own range overlaps the one named before it is
//! `InvalidData`, never a silent skip or a repair (ADR-0221 D17).

use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;

use inf_foundation::bounded::CapCensus;
use inf_foundation::{KeyHasher, LogicalAddr};
use inf_log::TierNames;
use inf_log::blob::{
    ExtentId, LifeExtentId, StartExtentIds, parse_extent_file_name, parse_quarantined_file_name,
};
use inf_log::ckpt::{IckBlobRefSection, IckLiveSetSection, IckRefSection};
use inf_log::flush::{BootFlush, TierFileMeta, TierFlush, TierFlushConfig};
use inf_log::fs::{ListingUnit, ListingWalk, OpenedDir, Removal, SegmentFs, remove_listed};
use inf_log::tier::{SealReason, parse_tier_file_name, probe_tier_file, tier_file_name};

use crate::address_space::AddressSpaceConfig;
use crate::demote::DemotionConfig;
use crate::instance::InstanceIssuer;
use crate::limits::ID_CHUNK_IDS;
use crate::tiered::TieredTable;
use crate::tiered::replay::TierReplay;

/// The first chunk's first capacity, in ids: 64 bytes. A doubling seed
/// below the chunk, no bound of its own.
const FIRST_CHUNK_IDS: usize = 8;
const _: () = assert!(ID_CHUNK_IDS.is_multiple_of(FIRST_CHUNK_IDS), "the doublings reach a chunk");

/// A boot list of `u64` ids in fixed chunks of [`ID_CHUNK_IDS`] (ADR-0174
/// A1): a push fills the last chunk or starts a new one, so no push copies
/// the list — an O(n) copy inside one unit, at a doubling, would be a unit
/// no budget bounds. The first chunk alone grows by doubling, from
/// [`FIRST_CHUNK_IDS`] to a full chunk: a short list holds its ids' bytes,
/// not a chunk's 32 KiB, and a doubling copies less than one chunk. Read by
/// index: an index into a list nothing appends to any more names one id
/// across recovery steps.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IdChunks {
    /// Every chunk but the last is full.
    chunks: Vec<Vec<u64>>,
    len: usize,
}

impl IdChunks {
    /// An empty list.
    #[must_use]
    pub fn new() -> IdChunks {
        IdChunks::default()
    }

    /// Appends `id`.
    pub fn push(&mut self, id: u64) {
        match self.chunks.last_mut() {
            Some(chunk) if chunk.len() < ID_CHUNK_IDS => {
                // Only the first chunk is ever full to its capacity below a
                // chunk: it doubles, at most to a whole one.
                if chunk.len() == chunk.capacity() {
                    chunk.reserve_exact(chunk.len().min(ID_CHUNK_IDS - chunk.len()));
                }
                chunk.push(id);
            }
            Some(_) | None => {
                let ids = if self.chunks.is_empty() { FIRST_CHUNK_IDS } else { ID_CHUNK_IDS };
                let mut chunk = Vec::with_capacity(ids);
                chunk.push(id);
                self.chunks.push(chunk);
            }
        }
        self.len += 1;
    }

    /// The ids listed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no id is listed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The ids from index `at` to the end of its chunk, in list order:
    /// empty at or past `len()`, non-empty below it.
    #[must_use]
    pub fn run_from(&self, at: usize) -> &[u64] {
        let (chunk, offset) = (at / ID_CHUNK_IDS, at % ID_CHUNK_IDS);
        self.chunks.get(chunk).and_then(|ids| ids.get(offset..)).unwrap_or_default()
    }

    /// The ids from index `at` on, in list order.
    pub fn iter_from(&self, at: usize) -> impl Iterator<Item = u64> + '_ {
        let (chunk, offset) = (at / ID_CHUNK_IDS, at % ID_CHUNK_IDS);
        self.chunks.iter().skip(chunk).enumerate().flat_map(move |(i, ids)| {
            let from = if i == 0 { offset } else { 0 };
            ids.get(from..).unwrap_or_default().iter().copied()
        })
    }

    /// The ids in list order.
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.iter_from(0)
    }

    /// Whether `id` is listed: a scan, for tests and oracles.
    #[must_use]
    pub fn contains(&self, id: &u64) -> bool {
        self.iter().any(|listed| listed == *id)
    }

    /// The ids as one vector, for tests and oracles: a copy.
    #[must_use]
    pub fn to_vec(&self) -> Vec<u64> {
        self.iter().collect()
    }
}

impl FromIterator<u64> for IdChunks {
    fn from_iter<I: IntoIterator<Item = u64>>(ids: I) -> IdChunks {
        let mut list = IdChunks::new();
        // Bound: the iterator's ids, one push each.
        for id in ids {
            list.push(id);
        }
        list
    }
}

/// Boot facts for the log line and the ledger (counts, not policy).
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct TierRecoverStats {
    /// Named files accepted: each sealed, its range its own.
    pub files_sealed: u32,
    /// Un-manifested dead-life files deleted from the cold dir, the extents
    /// of dead starts of the same checkpoint among them.
    pub files_removed: u32,
}

/// One recovered tiered namespace: the new-life table, its boot replay
/// machine over the seeded flush pipeline, and the boot facts.
pub struct RecoveredTier<F: SegmentFs> {
    /// New life at `life_origin` = the named files' greatest end; watermarks all at
    /// the origin (RAM starts cold — disclosed, L10). Live/dead counters
    /// boot *unreconciled* for the cold set (S14's lazy rebuild owns
    /// them).
    pub table: TieredTable,
    /// The replay machine (ADR-0174), `Seeded`:
    /// the boot pipeline — catalog seeded with the manifested files,
    /// `next_id` above every named id, the creation-mode handle of every
    /// manifested file held, the barrier claim rule — and the counters.
    /// Its `hand_over` is the plane's pipeline and the handles.
    pub replay: TierReplay<F>,
    /// Blob-extent ids present on disk, in the listing's order (names only
    /// — no content reads; M4-S17, ADR-0061 D6): no consumer reads an
    /// order, so none is sorted (on a real filesystem the order is its own,
    /// hash order on an ext4 htree). The caller hands this to
    /// [`TieredTable::extent_sweep_seed`] **after** checkpoint + tail
    /// replay complete: liveness is decided by the post-replay
    /// refcounts, never by the manifest — the tier-file "unmanifested ⇒
    /// garbage" rule deliberately does not extend to extents.
    pub extents_listed: IdChunks,
    /// `.quarantine`-named extent ids (ADR-0096 D3), in the listing's order
    /// — boot orphans a previous life renamed instead of unlinking. Handed
    /// to the same sweep seed; ids the replayed map references come back
    /// for revival, the rest await their second-verdict unlink.
    pub extents_quarantined: IdChunks,
    /// Boot facts.
    pub stats: TierRecoverStats,
}

/// What one unit of a namespace's tier map did, in the counts its prices
/// read (ADR-0174 A1): the recovery driver charges each at its `limits`
/// price, so a step's charge is the units it ran.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct MapWork {
    /// Boot file operations: an open, a removal, a listing's open and
    /// each batch it reads.
    pub file_ops: u64,
    /// Tier block reads: a probe's header and footer.
    pub tier_reads: u64,
    /// Barriers: a dropped namespace's sweep's directory sync. The map
    /// of a namespace the unit names asks none: it writes no tier byte.
    pub barriers: u64,
    /// RAM units: a listed name handled, a catalog file built.
    pub ram_units: u64,
}

/// What one [`NsTierMap::step`] answered.
#[must_use]
pub enum MapStep {
    /// One unit ran.
    Ran(MapWork),
    /// Every unit but the build has run, the listing at its end: the
    /// witness [`NsTierMap::build`] takes.
    Mapped(MapEnded),
}

/// The witness that a tier map's listing reached its end: made only by
/// [`NsTierMap::step`]'s `Mapped` answer, taken by
/// [`NsTierMap::build`], so a build before the listing ended does not
/// compile.
#[must_use]
pub struct MapEnded(());

/// Where a namespace's tier map stands: its units, in their one order.
enum MapStage<F: SegmentFs> {
    /// The probe of named file `at` (its header and footer).
    Probe { at: usize },
    /// File `at` checked, sealed for its footer's reason, its range its
    /// own: its held handle.
    Handle { at: usize, range: OwnRange, reason: SealReason },
    /// The `cold/` listing, not opened yet.
    ListOpen,
    /// The held listing, walked a unit at a time.
    Listing { walk: ListingWalk<F::DirStream> },
    /// Every unit but the build has run.
    Mapped,
    /// A unit failed: the boot refuses, and the map is never stepped again.
    Refused,
}

/// A named file's range as the file states it (ADR-0247 D4.1): `base` from
/// its header, `data_len` from its footer. Made by the probe alone, after
/// the footer and the order check, so a catalog entry is built from a
/// sealed file's own facts and from nothing the section states.
#[derive(Copy, Clone, Debug)]
struct OwnRange {
    base: LogicalAddr,
    data_len: u64,
}

/// One tiered namespace's tier map (ADR-0174 D4, A1; ADR-0202): the one
/// home of what the map gathers — the catalog, the held handles, the two
/// id lists and the boot facts — and of the order of its units: each
/// named file probed and its handle opened, then `cold/` listed a batch at a time,
/// one name a unit, then the build. Both drivers step this one machine:
/// [`recover_tiered_ns`] whole, and the recovery driver of the server under
/// its step budget. Between two steps nothing but this map writes the
/// namespace's `cold/`, and the section it maps is the caller's immutable
/// manifest, so an index into its files names one file.
pub struct NsTierMap<F: SegmentFs> {
    fs: F,
    boot_ckpt_id: u64,
    flush_config: TierFlushConfig,
    space: AddressSpaceConfig,
    demote: DemotionConfig,
    initial_keys: usize,
    hasher: KeyHasher,
    census: Rc<CapCensus>,
    cold_dir: PathBuf,
    catalog: Vec<TierFileMeta>,
    handles: Vec<(u32, F::File)>,
    extents_listed: IdChunks,
    extents_quarantined: IdChunks,
    stats: TierRecoverStats,
    /// The greatest end among the files mapped so far: the next named
    /// file's floor (their ranges ascend with their ids), and the new
    /// life's origin at the build (ADR-0247 D4.4).
    named_end: u64,
    stage: MapStage<F>,
}

impl<F: SegmentFs> NsTierMap<F> {
    /// A map of `tier`'s namespace, at its first unit. The flush config's
    /// `{shard_dir, cell, ns, mode}` name the namespace; `space`'s
    /// `life_origin` is overridden with the named files' greatest end at
    /// the build; `boot_ckpt_id` is the manifested checkpoint's id (the
    /// recovered files' initial unref stamp — M4-S15, ADR-0059 D3).
    // the recovery entry's seven inputs, the key hasher (ADR-0232) and the
    // cell's cap census, which the recovered pipeline's holders register on
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        fs: F,
        tier: &TierNames,
        boot_ckpt_id: u64,
        flush_config: TierFlushConfig,
        space: AddressSpaceConfig,
        demote: DemotionConfig,
        initial_keys: usize,
        hasher: KeyHasher,
        census: &Rc<CapCensus>,
    ) -> NsTierMap<F> {
        assert_eq!(flush_config.ns, tier.ns, "manifest section vs pipeline namespace");
        // The directory is not created here: a namespace that never flushed
        // has none, the pipeline creates it with its first tier file, and a
        // boot that fits writes nothing for the namespace (ADR-0174 D5) — a
        // full device refuses a mkdir. A section that names files needs it,
        // and their probes refuse typed when it is missing.
        let cold_dir = flush_config.shard_dir.join("cold");
        NsTierMap {
            fs,
            boot_ckpt_id,
            flush_config,
            space,
            demote,
            initial_keys,
            hasher,
            census: Rc::clone(census),
            cold_dir,
            catalog: Vec::with_capacity(tier.files.len()),
            handles: Vec::with_capacity(tier.files.len()),
            extents_listed: IdChunks::new(),
            extents_quarantined: IdChunks::new(),
            stats: TierRecoverStats::default(),
            named_end: 0,
            stage: MapStage::Probe { at: 0 },
        }
    }

    /// The map's namespace.
    #[must_use]
    pub fn ns(&self) -> inf_log::NsId {
        self.flush_config.ns
    }

    /// The boot facts so far.
    #[must_use]
    pub fn stats(&self) -> TierRecoverStats {
        self.stats
    }

    /// Runs the next unit over `tier` — the same section every call — and
    /// answers what it did. `Mapped` once only the build is left.
    ///
    /// # Errors
    /// I/O failures; `InvalidData` when a named file is missing, its header
    /// names another cell or namespace, it has no valid footer, or its own
    /// range begins below the end of the file named before it. After an
    /// `Err` every call refuses.
    pub fn step(&mut self, tier: &TierNames) -> io::Result<MapStep> {
        debug_assert_eq!(tier.ns, self.flush_config.ns, "one section, every step");
        let mut work = MapWork::default();
        // Bound: one unit with work, past the stage moves that do none
        // (a listing's end, the files' end): at most three moves.
        loop {
            let stage = std::mem::replace(&mut self.stage, MapStage::Refused);
            self.stage = self.run(stage, tier, &mut work)?;
            if work != MapWork::default() {
                return Ok(MapStep::Ran(work));
            }
            if let MapStage::Mapped = self.stage {
                return Ok(MapStep::Mapped(MapEnded(())));
            }
        }
    }

    /// One stage's unit, or its move to the next stage; answers the stage
    /// that follows. An `Err` leaves the map `Refused`.
    fn run(
        &mut self,
        stage: MapStage<F>,
        tier: &TierNames,
        work: &mut MapWork,
    ) -> io::Result<MapStage<F>> {
        match stage {
            MapStage::Probe { at } => match tier.files.get(at) {
                Some(&id) => self.probe(id, at, work),
                None => Ok(MapStage::ListOpen),
            },
            MapStage::Handle { at, range, reason } => self.hold(tier, at, range, reason, work),
            MapStage::ListOpen => {
                work.file_ops += 1;
                Ok(match self.fs.open_listing(&self.cold_dir)? {
                    OpenedDir::Absent => MapStage::Mapped,
                    OpenedDir::Open(stream) => MapStage::Listing { walk: ListingWalk::new(stream) },
                })
            }
            MapStage::Listing { walk } => self.listing(tier, walk, work),
            MapStage::Mapped => Ok(MapStage::Mapped),
            MapStage::Refused => Err(io::Error::other("the tier map refused at an earlier unit")),
        }
    }

    /// The held-handle unit of named file `at` (ADR-0054 D1; ADR-0174
    /// D3, D5): one handle per named file in its creation mode, held
    /// by the boot pipeline — the settle read opens nothing, and the
    /// plane's cold-read table inherits them at the hand-over — and the
    /// file's catalog entry, at the range the file states.
    fn hold(
        &mut self,
        tier: &TierNames,
        at: usize,
        range: OwnRange,
        reason: SealReason,
        work: &mut MapWork,
    ) -> io::Result<MapStage<F>> {
        let id = file_at(tier, at)?;
        let path = self.cold_dir.join(tier_file_name(id));
        work.file_ops += 1;
        let handle = self.fs.open_tier(&path, self.flush_config.mode)?;
        self.catalog.push(TierFileMeta {
            id,
            base: range.base,
            data_len: range.data_len,
            reason,
            path,
        });
        self.handles.push((id, handle));
        Ok(MapStage::Probe { at: at + 1 })
    }

    /// A listing unit: the next name of the held batch handled, or the
    /// next batch read, or the listing's end.
    fn listing(
        &mut self,
        tier: &TierNames,
        mut walk: ListingWalk<F::DirStream>,
        work: &mut MapWork,
    ) -> io::Result<MapStage<F>> {
        match walk.step()? {
            ListingUnit::Name(name) => {
                work.ram_units += 1;
                self.list_name(tier, name, work)?;
            }
            ListingUnit::Batch => work.file_ops += 1,
            ListingUnit::End => return Ok(MapStage::Mapped),
        }
        Ok(MapStage::Listing { walk })
    }

    /// The probe unit of named file `at`, from two block reads: its
    /// header's cell and namespace, its footer, and its own range, which
    /// begins at or above the end of the file named before it (the
    /// section's ids ascend, and so do their files' addresses). A section
    /// hands over no range of its own (ADR-0247 D4.1).
    fn probe(&mut self, id: u32, at: usize, work: &mut MapWork) -> io::Result<MapStage<F>> {
        let path = self.cold_dir.join(tier_file_name(id));
        work.file_ops += 1;
        work.tier_reads += 2;
        let (header, footer) = probe_tier_file(&self.fs, &path).map_err(|err| {
            if err.kind() != io::ErrorKind::NotFound {
                return err;
            }
            invalid(format!("tier file {}: named by the unit and not there", path.display()))
        })?;
        let found = header.identity;
        if (found.cell, found.ns) != (self.flush_config.cell, self.flush_config.ns) {
            return Err(invalid(format!(
                "tier file {}: cell {:?} and namespace {:?} on disk, {:?} and {:?} named",
                path.display(),
                found.cell,
                found.ns,
                self.flush_config.cell,
                self.flush_config.ns
            )));
        }
        // A unit names only sealed files, and nothing is recovered unsealed
        // (ADR-0247 D4.1, D4.2): a named file with no valid footer is
        // served-data corruption, refused and never repaired. The planted
        // canary takes it as a file of no byte.
        let data_len = match footer {
            Some(footer) => footer.data_len,
            None if cfg!(inf_canary_recover_unsealed) => 0,
            None => {
                return Err(invalid(format!(
                    "tier file {}: named by the unit and not sealed (no valid footer): \
                     {DAMAGED_OR_EARLIER}",
                    path.display()
                )));
            }
        };
        let base = found.base.to_raw();
        let end = base.checked_add(data_len).filter(|end| LogicalAddr::from_raw(*end).is_some());
        let Some(end) = end.filter(|_| base >= self.named_end) else {
            return Err(invalid(format!(
                "tier file {}: its range {base} + {data_len} begins below {}, the end of the \
                 file named before it, or ends past the address space: {DAMAGED_OR_EARLIER}",
                path.display(),
                self.named_end
            )));
        };
        self.named_end = end;
        self.stats.files_sealed += 1;
        let reason = footer.map_or(SealReason::Recovered, |footer| footer.reason);
        Ok(MapStage::Handle { at, range: OwnRange { base: found.base, data_len }, reason })
    }

    /// One listed name handled (a RAM unit): an extent's id or a
    /// quarantined one collected (names only — ADR-0061 D6: liveness is the
    /// post-replay refcounts', so the tier-file rule never reaches an
    /// extent), and an unmanifested tier file — dead-life garbage —
    /// removed before any new flush references its address space (the S11
    /// recovery pre-flush rule with the manifest as the authority), through
    /// [`remove_listed`]: a name the stream returns again after its removal
    /// is `Gone`, that earlier removal, and only a `Removed` counts. A name
    /// that is not UTF-8 is foreign and kept, as its lossy form never
    /// parses (ADR-0202 D9); so is every other foreign name.
    fn list_name(&mut self, tier: &TierNames, name: &OsStr, work: &mut MapWork) -> io::Result<()> {
        let Some(name) = name.to_str() else { return Ok(()) };
        if let Some(extent_id) = parse_extent_file_name(name) {
            if self.made_by_a_dead_start(extent_id) {
                return self.remove_name(name, work);
            }
            self.extents_listed.push(extent_id.0);
            return Ok(());
        }
        if let Some(extent_id) = parse_quarantined_file_name(name) {
            // The planted canary leaves the set-aside form, which a new
            // extent of the same id would be mistaken for.
            let kept = cfg!(inf_canary_start_set_aside_stays);
            if self.made_by_a_dead_start(extent_id) && !kept {
                return self.remove_name(name, work);
            }
            self.extents_quarantined.push(extent_id.0);
            return Ok(());
        }
        let Some(id) = parse_tier_file_name(name) else { return Ok(()) };
        // The planted canary breaks ADR-0174 D4: a namespace recovered
        // through the empty section keeps its dead-life tier files.
        if cfg!(inf_canary_replay_no_section_gc) && tier.files.is_empty() {
            return Ok(());
        }
        if tier.names(id) { Ok(()) } else { self.remove_name(name, work) }
    }

    /// Whether an earlier start made `id` having read the checkpoint this one
    /// reads. While the manifest names that checkpoint nothing else names the
    /// file: a life that read it writes a later checkpoint, and no log record
    /// names a start's extent (ADR-0257 D3). An older checkpoint's extents
    /// may be this one's own.
    fn made_by_a_dead_start(&self, id: ExtentId) -> bool {
        if cfg!(inf_canary_start_dead_starts_stay) {
            // The planted canary removes none of them.
            return false;
        }
        if cfg!(inf_canary_start_listing_takes_older) {
            // The planted canary removes every start's.
            return LifeExtentId::of(id).is_none();
        }
        StartExtentIds::of(self.boot_ckpt_id).is_some_and(|ids| ids.made(id))
    }

    /// Removes a listed name nothing durable names.
    fn remove_name(&mut self, name: &str, work: &mut MapWork) -> io::Result<()> {
        work.file_ops += 1;
        #[allow(
            clippy::disallowed_methods,
            reason = "unlink: no receipt yet: the MANIFEST read may be in the cache alone, \
                      until the root's open"
        )]
        let removal = remove_listed(&self.fs, &self.cold_dir.join(name))?;
        // The planted canary counts a `Gone` as a removal of its own.
        if removal == Removal::Removed || cfg!(inf_canary_recover_map_gone_counted) {
            self.stats.files_removed += 1;
        }
        Ok(())
    }

    /// The build, the map's last unit (one RAM unit a catalog file, at
    /// least one): the table at the new life's origin, the live set seeded
    /// from the catalog and the boot pipeline over the held handles, with
    /// `next_id` one above the highest named id.
    ///
    /// # Errors
    /// `OutOfMemory` when the ring reservation fails.
    pub fn build(
        self,
        tier: &TierNames,
        _ended: MapEnded,
        issuer: &mut InstanceIssuer,
    ) -> io::Result<(RecoveredTier<F>, MapWork)> {
        let NsTierMap {
            fs,
            boot_ckpt_id,
            flush_config,
            space,
            demote,
            initial_keys,
            hasher,
            census,
            catalog,
            handles,
            extents_listed,
            extents_quarantined,
            stats,
            named_end,
            ..
        } = self;
        let work = MapWork { ram_units: (catalog.len() as u64).max(1), ..MapWork::default() };
        let next_id = tier.files.iter().map(|id| id + 1).max().unwrap_or(0);
        let mut table = TieredTable::new(
            AddressSpaceConfig {
                // The origin is the named ends' greatest, 0 with none
                // (ADR-0247 D4.4): a section hands over no watermark.
                life_origin: LogicalAddr::from_raw(named_end).expect("the probe checked 48 bits"),
                ..space
            },
            demote,
            initial_keys,
            hasher,
            &census,
            issuer,
        )
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::OutOfMemory, "tier ring reservation failed")
        })?;
        // Live-set seeding (M4-S14, ADR-0058 D4): counts start at zero and
        // reconstruct through `replay_ref`/`replay_displace` as the checkpoint
        // and tail replay run; byte counters restore when the `.ick` 0x04
        // section arrives ([`apply_live_set_section`]).
        table.seed_recovered_files(&catalog, boot_ckpt_id);
        let flush = TierFlush::with_catalog(fs, flush_config, next_id, catalog, &census);
        let replay = TierReplay::new(BootFlush::new(flush, handles), &table, boot_ckpt_id);
        let recovered = RecoveredTier { table, replay, extents_listed, extents_quarantined, stats };
        Ok((recovered, work))
    }
}

/// Manifested file `at` of `tier`: a bounds check of the map's cursor.
fn file_at(tier: &TierNames, at: usize) -> io::Result<u32> {
    tier.files.get(at).copied().ok_or_else(|| {
        invalid(format!("ns {}: the tier map's file {at} is past its section", tier.ns.0))
    })
}

/// Recovers one tiered namespace from its manifest section, whole: its
/// [`NsTierMap`] stepped to its end, then built (the store tier, the crash
/// matrix and the simulator; the server's recovery driver steps the same
/// map under its budget).
///
/// # Errors
/// As [`NsTierMap::step`] and [`NsTierMap::build`].
// the recovery entry's seven inputs, the key hasher (ADR-0232), the cell's
// cap census, which the recovered pipeline's holders register on, and the
// cell's issuer, for the recovered table's stamp (ADR-0213 D1)
#[allow(clippy::too_many_arguments)]
pub fn recover_tiered_ns<F: SegmentFs>(
    fs: F,
    tier: &TierNames,
    boot_ckpt_id: u64,
    flush_config: TierFlushConfig,
    space: AddressSpaceConfig,
    demote: DemotionConfig,
    initial_keys: usize,
    hasher: KeyHasher,
    census: &Rc<CapCensus>,
    issuer: &mut InstanceIssuer,
) -> io::Result<RecoveredTier<F>> {
    let mut map = NsTierMap::new(
        fs,
        tier,
        boot_ckpt_id,
        flush_config,
        space,
        demote,
        initial_keys,
        hasher,
        census,
    );
    // Bound: one unit a call, over the section's files and
    // the directory's names.
    loop {
        match map.step(tier)? {
            MapStep::Ran(_) => {}
            MapStep::Mapped(ended) => {
                return map.build(tier, ended, issuer).map(|(recovered, _)| recovered);
            }
        }
    }
}

/// Applies at most `max` entries of one validated `.ick` address-reference
/// section view, from its first (ADR-0057 D6 step 3), and answers how many.
/// Each ref lies below the table's origin, the named files' greatest end
/// (ADR-0247 D4.4): one at or above it names no file of the unit, so the
/// checkpoint and the manifest are not one recovery unit (fail-stop). The
/// section's walk watermark is no bound: after a trailing gap or a retired
/// top file it is above the origin. At the section's entry (`first_index`
/// 0) a section is refused for a namespace whose table already holds a
/// record of this life (ADR-0174 R2: within a namespace every ref section
/// precedes every image section, so a ref can never name a key a replayed
/// record of this life already settled against); a resumed view skips
/// that: refs append nothing, and between two recovery steps nothing else
/// changes the table. Each entry applies idempotently.
///
/// # Errors
/// `InvalidData` on a ref at or above the origin and on the section order;
/// the entries ahead of a refused ref are applied, and the boot refuses.
pub fn apply_ref_entries(
    table: &mut TieredTable,
    section: &IckRefSection<'_>,
    max: usize,
) -> io::Result<usize> {
    apply_refs(table, section.ns, section.first_index, section.iter().take(max))
}

/// [`apply_ref_entries`] run to completion over a whole section.
///
/// # Errors
/// As [`apply_ref_entries`].
pub fn apply_ref_section(table: &mut TieredTable, section: &IckRefSection<'_>) -> io::Result<()> {
    apply_ref_entries(table, section, usize::MAX).map(|_| ())
}

/// [`apply_ref_entries`] over the section's facts: the order check at the
/// section's entry, then each ref.
fn apply_refs(
    table: &mut TieredTable,
    ns: u32,
    first_index: u32,
    refs: impl Iterator<Item = (u64, u64)>,
) -> io::Result<usize> {
    if first_index == 0 {
        check_ref_section(table, ns)?;
    }
    replay_refs(table, ns, refs)
}

/// A ref section's order check (ADR-0174 R2).
fn check_ref_section(table: &TieredTable, ns: u32) -> io::Result<()> {
    let (origin, tail) = (table.space().life_origin(), table.space().tail());
    if tail > origin {
        return Err(invalid(format!(
            "ick ref section (ns {ns}) after an image of its namespace: the table holds {} bytes \
             of this life above its origin {} (ADR-0174 R2)",
            tail.offset_from(origin),
            origin.to_raw()
        )));
    }
    Ok(())
}

/// Replays each ref, each below the origin (ADR-0247 D4.4) and in a named
/// file: a gap's address, served, would be a key whose read fails once the
/// next commit had let its log go. Answers how many.
fn replay_refs(
    table: &mut TieredTable,
    ns: u32,
    refs: impl Iterator<Item = (u64, u64)>,
) -> io::Result<usize> {
    let origin = table.space().life_origin().to_raw();
    let mut applied = 0usize;
    for (hash, addr) in refs {
        applied += 1;
        if addr >= origin {
            // The planted canary passes over the ref: the key it names is
            // gone, and the boot says nothing.
            if cfg!(inf_canary_ref_past_origin) {
                continue;
            }
            return Err(invalid(format!(
                "ick ref (ns {ns}) at address {addr}, at or above the origin {origin}: it names \
                 no file of the unit (ADR-0247 D4.4)"
            )));
        }
        let at = LogicalAddr::from_raw(addr).expect("reader checked 48 bits");
        if !table.replay_ref(hash, at) {
            return Err(invalid(format!(
                "ick ref (ns {ns}) at address {addr}, below the origin {origin} and in no file \
                 of the unit"
            )));
        }
    }
    Ok(applied)
}

/// Applies at most `max` entries of one validated `.ick` live-set section
/// view, from its first (M4-S14, ADR-0058 D4/D5), and answers how many:
/// every entry restores under the D5 clamp rules — a length mismatch or an
/// unmanifested file id restores nothing, so the byte counters can only
/// ever under-count dead. Infallible by construction; the decoder already
/// audited shape, flags, and `dead ≤ len`.
pub fn apply_live_set_entries(
    table: &mut TieredTable,
    section: &IckLiveSetSection<'_>,
    max: usize,
) -> usize {
    let mut applied = 0usize;
    for entry in section.iter().take(max) {
        table.restore_live_entry(&entry);
        applied += 1;
    }
    applied
}

/// [`apply_live_set_entries`] run to completion over a whole section.
pub fn apply_live_set_section(table: &mut TieredTable, section: &IckLiveSetSection<'_>) {
    apply_live_set_entries(table, section, usize::MAX);
}

/// Applies at most `max` entries of one validated `.ick` blob-reference
/// section view, from its first (M4-S17, ADR-0061 D6), and answers how
/// many: each restores a reference-map cold entry, so the replayed tail's
/// displacements decrement the right extent, and advances the
/// allocate-once id cursor past its id. Pairs with the ref section (the
/// slots) — this section is bookkeeping, not index content. Infallible by
/// construction; the decoder already audited shape, order, and lengths.
pub fn apply_blob_ref_entries(
    table: &mut TieredTable,
    section: &IckBlobRefSection<'_>,
    max: usize,
) -> usize {
    let mut applied = 0usize;
    for entry in section.iter().take(max) {
        table.restore_extent_entry(entry.addr, entry.extent_id, entry.len);
        applied += 1;
    }
    applied
}

/// [`apply_blob_ref_entries`] run to completion over a whole section.
pub fn apply_blob_ref_section(table: &mut TieredTable, section: &IckBlobRefSection<'_>) {
    apply_blob_ref_entries(table, section, usize::MAX);
}

/// What a named file no unit of this build can name may be. An open reads no
/// more of the directory than the unit, which does not say who wrote it.
const DAMAGED_OR_EARLIER: &str = "damage, or the data directory of an earlier build, which \
                                  that build still opens (docs/deployment.md, Upgrading a node \
                                  that keeps tiered namespaces)";

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: a whole listing of a fixture directory")]
mod tests {
    use inf_foundation::KeyHasher;

    use inf_log::{TierFileRange, TierNsManifest};

    use super::*;

    /// A recovered table at origin 1 MiB with one manifested file below
    /// it (a ref must name a file's range).
    fn table() -> TieredTable {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let demote = DemotionConfig::for_budget(1 << 20, 4 << 10);
        let mut table = TieredTable::new(
            AddressSpaceConfig {
                reserve_bytes: demote.ring_reserve_bytes().expect("valid budget"),
                page_bytes: 4 << 10,
                life_origin: LogicalAddr::from_raw(1 << 20).expect("48-bit"),
            },
            demote,
            64,
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .expect("ring");
        table.seed_recovered_files(
            &[TierFileMeta {
                id: 0,
                base: LogicalAddr::ZERO,
                data_len: 1 << 20,
                reason: SealReason::Capacity,
                path: std::path::Path::new("shard-0/cold/tier-000000.itier").to_path_buf(),
            }],
            1,
        );
        table
    }

    /// The chunked id list (ADR-0174 A1): a push past a full chunk starts
    /// the next, an index names one id in list order across the chunk
    /// edge, a run ends at its chunk's end and is empty past the list, and
    /// the list reads back whole.
    #[test]
    fn an_id_list_reads_back_by_index_across_its_chunks() {
        let n = 2 * ID_CHUNK_IDS + 3;
        let list: IdChunks = (0..n as u64).map(|i| i * 7).collect();
        assert_eq!(list.len(), n);
        assert_eq!(list.to_vec(), (0..n as u64).map(|i| i * 7).collect::<Vec<_>>());
        assert_eq!(list.run_from(0).len(), ID_CHUNK_IDS, "a run ends at its chunk's end");
        assert_eq!(list.run_from(ID_CHUNK_IDS - 1), &[(ID_CHUNK_IDS as u64 - 1) * 7]);
        assert_eq!(list.run_from(ID_CHUNK_IDS)[0], ID_CHUNK_IDS as u64 * 7, "the next chunk");
        assert_eq!(list.run_from(n - 1), &[(n as u64 - 1) * 7], "the last id");
        assert!(list.run_from(n).is_empty() && list.run_from(usize::MAX).is_empty());
        let from: Vec<u64> = list.iter_from(ID_CHUNK_IDS - 2).take(4).collect();
        let want: Vec<u64> =
            (ID_CHUNK_IDS as u64 - 2..ID_CHUNK_IDS as u64 + 2).map(|i| i * 7).collect();
        assert_eq!(from, want, "a walk from an index crosses the chunk edge");
        assert!(list.contains(&(7 * 7)) && !list.contains(&1));
        assert!(IdChunks::new().is_empty() && IdChunks::new().run_from(0).is_empty());
    }

    /// The first chunk doubles from its seed to a whole chunk and never
    /// past it; every later chunk is made whole. A list of one id holds 64
    /// bytes, not a chunk.
    #[test]
    fn an_id_lists_first_chunk_doubles_to_a_whole_one() {
        let mut list = IdChunks::new();
        list.push(1);
        assert_eq!(list.chunks[0].capacity(), FIRST_CHUNK_IDS, "one id holds the seed");
        let mut capacities = vec![FIRST_CHUNK_IDS];
        for id in 2..=ID_CHUNK_IDS as u64 + 1 {
            list.push(id);
            let first = list.chunks[0].capacity();
            if capacities.last() != Some(&first) {
                assert_eq!(first, 2 * capacities.last().expect("the seed"), "a doubling");
                capacities.push(first);
            }
        }
        assert_eq!(capacities.last(), Some(&ID_CHUNK_IDS), "the first chunk ends whole");
        assert_eq!(list.chunks[1].capacity(), ID_CHUNK_IDS, "a later chunk is made whole");
        assert_eq!(list.to_vec(), (1..=ID_CHUNK_IDS as u64 + 1).collect::<Vec<_>>());
    }

    /// A namespace's cold directory on `fs`: two sealed manifested files,
    /// an unsealed one of three frames, a dead life's file, two extent
    /// names, a quarantine twin and a foreign name; its section.
    fn mapped_unit(fs: &inf_log::fs::mem::MemFs) -> TierNsManifest {
        unit_sealed_below(fs, 3)
    }

    /// Three tier files of one, two and three frames and a directory of
    /// other names, with a unit that names the three: files `0..sealed`
    /// are sealed, the rest left with no footer.
    fn unit_sealed_below(fs: &inf_log::fs::mem::MemFs, sealed: u32) -> TierNsManifest {
        use inf_log::tier::TierWriter;
        let shard = std::path::Path::new("shard-0/ns-17");
        let data = inf_log::tier::TIER_FRAME_DATA as u64;
        let mut files = Vec::new();
        let mut base = 0u64;
        for (id, frames) in [(0u32, 1u64), (1, 2), (2, 3)] {
            let at = LogicalAddr::from_raw(base).expect("48 bits");
            let mode = inf_log::TierIoMode::Buffered;
            let mut writer =
                TierWriter::create(fs, shard, id, 0, inf_log::NsId(17), at, mode).expect("create");
            writer.append(at, &vec![id as u8; (frames * data) as usize]).expect("append");
            writer.sync().expect("sync");
            if id < sealed {
                writer.seal(SealReason::Capacity).expect("seal");
            }
            files.push(TierFileRange { id, base, durable_len: frames * data });
            base += frames * data;
        }
        let cold = shard.join("cold");
        for name in [
            "tier-000003.itier",
            "blob-000007.iblob",
            "blob-000002.iblob",
            "blob-000009.iblob.quarantine",
            "notes.txt",
        ] {
            fs.create_meta(&cold.join(name)).expect("a name");
        }
        TierNsManifest { ns: 17, flushed: base, files }
    }

    fn map_of(
        fs: &inf_log::fs::mem::MemFs,
        tier: &TierNames,
    ) -> NsTierMap<inf_log::fs::mem::MemFs> {
        map_at(fs, tier, 1)
    }

    /// The map of a start that reads checkpoint `ckpt_id`.
    fn map_at(
        fs: &inf_log::fs::mem::MemFs,
        tier: &TierNames,
        ckpt_id: u64,
    ) -> NsTierMap<inf_log::fs::mem::MemFs> {
        let demote = DemotionConfig::for_budget(1 << 20, 4 << 10);
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        NsTierMap::new(
            fs.clone(),
            tier,
            ckpt_id,
            TierFlushConfig {
                shard_dir: std::path::PathBuf::from("shard-0/ns-17"),
                cell: 0,
                ns: inf_log::NsId(17),
                mode: inf_log::TierIoMode::Buffered,
                file_capacity: 1 << 20,
                slice_bytes: 4 << 10,
                record_len_max: 16 << 20,
            },
            AddressSpaceConfig {
                reserve_bytes: demote.ring_reserve_bytes().expect("valid budget"),
                page_bytes: 4 << 10,
                life_origin: LogicalAddr::ZERO,
            },
            demote,
            64,
            KeyHasher::default(),
            &census,
        )
    }

    /// The tier map a unit a step (ADR-0174 A1): each step one unit — at
    /// most an open and two block reads, or one listed name with its
    /// removal — it builds what the
    /// whole map builds: the catalog, the boot facts, the extent ids, and
    /// the directory left.
    #[test]
    fn a_tier_map_stepped_a_unit_at_a_time_builds_what_the_whole_map_builds() {
        let whole_fs = inf_log::fs::mem::MemFs::new();
        let tier = TierNames::from(&mapped_unit(&whole_fs));
        let mut whole = map_of(&whole_fs, &tier);
        let whole_ended = loop {
            match whole.step(&tier).expect("a unit") {
                MapStep::Ran(_) => {}
                MapStep::Mapped(ended) => break ended,
            }
        };
        let (whole, _) =
            whole.build(&tier, whole_ended, &mut InstanceIssuer::new()).expect("the whole build");
        let fs = inf_log::fs::mem::MemFs::new();
        let tier = TierNames::from(&mapped_unit(&fs));
        let mut map = map_of(&fs, &tier);
        let mut units = 0;
        let ended = loop {
            match map.step(&tier).expect("a unit") {
                MapStep::Ran(work) => {
                    units += 1;
                    let ops = work.file_ops + work.tier_reads + work.barriers + work.ram_units;
                    assert!(work.tier_reads <= 2 && work.file_ops <= 2 && ops <= 3, "{work:?}");
                }
                MapStep::Mapped(ended) => break ended,
            }
        };
        let (stepped, build) =
            map.build(&tier, ended, &mut InstanceIssuer::new()).expect("the stepped build");
        // 3 probes, 3 handles, the listing's open and one batch, and its 8
        // names.
        assert_eq!(units, 3 + 3 + 2 + 8, "one unit a step");
        assert_eq!(build.ram_units, 3, "the build: a RAM unit a catalog file");
        assert_eq!(stepped.stats, whole.stats);
        assert_eq!(stepped.stats.files_removed, 1, "the dead life's file");
        assert_eq!(stepped.stats.files_sealed, 3);
        assert_eq!(stepped.replay.sealed(), whole.replay.sealed(), "the catalog");
        assert_eq!(stepped.extents_listed, whole.extents_listed);
        assert_eq!(stepped.extents_quarantined, whole.extents_quarantined);
        let left = |fs: &inf_log::fs::mem::MemFs| {
            ["tier-000000.itier", "tier-000001.itier", "tier-000002.itier", "tier-000003.itier"]
                .map(|name| fs.contents(&std::path::Path::new("shard-0/ns-17/cold").join(name)))
        };
        assert_eq!(left(&fs), left(&whole_fs), "the directory left, byte for byte");
    }

    /// The listing removes the extents of dead starts of the checkpoint it
    /// reads, set aside or not, and no other: an older checkpoint's may be
    /// this one's own, a life's may be the log's (ADR-0257 D3).
    #[test]
    fn the_listing_removes_the_extents_of_dead_starts_of_its_checkpoint() {
        let fs = inf_log::fs::mem::MemFs::new();
        let tier = TierNames::from(&mapped_unit(&fs));
        let cold = std::path::Path::new("shard-0/ns-17/cold");
        use inf_log::blob::{extent_file_name, quarantined_file_name};
        let id = |ckpt, count| StartExtentIds::of(ckpt).expect("31 bits").id(count);
        for name in [
            extent_file_name(id(1, 1)),
            extent_file_name(id(1, u32::MAX)),
            quarantined_file_name(id(1, 2)),
            extent_file_name(id(0, 1)),
            quarantined_file_name(id(0, 2)),
            extent_file_name(id(2, 1)),
        ] {
            fs.create_meta(&cold.join(name)).expect("a name");
        }
        // A start that read `ckpt_id`: what it built and its file operations.
        let start = |ckpt_id| {
            let (mut map, mut file_ops) = (map_at(&fs, &tier, ckpt_id), 0);
            let ended = loop {
                match map.step(&tier).expect("a unit") {
                    MapStep::Ran(work) => {
                        assert!(work.file_ops <= 2, "{work:?}");
                        file_ops += work.file_ops;
                    }
                    MapStep::Mapped(ended) => break ended,
                }
            };
            let (built, _) = map.build(&tier, ended, &mut InstanceIssuer::new()).expect("builds");
            assert_eq!(built.replay.start_extents().ids(), StartExtentIds::of(ckpt_id));
            (built, file_ops)
        };
        let (built, file_ops) = start(1);
        assert_eq!(built.stats.files_removed, 1 + 3, "a tier file and three extents");
        let sorted = |ids: &IdChunks| {
            let mut ids = ids.to_vec();
            ids.sort_unstable();
            ids
        };
        let listed = sorted(&built.extents_listed);
        assert_eq!(listed[listed.len() - 2..], [id(0, 1).0, id(2, 1).0]);
        assert!(sorted(&built.extents_quarantined).contains(&id(0, 2).0));
        let left = inf_log::blob::list_extent_ids(&fs, std::path::Path::new("shard-0/ns-17"));
        assert!(!left.expect("lists").contains(&id(1, 1)), "gone from the disk");
        let (again, fewer) = start(1);
        assert_eq!((again.stats.files_removed, file_ops - fewer), (0, 4), "an unlink a file");
        // The start after the next checkpoint: its own dead start's alone.
        let (next, _) = start(2);
        assert_eq!(next.stats.files_removed, 1);
        assert!(sorted(&next.extents_listed).ends_with(&[id(0, 1).0]));

        // A directory that holds one name, met by one start and the next.
        let fs = inf_log::fs::mem::MemFs::new();
        fs.create_dir_all(cold).expect("cold");
        fs.create_meta(&cold.join(extent_file_name(id(5, 1)))).expect("a name");
        let tier = TierNames::none(inf_log::NsId(17));
        for (ckpt_id, removed) in [(4, 0), (5, 1)] {
            let mut map = map_at(&fs, &tier, ckpt_id);
            let ended = loop {
                if let MapStep::Mapped(ended) = map.step(&tier).expect("a unit") {
                    break ended;
                }
            };
            let (built, _) = map.build(&tier, ended, &mut InstanceIssuer::new()).expect("builds");
            assert_eq!(built.stats.files_removed, removed, "read {ckpt_id}");
        }
    }

    /// ADR-0202 D3: under the simulated disk's repeat mode a listing
    /// returns a dead-life tier file the map removed after its batch; the
    /// map takes it as that file's earlier removal, removes every dead-life
    /// file and counts each once. Red where a repeated name refuses.
    #[test]
    fn a_repeated_dead_life_name_is_its_earlier_removal() {
        use inf_log::fs::sim::{SimDisk, SimDiskConfig};
        let disk = SimDisk::with_config(SimDiskConfig {
            listing_repeats_removed: true,
            ..SimDiskConfig::default()
        });
        let shard = std::path::PathBuf::from("shard-0/ns-17");
        let cold = shard.join("cold");
        disk.create_dir_all(&cold).expect("cold");
        for id in 0..600 {
            disk.create_meta(&cold.join(tier_file_name(id))).expect("a dead-life file");
        }
        let empty = TierNames::none(inf_log::NsId(17));
        let demote = DemotionConfig::for_budget(1 << 20, 4 << 10);
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let recovered = recover_tiered_ns(
            disk.clone(),
            &empty,
            0,
            TierFlushConfig {
                shard_dir: shard,
                cell: 0,
                ns: inf_log::NsId(17),
                mode: inf_log::TierIoMode::Buffered,
                file_capacity: 1 << 20,
                slice_bytes: 4 << 10,
                record_len_max: 16 << 20,
            },
            AddressSpaceConfig {
                reserve_bytes: demote.ring_reserve_bytes().expect("valid budget"),
                page_bytes: 4 << 10,
                life_origin: LogicalAddr::ZERO,
            },
            demote,
            64,
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .expect("a repeated name is its earlier removal");
        assert!(disk.listing_repeats_served() > 0, "VACUOUS: no name was repeated");
        assert_eq!(recovered.stats.files_removed, 600, "each removal counted once");
        assert!(disk.list_dir(&cold).expect("cold").is_empty(), "every dead-life file gone");
    }

    /// ADR-0174 R2, the reader half: a ref section for a namespace
    /// whose table already holds a record of this life is a typed boot
    /// refusal naming the namespace; the reverse order applies. Red
    /// before the law: the refs applied beside the image.
    #[test]
    fn a_ref_section_after_an_image_of_its_namespace_refuses_the_boot() {
        let hash = KeyHasher::default().hash(b"k");
        let refs = [(hash, 4096u64)];
        let mut t = table();
        apply_refs(&mut t, 41, 0, refs.iter().copied()).expect("refs first");
        t.replay_upsert(&[], b"k", b"v", hash).expect("fits");
        assert_eq!(t.len(), 2, "two slots: the ref and this life's record (no rebuild yet)");
        let err = apply_refs(&mut t, 41, 0, refs.iter().copied())
            .expect_err("a ref section after an image of its namespace");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let text = err.to_string();
        assert!(text.contains("ns 41") && text.contains("ADR-0174 R2"), "{text}");
        let mut fresh = table();
        fresh.replay_upsert(&[], b"k", b"v", hash).expect("fits");
        let err = apply_refs(&mut fresh, 41, 0, refs.iter().copied())
            .expect_err("the first ref section after an image refuses too");
        assert!(err.to_string().contains("ADR-0174 R2"));
        assert!(!fresh.contains_pair(hash, LogicalAddr::from_raw(4096).expect("48-bit")));
    }

    /// The section's place reaches the order check as the reader gave it
    /// (ADR-0174 R2): a walk parked inside a ref section resumes over a table
    /// that holds a record, and the same section entered over one refuses.
    #[test]
    fn a_resumed_ref_section_is_not_checked_as_an_entered_one() {
        use inf_log::ckpt::{
            IckReader, IckReaderConfig, IckSectionEntry, IckStep, IckWalk, SectionFlow,
        };
        use inf_log::fs::mem::MemFs;
        use inf_log::{
            CkptConfig, IckBlobRefSection, IckIdxSidecarStep, IckRefSection, RecordView,
        };

        /// Applies one ref a step; after the first, its table takes a record.
        struct OneRefAStep {
            table: TieredTable,
            entered_at: Vec<u32>,
        }

        impl IckWalk<io::Error> for OneRefAStep {
            fn hybrid(&self) -> bool {
                true
            }

            fn enter(&mut self, _: IckSectionEntry) {}

            fn record(&mut self, _: RecordView<'_>, _: u32) -> io::Result<SectionFlow> {
                panic!("the image holds refs alone")
            }

            fn refs(&mut self, section: IckRefSection<'_>) -> io::Result<usize> {
                self.entered_at.push(section.first_index);
                let applied = apply_ref_entries(&mut self.table, &section, 1)?;
                if self.entered_at.len() == 1 {
                    let hash = KeyHasher::default().hash(b"image");
                    self.table.replay_upsert(&[], b"image", b"v", hash).expect("fits");
                }
                Ok(applied)
            }

            fn live_set(&mut self, _: IckLiveSetSection<'_>) -> io::Result<usize> {
                panic!("the image holds refs alone")
            }

            fn blob_refs(&mut self, _: IckBlobRefSection<'_>) -> io::Result<usize> {
                panic!("the image holds refs alone")
            }

            fn idx_sidecar(&mut self, _: IckIdxSidecarStep<'_>) -> io::Result<()> {
                panic!("the image holds refs alone")
            }
        }

        let fs = MemFs::new();
        let shard = std::path::Path::new("shard-0");
        fs.create_dir_all(shard).expect("shard dir");
        let cfg = CkptConfig::default();
        let at = inf_log::Lsn::new(inf_log::SegmentId(1), 64);
        let mut writer =
            inf_log::SyncIckWriter::create_v2(fs.clone(), shard, &cfg, 0, 1, at, &[41])
                .expect("create ick");
        for at in 1..=3u64 {
            writer.append_ref(41, 1 << 20, at, at * 4096).expect("ref");
        }
        writer.finish().expect("finish ick");
        let path = shard.join(inf_log::ckpt::ick_file_name(1));
        let walked = |walk: &mut OneRefAStep| {
            let mut reader = IckReader::open(&fs, &path, IckReaderConfig::default()).expect("open");
            loop {
                match reader.next_step_walk(walk) {
                    Ok(IckStep::Done(_)) => return Ok(()),
                    Ok(_) => {}
                    Err(refused) => return Err(format!("{refused:?}")),
                }
            }
        };

        let mut parked = OneRefAStep { table: table(), entered_at: Vec::new() };
        walked(&mut parked).expect("NO RESUME: a view inside its section was read as its entry");
        assert_eq!(parked.entered_at, [0, 1, 2], "engagement: the walk parked at each ref");
        for at in 1..=3u64 {
            let cold = LogicalAddr::from_raw(at * 4096).expect("48-bit");
            assert!(parked.table.contains_pair(at, cold), "ref {at}");
        }

        let mut late = OneRefAStep { table: table(), entered_at: Vec::new() };
        let hash = KeyHasher::default().hash(b"k");
        late.table.replay_upsert(&[], b"k", b"v", hash).expect("fits");
        let refused = walked(&mut late)
            .expect_err("NO REFUSAL: a section entered after an image was read as resumed");
        assert!(refused.contains("ADR-0174 R2"), "{refused}");
    }

    /// The map of the files `tier` names, run whole and built.
    fn built(
        fs: &inf_log::fs::mem::MemFs,
        tier: &TierNsManifest,
    ) -> io::Result<RecoveredTier<inf_log::fs::mem::MemFs>> {
        let names = TierNames::from(tier);
        let mut map = map_of(fs, &names);
        loop {
            if let MapStep::Mapped(ended) = map.step(&names)? {
                return map.build(&names, ended, &mut InstanceIssuer::new()).map(|(tier, _)| tier);
            }
        }
    }

    /// The origin is the greatest named end (ADR-0247 D4.4): a unit whose
    /// `flushed` lies above its last file's end recovers at that end, and
    /// one whose section lies about a file's base and length recovers the
    /// range the file states. Red before the rule: the life began at
    /// `flushed`, and the catalog held the section's lengths.
    #[test]
    fn a_unit_whose_flushed_lies_above_its_last_files_end_recovers_at_the_end() {
        let data = inf_log::tier::TIER_FRAME_DATA as u64;
        let fs = inf_log::fs::mem::MemFs::new();
        let mut tier = mapped_unit(&fs);
        let end = 6 * data;
        assert_eq!(tier.files.last().map(TierFileRange::end), Some(end), "engagement");
        tier.flushed = end + 3 * data;
        // What the section states of a file is not read: the ids alone are.
        tier.files[1].durable_len = 1;
        tier.files[2].base += 7;
        let recovered = built(&fs, &tier).expect("the unit opens");
        assert_eq!(recovered.table.space().life_origin().to_raw(), end, "the origin");
        let catalog: Vec<(u32, u64, u64)> =
            recovered.replay.sealed().iter().map(|m| (m.id, m.base.to_raw(), m.data_len)).collect();
        assert_eq!(catalog, [(0, 0, data), (1, data, 2 * data), (2, 3 * data, 3 * data)]);
        let empty = TierNsManifest { ns: 17, flushed: end, files: Vec::new() };
        let none = built(&inf_log::fs::mem::MemFs::new(), &empty).expect("an empty unit opens");
        assert_eq!(none.table.space().life_origin().to_raw(), 0, "no named file: origin 0");
    }

    /// A unit that names an unsealed file refuses the open, typed, and the
    /// open repairs nothing (ADR-0247 D4.1, D4.2): a data directory an
    /// earlier build left, whose unit names its active file by a prefix, is
    /// such a unit. No tier byte is written and no file removed. Red before
    /// the rule: the file was truncated and sealed `Recovered`.
    #[test]
    fn a_unit_that_names_an_unsealed_file_refuses_the_open_and_repairs_nothing() {
        let fs = inf_log::fs::mem::MemFs::new();
        let tier = unit_sealed_below(&fs, 2);
        let cold = std::path::Path::new("shard-0/ns-17/cold");
        let names = ["tier-000002.itier", "tier-000003.itier"];
        let before = names.map(|name| fs.contents(&cold.join(name)));
        let err =
            built(&fs, &tier).err().expect("NO REFUSAL: an unsealed named file was recovered");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let text = err.to_string();
        assert!(text.contains("tier-000002.itier") && text.contains("not sealed"), "{text}");
        assert!(text.contains("earlier build") && text.contains("docs/deployment.md"), "{text}");
        assert_eq!(names.map(|name| fs.contents(&cold.join(name))), before, "nothing repaired");
    }

    /// A named file that is not there refuses the open as damage to the unit
    /// (ADR-0247 D4.1), in a line that names it, and no other file is
    /// touched.
    #[test]
    fn a_named_file_that_is_not_there_refuses_the_open_by_its_name() {
        let fs = inf_log::fs::mem::MemFs::new();
        let mut tier = mapped_unit(&fs);
        let last = *tier.files.last().expect("three files");
        tier.files.push(TierFileRange { id: 9, base: last.end(), durable_len: 1 });
        let err = built(&fs, &tier).err().expect("NO REFUSAL: a unit without its file opened");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert!(err.to_string().contains("tier-000009.itier"), "{err}");
        let unnamed = std::path::Path::new("shard-0/ns-17/cold/tier-000003.itier");
        assert!(fs.contents(unnamed).is_some(), "a refused open removed a file");
    }

    /// A named file that is there and cannot be read keeps its own error: the
    /// open does not say that it is missing.
    #[test]
    fn a_named_file_that_cannot_be_read_is_not_called_missing() {
        let fs = inf_log::fs::mem::MemFs::new();
        let tier = mapped_unit(&fs);
        fs.set_read_cap(Some(0));
        let text = built(&fs, &tier).err().expect("an unread header opened").to_string();
        assert!(!text.contains("not there"), "{text}");
    }

    /// A named file whose header names another cell or namespace refuses the
    /// open: its bytes are not this namespace's.
    #[test]
    fn a_named_file_of_another_cell_or_namespace_refuses_the_open() {
        use inf_log::tier::TierWriter;
        let data = inf_log::tier::TIER_FRAME_DATA as u64;
        for (cell, ns, refused) in [(0, 17, false), (1, 17, true), (0, 18, true)] {
            let fs = inf_log::fs::mem::MemFs::new();
            let shard = std::path::Path::new("shard-0/ns-17");
            let (at, mode) = (LogicalAddr::ZERO, inf_log::TierIoMode::Buffered);
            let mut writer = TierWriter::create(&fs, shard, 0, cell, inf_log::NsId(ns), at, mode)
                .expect("create");
            writer.append(at, &vec![7; data as usize]).expect("append");
            writer.seal(SealReason::Capacity).expect("seal");
            let files = vec![TierFileRange { id: 0, base: 0, durable_len: data }];
            let err = built(&fs, &TierNsManifest { ns: 17, flushed: data, files }).err();
            assert_eq!(err.is_some(), refused, "cell {cell}, namespace {ns}: {err:?}");
            assert!(err.is_none_or(|e| e.to_string().contains("on disk")), "refused by the header");
        }
    }

    /// A named file whose own range begins below the end of the file named
    /// before it refuses the open (ADR-0247 I6): no address is filed in two
    /// named files. An earlier build's unit can hold one: a file sealed
    /// past the prefix its unit named, beside the next life's first file.
    #[test]
    fn a_named_file_that_overlaps_the_one_before_it_refuses_the_open() {
        use inf_log::tier::TierWriter;
        let data = inf_log::tier::TIER_FRAME_DATA as u64;
        let fs = inf_log::fs::mem::MemFs::new();
        let shard = std::path::Path::new("shard-0/ns-17");
        let mode = inf_log::TierIoMode::Buffered;
        for (id, base, frames) in [(0u32, 0u64, 2u64), (1, data, 1)] {
            let at = LogicalAddr::from_raw(base).expect("48 bits");
            let mut writer =
                TierWriter::create(&fs, shard, id, 0, inf_log::NsId(17), at, mode).expect("create");
            writer.append(at, &vec![id as u8; (frames * data) as usize]).expect("append");
            writer.seal(SealReason::Capacity).expect("seal");
        }
        let files = vec![
            TierFileRange { id: 0, base: 0, durable_len: data },
            TierFileRange { id: 1, base: data, durable_len: data },
        ];
        let tier = TierNsManifest { ns: 17, flushed: 2 * data, files };
        let err = built(&fs, &tier).err().expect("an overlap refuses");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let text = err.to_string();
        assert!(text.contains("tier-000001.itier") && text.contains("earlier build"), "{text}");
    }

    /// Each ref lies below the origin (ADR-0247 D4.4): one at or above it
    /// names no file of the unit and refuses the boot, whatever watermark
    /// its section states. Red before the rule: the section's watermark was
    /// held against the unit's `flushed`, and the ref replayed.
    #[test]
    fn a_ref_at_or_above_the_origin_refuses_the_boot() {
        let data = inf_log::tier::TIER_FRAME_DATA as u64;
        let fs = inf_log::fs::mem::MemFs::new();
        let mut tier = mapped_unit(&fs);
        tier.flushed += 3 * data;
        let mut recovered = built(&fs, &tier).expect("the unit opens");
        let origin = recovered.table.space().life_origin().to_raw();
        let hash = KeyHasher::default().hash(b"k");
        apply_refs(&mut recovered.table, 17, 0, [(hash, origin - 64)].into_iter())
            .expect("below it");
        let err = apply_refs(&mut recovered.table, 17, 0, [(hash, origin)].into_iter())
            .expect_err("DANGLING REF: a ref at the origin was replayed");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("ADR-0247 D4.4"), "{err}");
        assert!(!recovered.table.contains_pair(hash, LogicalAddr::from_raw(origin).expect("48")));
    }

    /// A walk may state one ref twice: the second is no gap's address, the
    /// boot goes on, and the slot is filed and counted once.
    #[test]
    fn a_ref_stated_twice_is_replayed_once() {
        let fs = inf_log::fs::mem::MemFs::new();
        let mut recovered = built(&fs, &mapped_unit(&fs)).expect("the unit opens");
        let hash = KeyHasher::default().hash(b"k");
        let slots = recovered.table.len();
        for _ in 0..2 {
            apply_refs(&mut recovered.table, 17, 0, [(hash, 64)].into_iter())
                .expect("a ref already applied refused the boot");
        }
        assert_eq!(recovered.table.len(), slots + 1, "one slot");
    }

    /// A ref below the origin and in no named file refuses the boot, in
    /// every build: the unit names files 0 and 2, and the ref lies where
    /// file 1 was. Its neighbours on each side replay.
    #[test]
    fn a_ref_in_a_gap_between_named_files_refuses_the_boot() {
        let data = inf_log::tier::TIER_FRAME_DATA as u64;
        let fs = inf_log::fs::mem::MemFs::new();
        let mut tier = mapped_unit(&fs);
        tier.files.remove(1);
        let mut recovered = built(&fs, &tier).expect("the unit opens over its gap");
        let hash = KeyHasher::default().hash(b"k");
        for held in [data - 1, 3 * data] {
            apply_refs(&mut recovered.table, 17, 0, [(hash, held)].into_iter()).expect("named");
        }
        for gap in [data, 3 * data - 1] {
            let err = apply_refs(&mut recovered.table, 17, 0, [(hash, gap)].into_iter())
                .expect_err("DANGLING REF: a ref in a gap was replayed");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(err.to_string().contains("in no file of the unit"), "{err}");
            let at = LogicalAddr::from_raw(gap).expect("48 bits");
            assert!(!recovered.table.contains_pair(hash, at), "nothing applied");
        }
    }
}
