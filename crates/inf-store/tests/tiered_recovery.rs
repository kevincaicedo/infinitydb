//! M4-S12 — the unified recovery picture at the seam tier (ADR-0057):
//! write → flush → hybrid checkpoint walk (refs below the walk
//! watermark, images above, fuzzy against interleaved mutations) →
//! MANIFEST v2 swap → crash → recovery (map tier files → seed the new
//! life at the manifested watermark → load the checkpoint → replay the
//! modeled WAL tail through the D4 rules) → byte-exact content oracle.
//!
//! The WAL tail is modeled as a stream of **real record-v1 encodings**
//! (`ColdDisplace` pairing included) held by the harness — the M2 frame/
//! segment plumbing around them is unchanged machinery; what S12 adds
//! and what this test proves is the record *application* semantics.
//! Oracles compare content and versions, never addresses (§3.1).
#![allow(
    clippy::disallowed_methods,
    reason = "test target: its fixtures' own MANIFEST (ADR-0221 D5)"
)]

use std::collections::BTreeMap;
use std::path::Path;

use inf_log::fs::SegmentFs;
use inf_log::fs::mem::MemFs;
use inf_log::{
    CkptConfig, Lsn, NsId, RecordView, RecoveredUnit, SegmentId, SyncIckWriter, TierFlush,
    TierNames, UnitFixture, write_unit,
};
use inf_store::KeyHasher;
use inf_store::{
    DemotionConfig, Displaced, FileLiveSet, InstanceIssuer, LogicalAddr, ReplayPhase, TieredLookup,
    TieredTable, recover_tiered_ns,
};

mod support;
use support::*;

const NS: NsId = NsId(41);
const FILE_CAPACITY: u64 = 96 << 10;

/// The harness's model of one live key.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Expect {
    value: Vec<u8>,
    encoded_len: usize,
    version: u32,
}

struct Rig {
    table: TieredTable,
    fs: MemFs,
    flush: TierFlush<MemFs>,
    model: BTreeMap<Vec<u8>, Expect>,
    /// Encoded record-v1 stream since `ckpt-begin` — the modeled WAL
    /// tail recovery replays (ColdDisplace pairing per ADR-0057 D4).
    tail: Vec<u8>,
    /// Whether mutations record into the tail (set at begin).
    begun: bool,
}

impl Rig {
    fn new() -> Rig {
        Self::with_demote(DemotionConfig::for_budget(BUDGET, PAGE))
    }

    fn with_demote(demote: DemotionConfig) -> Rig {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let fs = MemFs::new();
        let table = TieredTable::new(
            space_config(demote, 0),
            demote,
            2048,
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .expect("ring");
        let flush = TierFlush::new(
            fs.clone(),
            flush_config(NS, FILE_CAPACITY),
            0,
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        Rig { table, fs, flush, model: BTreeMap::new(), tail: Vec::new(), begun: false }
    }

    /// One MAINTAIN round: seal → flush → release until the backlog
    /// drains (release clamps at the walk watermark while one is
    /// pinned — asserted by `walk_pin_clamps_release`).
    fn maintain(&mut self) {
        support::maintain(&mut self.table, &mut self.flush);
    }

    fn read_cold(&self, addr: u64, len: usize) -> Option<Vec<u8>> {
        support::read_cold(&self.flush, &self.fs, addr, len)
    }

    /// SET through the live-path rules, recording tail records once
    /// begun. Every displacement carries its `ColdDisplace` marker
    /// (ADR-0057 D4 — unconditional).
    fn set(&mut self, key: &[u8], value: &[u8]) {
        let hash = KeyHasher::default().hash(key);
        let displaced: Option<(LogicalAddr, usize, u32)> = match self.table.lookup(key, hash, &[]) {
            TieredLookup::Ram(addr) => {
                let parts = self.table.record(addr);
                Some((addr, parts.encoded_len, parts.version))
            }
            TieredLookup::Cold(addr) => {
                // The S08 shape: fetch + verify before the overwrite.
                let expect = self.model.get(key).expect("cold candidate implies model entry");
                let bytes = self
                    .read_cold(addr.to_raw(), expect.encoded_len)
                    .expect("cold record readable");
                let parts = TieredTable::decode_record(&bytes);
                assert_eq!(parts.key, key, "no hash collisions at test scale");
                Some((addr, parts.encoded_len, parts.version))
            }
            TieredLookup::Miss => None,
        };
        let new_version = match displaced {
            Some((old, old_len, old_version)) => {
                if self.begun {
                    RecordView::ColdDisplace { ns: NS, old_addr: old.to_raw() }
                        .encode_into(&mut self.tail);
                }
                self.table.update(key, value, hash, old, old_len, old_version).expect("fits");
                // In-place exact-fit keeps the address; version bumps
                // either way (the model tracks it for cold fetch sizing).
                old_version.wrapping_add(1)
            }
            None => {
                self.table.insert(key, value, hash).expect("fits");
                0
            }
        };
        if self.begun {
            RecordView::StringPostImage { ns: NS, key, value }.encode_into(&mut self.tail);
        }
        let encoded_len = match self.table.lookup(key, hash, &[]) {
            TieredLookup::Ram(addr) => self.table.record(addr).encoded_len,
            _ => unreachable!("a fresh write is RAM-resident"),
        };
        self.model.insert(
            key.to_vec(),
            Expect { value: value.to_vec(), encoded_len, version: new_version },
        );
    }

    /// DEL through the live-path rules (index-only for cold — §3.3),
    /// with the D4 marker once begun.
    fn del(&mut self, key: &[u8]) {
        let hash = KeyHasher::default().hash(key);
        let target = match self.table.lookup(key, hash, &[]) {
            TieredLookup::Ram(addr) => Some((addr, self.table.record(addr).encoded_len)),
            TieredLookup::Cold(addr) => {
                let expect = self.model.get(key).expect("model entry");
                Some((addr, expect.encoded_len))
            }
            TieredLookup::Miss => None,
        };
        if let Some((addr, len)) = target {
            if self.begun {
                RecordView::ColdDisplace { ns: NS, old_addr: addr.to_raw() }
                    .encode_into(&mut self.tail);
                RecordView::Delete { ns: NS, key }.encode_into(&mut self.tail);
            }
            self.table.delete(hash, addr, len);
            self.model.remove(key);
        }
    }

    /// Full content audit: every model key serves its exact bytes (RAM
    /// or cold), every deleted key misses. Content, never addresses.
    fn audit(&mut self) {
        let keys: Vec<(Vec<u8>, Expect)> =
            self.model.iter().map(|(k, e)| (k.clone(), e.clone())).collect();
        for (key, expect) in keys {
            let hash = KeyHasher::default().hash(&key);
            let mut exclude: Vec<LogicalAddr> = Vec::new();
            let value = loop {
                match self.table.lookup(&key, hash, &exclude) {
                    TieredLookup::Ram(addr) => break self.table.record(addr).value.to_vec(),
                    TieredLookup::Cold(addr) => {
                        let bytes = self
                            .read_cold(addr.to_raw(), expect.encoded_len)
                            .expect("cold record readable");
                        let parts = TieredTable::decode_record(&bytes);
                        if parts.key == key.as_slice() {
                            break parts.value.to_vec();
                        }
                        exclude.push(addr); // fingerprint false positive
                    }
                    TieredLookup::Miss => {
                        panic!("live key {:?} missing", String::from_utf8_lossy(&key))
                    }
                }
            };
            assert_eq!(
                value,
                expect.value,
                "content mismatch for {:?}",
                String::from_utf8_lossy(&key)
            );
        }
    }
}

/// The full picture: fuzzy hybrid checkpoint + manifest v2 + crash +
/// recovery + tail replay round-trips every record byte-exactly, with
/// the walker touching zero cold state.
#[test]
fn unified_recovery_round_trips_all_classes() {
    let mut rig = Rig::new();
    let mut seed = 0x512E_C0DEu64;
    // Enough live bytes to exceed the 25% mutable target of the 1 MiB
    // budget, so phase A demotes for real (seal → flush → release).
    let keys = 2500u64;

    // Phase A (pre-begin): populate + demote so the space spans every
    // class — cold (released), flushed-but-RAM, sealed, mutable.
    for i in 0..keys {
        let key = format!("k:{i:05}").into_bytes();
        let value = vec![(seeded(&mut seed) % 251) as u8; 40 + (seeded(&mut seed) % 160) as usize];
        rig.set(&key, &value);
        if i % 64 == 63 {
            rig.maintain();
        }
    }
    rig.maintain();
    let space = rig.table.space();
    assert!(space.head().to_raw() > 0, "phase A produced released cold records");
    assert!(space.tail().to_raw() > space.flushed().to_raw(), "and unflushed RAM records");

    // Begin the fuzzy walk: latch W, then interleave walk slices with
    // post-begin mutations (the tail) and maintain rounds.
    rig.begun = true;
    let ckpt_id = 1u64;
    let w = rig.table.begin_ckpt_walk(ckpt_id).to_raw();
    let begin_lsn = Lsn::new(SegmentId(1), 64);
    let mut writer = SyncIckWriter::create_v2(
        rig.fs.clone(),
        Path::new(SHARD),
        &CkptConfig::default(),
        0,
        ckpt_id,
        begin_lsn,
        &[NS.0],
    )
    .expect("create ick");
    // Two passes, as the reactor writer walks (ADR-0174 R2: every ref
    // section of a namespace precedes every image section): a full walk
    // for refs, then one for images, each slice-interleaved with the
    // same fuzzy mutation and maintain rounds.
    let mut refs_emitted = 0u64;
    let mut images_emitted = 0u64;
    let mut round = 0u64;
    for pass in 0..2u8 {
        let mut cursor = 0u64;
        loop {
            let cold_resolves_before = rig.table.space().counters().cold_resolves;
            let mut refs: Vec<(u64, u64)> = Vec::new();
            let mut images: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
            cursor = rig.table.ckpt_walk_slice(
                cursor,
                64,
                |hash, addr| {
                    if pass == 0 {
                        refs.push((hash, addr.to_raw()));
                    }
                },
                |parts| {
                    if pass == 1 {
                        images.push((parts.key.to_vec(), parts.value.to_vec()));
                    }
                },
            );
            // The walker touched zero cold state (ADR-0057 D2 — structural,
            // and here observed: the resolve counter is flat across slices).
            assert_eq!(
                rig.table.space().counters().cold_resolves,
                cold_resolves_before,
                "the walker never resolves a cold address"
            );
            for (hash, addr) in refs {
                assert!(addr < w, "refs sit below the walk watermark");
                writer.append_ref(NS.0, w, hash, addr).expect("ref");
                refs_emitted += 1;
            }
            for (key, value) in images {
                writer
                    .append(&RecordView::StringPostImage { ns: NS, key: &key, value: &value })
                    .expect("image");
                images_emitted += 1;
            }
            if cursor == 0 {
                break;
            }
            // Fuzzy interleaving: mutations and demotion progress mid-walk.
            round += 1;
            for _ in 0..8 {
                let idx = seeded(&mut seed) % keys;
                let key = format!("k:{idx:05}").into_bytes();
                if seeded(&mut seed).is_multiple_of(5) {
                    rig.del(&key);
                } else {
                    let value = vec![
                        (seeded(&mut seed) % 251) as u8;
                        40 + (seeded(&mut seed) % 160) as usize
                    ];
                    rig.set(&key, &value);
                }
            }
            if round.is_multiple_of(4) {
                rig.maintain();
            }
        }
    }
    assert!(refs_emitted > 0, "the walk exercised the ref class");
    assert!(images_emitted > 0, "the walk exercised the image class");
    // Live-set emission (M4-S14, ADR-0058 D3): one 0x04 section per
    // namespace, after its record/ref emission — the counters cover
    // every attribution up to walk end.
    let live_files: Vec<FileLiveSet> = rig.table.live_set().files().to_vec();
    assert!(!live_files.is_empty(), "phase A filed tier files");
    assert!(
        live_files.iter().any(|f| f.dead_bytes > 0),
        "the mutation mix attributed dead bytes into files"
    );
    for f in &live_files {
        assert!(f.is_byte_exact() && !f.recovered, "life-1 files are byte-exact by construction");
    }
    write_live_set(&mut writer, NS, &rig.table);
    writer.finish().expect("finish ick");
    rig.table.end_ckpt_walk();

    // Publish the recovery unit: one manifest names {ckpt, segments,
    // tier files, watermark} (ADR-0057 D5). Flushed only advanced since
    // the walk began, so every ref is covered (asserted at decode too).
    let tier_section = commit_section(&mut rig.table, &mut rig.flush, NS);
    assert!(
        tier_section.files.last().is_some_and(|file| file.end() >= w),
        "the unit names every address below the walk's watermark"
    );
    write_unit(
        &rig.fs,
        Path::new(SHARD),
        &UnitFixture {
            tiers: vec![tier_section.clone()],
            ..UnitFixture::new(ckpt_id, begin_lsn, KeyHasher::default().identity())
        },
    )
    .expect("manifest swap");

    // Post-publication tail (still replayed from begin), then crash.
    for _ in 0..200 {
        let idx = seeded(&mut seed) % keys;
        let key = format!("k:{idx:05}").into_bytes();
        if seeded(&mut seed).is_multiple_of(6) {
            rig.del(&key);
        } else {
            let value =
                vec![(seeded(&mut seed) % 251) as u8; 40 + (seeded(&mut seed) % 160) as usize];
            rig.set(&key, &value);
        }
    }
    rig.maintain();

    let fs = rig.fs.clone();
    let model = rig.model.clone();
    let tail = rig.tail.clone();
    drop(rig); // the crash: RAM state gone, durable state stays

    // ---- recovery (ADR-0057 D6) ----
    let manifest = RecoveredUnit::read(&fs, Path::new(SHARD)).expect("read").expect("present");
    assert_eq!(manifest.image(), Some(ckpt_id));
    let tier = manifest.tier(NS).expect("tier section").clone();
    assert_eq!(tier, TierNames::from(&tier_section), "the unit names what its commit stated");
    let demote = DemotionConfig::for_budget(BUDGET, PAGE);
    let recovered = recover_tiered_ns(
        fs.clone(),
        &tier,
        manifest.image().expect("an image"),
        flush_config(NS, FILE_CAPACITY),
        space_config(demote, 0),
        demote,
        2048,
        KeyHasher::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        &mut InstanceIssuer::new(),
    )
    .expect("tier recovery");
    assert_eq!(
        recovered.table.space().life_origin().to_raw(),
        tier_section.files.last().map_or(0, inf_log::TierFileRange::end),
        "new life at the named files' greatest end"
    );
    assert!(recovered.stats.files_sealed > 0);

    let mut ks = keyspace_with(NS, recovered.table);
    let mut spill = TestSpill::new(NS, recovered.replay);
    let ick_path = Path::new(SHARD).join(inf_log::ckpt::ick_file_name(ckpt_id));
    let (info, _summary) =
        load_checkpoint(&fs, &ick_path, &mut ks, &mut spill, NS).expect("hybrid load");
    assert_eq!(info.ckpt_id, ckpt_id);
    assert_eq!(info.begin_lsn, begin_lsn);
    replay_tail(&mut ks, &mut spill, &tail);
    // A boot that fits (ADR-0174 D5): nothing of the zero set moved.
    let replay = spill.machine(NS);
    assert_eq!(replay.phase(), ReplayPhase::Fitting, "the tail fits the window");
    let zero = replay.counters();
    assert_eq!(zero.demote_steps + zero.pads_placed + zero.tier_bytes + zero.settle_reads, 0);
    assert!(zero.markers_skipped > 0, "moved overwrites of RAM records staged markers (R4)");

    // Live-set reconciliation oracle (M4-S14, ADR-0058 D4): by
    // replay-complete, every recovered file's slot count equals the
    // index's ground truth, and restored byte counters obey the
    // sound-direction rule (dead only ever under-counts).
    let table = ks.tiered_store_mut(NS).expect("materialized");
    assert_live_set_reconciled(table, &fs, &tier_section);
    let (flush, handles) = handed(finish_boot(&mut ks, &mut spill, NS));
    let table = take_table(&mut ks, NS);
    assert_eq!(handles.len(), flush.sealed().len(), "one held handle per sealed file (D5)");

    // The recovered rig serves every byte — cold through the recovered
    // catalog, RAM through the re-appended new life.
    let mut recovered_rig = Rig { table, fs, flush, model, tail: Vec::new(), begun: false };
    recovered_rig.audit();

    // Post-recovery cold mutations (M4-S14): overwrite and delete
    // records that live in the *manifested* files — the pre-life death
    // routing (ADR-0058 D2) must charge the recovered file (count and
    // byte lower bound) without touching this life's space accounting.
    let cold_keys: Vec<Vec<u8>> = recovered_rig
        .model
        .keys()
        .filter(|key| {
            let hash = KeyHasher::default().hash(key);
            matches!(recovered_rig.table.lookup(key, hash, &[]), TieredLookup::Cold(_))
        })
        .take(40)
        .cloned()
        .collect();
    assert!(cold_keys.len() >= 20, "the recovered majority is cold");
    let space_dead_before = recovered_rig.table.space().report().dead_bytes;
    let counted_before: u64 =
        recovered_rig.table.live_set().files().iter().map(|f| f.live_count).sum();
    for (i, key) in cold_keys.iter().enumerate() {
        if i % 3 == 0 {
            recovered_rig.del(key);
        } else {
            recovered_rig.set(key, &[0xD7; 90]);
        }
    }
    assert_eq!(
        recovered_rig.table.space().report().dead_bytes,
        space_dead_before,
        "pre-life deaths never inflate this life's space accounting"
    );
    let counted_after: u64 =
        recovered_rig.table.live_set().files().iter().map(|f| f.live_count).sum();
    assert_eq!(
        counted_after,
        counted_before - cold_keys.len() as u64,
        "every cold mutation uncounted exactly one slot"
    );
    recovered_rig.audit();

    // And the recovered pipeline keeps working: new writes flush into
    // files adjacent to the manifested set, this-life files are
    // byte-exact, and re-audit holds.
    for i in 0..64u64 {
        let key = format!("post:{i:03}").into_bytes();
        let value = vec![0xC5; 64];
        recovered_rig.set(&key, &value);
    }
    recovered_rig.maintain();
    recovered_rig.audit();
    let live_set = recovered_rig.table.live_set();
    assert!(
        live_set.files().iter().any(|f| !f.recovered && f.is_byte_exact()),
        "this life's flush created byte-exact files"
    );
    let origin = recovered_rig.table.space().life_origin().to_raw();
    for f in live_set.files() {
        assert_eq!(f.recovered, f.base < origin, "recovered = manifested, exactly");
    }
}

/// Asserts the ADR-0058 D4 post-recovery contract: per recovered file,
/// `live_count` equals the number of index slots naming its range
/// (ground truth via a full pinned index walk — every pre-life slot
/// enumerates as a ref below the new life's flushed watermark), and its dead
/// bytes are never more than the records those slots name leave, and just that
/// where they are called exact (A1.3).
fn assert_live_set_reconciled(table: &mut TieredTable, fs: &MemFs, tier: &inf_log::TierNsManifest) {
    // Slots, and the bytes of the records they name.
    let mut per_file_truth: BTreeMap<u32, (u64, u64)> = BTreeMap::new();
    // A ground-truth enumeration, not a real publication — any monotone
    // id works; the boot id + 1 is what a first post-boot walk would use.
    let w = table.begin_ckpt_walk(2).to_raw();
    assert_eq!(
        w,
        tier.files.last().map_or(0, inf_log::TierFileRange::end),
        "nothing flushed yet in the new life: its watermark is the named files' greatest end"
    );
    let mut cursor = 0u64;
    loop {
        let mut refs: Vec<u64> = Vec::new();
        cursor = table.ckpt_walk_slice(cursor, 512, |_, addr| refs.push(addr.to_raw()), |_| {});
        for addr in refs {
            let range = tier
                .files
                .iter()
                .find(|f| addr >= f.base && addr < f.base + f.durable_len)
                .expect("every pre-life slot names a manifested file");
            let path = Path::new(SHARD).join("cold").join(inf_log::tier_file_name(range.id));
            let head = read_tier(fs, &path, addr - range.base, TieredTable::RECORD_HEADER_LEN);
            let len = TieredTable::record_len_from_header(&head.expect("a named record's header"));
            let (slots, live) = per_file_truth.entry(range.id).or_default();
            *slots += 1;
            *live += len as u64;
        }
        if cursor == 0 {
            break;
        }
    }
    table.end_ckpt_walk();
    for f in table.live_set().files() {
        assert!(f.recovered, "only manifested files exist before the new life flushes");
        let (slots, live) = per_file_truth.get(&f.id).copied().unwrap_or_default();
        assert_eq!(f.live_count, slots, "file {} slot count reconciles with the index", f.id);
        let truth = f.data_len - live;
        assert!(f.dead_bytes <= truth, "file {} over-counts: {} > {truth}", f.id, f.dead_bytes);
        if f.is_byte_exact() {
            assert_eq!(f.dead_bytes, truth, "file {} is called exact and is short", f.id);
        }
    }
}

/// ADR-0058 D5 over a file the commit seals (ADR-0247 D3): the pipeline
/// files on between the walk's 0x04 entry and the commit's seal, so the
/// named file is longer than its entry. The entry restores all the same,
/// and the bytes past it, which no ref of the image can name, are dead.
#[test]
fn a_file_sealed_past_its_live_set_entry_restores_its_dead_bytes() {
    // A 1% mutable fraction so a small fill flushes, under one file's
    // capacity: the one file is active at the commit.
    let demote =
        DemotionConfig { mem_budget_bytes: BUDGET, mutable_permille: 10, slice_bytes: PAGE };
    let mut rig = Rig::with_demote(demote);
    for i in 0..240u64 {
        rig.set(format!("p:{i:04}").as_bytes(), &[0x11; 200]);
    }
    rig.maintain();
    rig.fs.create_dir_all(Path::new(SHARD)).expect("shard dir");
    rig.begun = true;
    let ckpt_id = 1u64;
    let w = rig.table.begin_ckpt_walk(ckpt_id).to_raw();
    assert!(w > 0, "the walk's watermark lies inside the active file");
    // Deaths below the watermark ahead of the entry: its dead bytes.
    for i in 0..30u64 {
        rig.set(format!("p:{i:04}").as_bytes(), &[0x33; 200]);
    }
    let begin_lsn = Lsn::new(SegmentId(1), 64);
    let mut writer = SyncIckWriter::create_v2(
        rig.fs.clone(),
        Path::new(SHARD),
        &CkptConfig::default(),
        0,
        ckpt_id,
        begin_lsn,
        &[NS.0],
    )
    .expect("create ick");
    let (refs, _images) = write_checkpoint_two_pass(&rig, &mut writer, w);
    assert!(refs > 0, "the image names the file by refs");
    let entries = rig.table.live_set().files().to_vec();
    let [entry] = entries.as_slice() else { panic!("one file, active: {entries:?}") };
    assert!(entry.dead_bytes > 0, "the entry carries deaths");
    assert!(entry.base + entry.data_len >= w, "an entry ends at or above its walk's watermark");
    write_live_set(&mut writer, NS, &rig.table);
    writer.finish().expect("finish ick");
    rig.table.end_ckpt_walk();
    // Between the entry and the commit's seal the pipeline files on.
    for i in 240..300u64 {
        rig.set(format!("p:{i:04}").as_bytes(), &[0x44; 200]);
    }
    rig.maintain();
    let section = commit_section(&mut rig.table, &mut rig.flush, NS);
    let [named] = section.files.as_slice() else { panic!("one file named: {section:?}") };
    assert!(rig.flush.active().is_none(), "the commit sealed the active file");
    assert!(named.durable_len > entry.data_len, "the sealed file is longer than its entry");
    let past_entry = named.durable_len - entry.data_len;
    write_unit(
        &rig.fs,
        Path::new(SHARD),
        &UnitFixture {
            tiers: vec![section.clone()],
            ..UnitFixture::new(ckpt_id, begin_lsn, KeyHasher::default().identity())
        },
    )
    .expect("manifest swap");
    // A ref'd record dies after the unit: replay uncounts its slot and
    // adds no byte, so the restored count stays a lower bound.
    for i in 30..40u64 {
        rig.set(format!("p:{i:04}").as_bytes(), &[0x55; 200]);
    }
    let fs = rig.fs.clone();
    let model = rig.model.clone();
    let tail = rig.tail.clone();
    drop(rig);

    let recovered = recover_tiered_ns(
        fs.clone(),
        &TierNames::from(&section),
        ckpt_id,
        flush_config(NS, FILE_CAPACITY),
        space_config(demote, 0),
        demote,
        2048,
        KeyHasher::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        &mut InstanceIssuer::new(),
    )
    .expect("tier recovery");
    let mut ks = keyspace_with(NS, recovered.table);
    let mut spill = TestSpill::new(NS, recovered.replay);
    let ick_path = Path::new(SHARD).join(inf_log::ckpt::ick_file_name(ckpt_id));
    load_checkpoint(&fs, &ick_path, &mut ks, &mut spill, NS).expect("hybrid load");
    replay_tail(&mut ks, &mut spill, &tail);
    assert_live_set_reconciled(ks.tiered_store_mut(NS).expect("materialized"), &fs, &section);
    let table = ks.tiered_store_mut(NS).expect("materialized");
    let restored = table.live_set().files().first().expect("the named file").clone();
    assert_eq!(restored.data_len, named.durable_len, "the file's own length");
    assert_eq!(
        restored.dead_bytes,
        entry.dead_bytes + past_entry,
        "the entry's deaths and every byte past the entry"
    );
    assert!(!restored.is_byte_exact(), "a lower bound: the file ran past its walk's watermark");
    // The oracle, by the index: what the slots name is live, the rest dead.
    let live: u64 = model
        .iter()
        .filter(|(key, _)| {
            let hash = KeyHasher::default().hash(key);
            matches!(table.lookup(key, hash, &[]), TieredLookup::Cold(_))
        })
        .map(|(_, expect)| expect.encoded_len as u64)
        .sum();
    assert!(live > 0, "refs of the image still name the file");
    assert!(
        restored.dead_bytes <= restored.data_len - live,
        "dead never over-counts: {} restored, {} dead by the index",
        restored.dead_bytes,
        restored.data_len - live
    );
}

/// The ADR-0057 D2 pin: while a walk is in flight, release stops at the
/// walk watermark even when flush advances past it; the debt drains
/// after `end_ckpt_walk`.
#[test]
fn walk_pin_clamps_release() {
    // A 1% mutable fraction so a small fill demotes aggressively — the
    // test needs flush to outrun the pinned walk watermark.
    let mut rig = Rig::with_demote(DemotionConfig {
        mem_budget_bytes: BUDGET,
        mutable_permille: 10,
        slice_bytes: PAGE,
    });
    for i in 0..200u64 {
        let key = format!("p:{i:04}").into_bytes();
        rig.set(&key, &[0x11; 200]);
    }
    rig.maintain();
    let w = rig.table.begin_ckpt_walk(1).to_raw();
    // More writes + seal + flush move `flushed` past W…
    for i in 200..400u64 {
        let key = format!("p:{i:04}").into_bytes();
        rig.set(&key, &[0x22; 200]);
    }
    loop {
        let sealed = rig.table.seal_slice();
        let f = rig.table.flush_slice(&mut rig.flush).expect("flush");
        if sealed + f.appended_bytes + u64::from(f.gaps_crossed) == 0 {
            break;
        }
    }
    assert!(rig.table.space().flushed().to_raw() > w, "flush passed the walk watermark");
    // …but release clamps at W.
    while rig.table.release_slice() > 0 {}
    assert_eq!(rig.table.space().head().to_raw(), w, "release pinned at the walk watermark");
    rig.table.end_ckpt_walk();
    while rig.table.release_slice() > 0 {}
    assert_eq!(
        rig.table.space().head(),
        rig.table.space().flushed(),
        "the pinned debt drains after the walk"
    );
}

/// D4 exactness: ref application is idempotent by `(hash, addr)`; a
/// displacement removes exactly its slot and tolerates absence. The
/// live-set counts ride exactly the actual insert/removal (M4-S14):
/// duplicates and absent removals never move a counter.
#[test]
fn ref_apply_idempotent_and_displace_exact() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let demote = DemotionConfig::for_budget(BUDGET, PAGE);
    let mut table = TieredTable::new(
        space_config(demote, 1 << 20),
        demote,
        64,
        KeyHasher::default(),
        &census,
        &mut InstanceIssuer::new(),
    )
    .expect("ring");
    // The manifested catalog the refs land in, seeded recovery-shaped.
    table.seed_recovered_files(
        &[inf_log::TierFileMeta {
            id: 0,
            base: LogicalAddr::ZERO,
            data_len: 16384,
            reason: inf_log::tier::SealReason::Capacity,
            path: Path::new("shard-0/cold/tier-000000.itier").to_path_buf(),
        }],
        1,
    );
    let addr = LogicalAddr::from_raw(4096).expect("48-bit");
    let twin = LogicalAddr::from_raw(8192).expect("48-bit");
    let hash = 0xFEED_F00D_u64;
    table.replay_ref(hash, addr);
    table.replay_ref(hash, addr); // the walker's at-least-once duplicate
    table.replay_ref(hash, twin); // a full-hash coincidence: both live
    assert_eq!(table.len(), 2, "duplicate refs collapse; distinct addrs coexist");
    assert_eq!(table.live_set().files()[0].live_count, 2, "counts follow actual inserts");
    let absent = LogicalAddr::from_raw(12288).expect("48-bit");
    assert_eq!(table.replay_displace(hash, absent), Displaced::Absent);
    assert_eq!(table.live_set().files()[0].live_count, 2, "absent removal moves no counter");
    assert_eq!(table.replay_displace(hash, addr), Displaced::Removed, "exact removal by pair");
    assert_eq!(table.replay_displace(hash, addr), Displaced::Absent, "second removal is absent");
    assert_eq!(table.len(), 1, "the twin survives — displacement is per-address");
    assert_eq!(table.live_set().files()[0].live_count, 1, "counts follow actual removals");
}

/// Regression pin for the cross-life displacement collision the
/// m4-recovery sweep found (seeds 0x514d731/0x514d19e, fixed in M4-S14):
/// addresses are per-life (§3.1), so a `ColdDisplace` marker's crashed-
/// life address can numerically equal a *different key's* slot address
/// after recovery — and the index's `(ctrl tag, addr)` match would
/// remove that key (never-none violation, ~2⁻⁷ per address collision).
/// The exact-pair discipline ADR-0057 D4 states must hold against the
/// full sidecar hash: probing many foreign hashes at a live slot's exact
/// address must never remove it.
#[test]
fn displacement_never_removes_a_foreign_key_at_a_colliding_address() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let demote = DemotionConfig::for_budget(BUDGET, PAGE);
    let mut table = TieredTable::new(
        space_config(demote, 1 << 20),
        demote,
        64,
        KeyHasher::default(),
        &census,
        &mut InstanceIssuer::new(),
    )
    .expect("ring");
    table.seed_recovered_files(
        &[inf_log::TierFileMeta {
            id: 0,
            base: LogicalAddr::ZERO,
            data_len: 1 << 20,
            reason: inf_log::tier::SealReason::Capacity,
            path: Path::new("shard-0/cold/tier-000000.itier").to_path_buf(),
        }],
        1,
    );
    // One recovered ref slot for key J at a fixed pre-life address.
    let hash_j = KeyHasher::default().hash(b"victim-key");
    let addr = LogicalAddr::from_raw(4096).expect("48-bit");
    table.replay_ref(hash_j, addr);
    assert_eq!(table.len(), 1);
    // 10k foreign hashes name J's exact address: enough trials that the
    // pre-fix (tag, addr) match collides with near-certainty, and none
    // may remove J.
    for i in 0..10_000u64 {
        let key = format!("foreign:{i}");
        let hash_k = KeyHasher::default().hash(key.as_bytes());
        if hash_k == hash_j {
            continue; // a genuine 2⁻⁶⁴ coincidence would be legal removal
        }
        assert_eq!(
            table.replay_displace(hash_k, addr),
            Displaced::Absent,
            "foreign hash {i} removed the victim's slot (exact-pair discipline broken)"
        );
    }
    assert_eq!(table.len(), 1, "the victim survives every foreign displacement");
    assert_eq!(table.live_set().files()[0].live_count, 1, "and stays counted in its file");
}

/// One checkpoint of `rig`'s table in the format's section order
/// (ADR-0174 R2: within a namespace every ref section precedes every
/// image section — the reactor writer's pass 0, then its pass 1), with
/// no mutation between slices. Returns (refs, images) emitted.
fn write_checkpoint_two_pass(rig: &Rig, writer: &mut SyncIckWriter<MemFs>, w: u64) -> (u64, u64) {
    let (mut refs_emitted, mut images_emitted) = (0u64, 0u64);
    let mut cursor = 0u64;
    loop {
        let mut refs: Vec<(u64, u64)> = Vec::new();
        cursor = rig.table.ckpt_walk_slice(
            cursor,
            64,
            |hash, addr| refs.push((hash, addr.to_raw())),
            |_image| {},
        );
        for (hash, addr) in refs {
            writer.append_ref(NS.0, w, hash, addr).expect("ref");
            refs_emitted += 1;
        }
        if cursor == 0 {
            break;
        }
    }
    loop {
        let mut images: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        cursor = rig.table.ckpt_walk_slice(
            cursor,
            64,
            |_hash, _addr| {},
            |parts| images.push((parts.key.to_vec(), parts.value.to_vec())),
        );
        for (key, value) in images {
            writer
                .append(&RecordView::StringPostImage { ns: NS, key: &key, value: &value })
                .expect("image");
            images_emitted += 1;
        }
        if cursor == 0 {
            break;
        }
    }
    (refs_emitted, images_emitted)
}

/// ADR-0174 D1 at the store tier: a tail of three
/// windows of distinct keys written after the checkpoint began replays
/// into the recovered table, which demotes through the replay seam
/// instead of refusing at the window. Red at engine `b5cae02`: the
/// replay's `apply_image(..).expect("fits")` panics on `OutOfMemory`
/// once the re-appended tail commits more pages than
/// `MEM-BUDGET + MAINTAIN-SLICE`. Red again under
/// `inf_canary_replay_no_demote`, where the entry answers a `Demote`
/// with HEAD's refusal.
#[test]
fn a_tail_of_three_windows_replays_into_the_recovered_table() {
    let mut rig = Rig::new();
    let demote = DemotionConfig::for_budget(BUDGET, PAGE);
    let window = demote.mem_budget_bytes + demote.slice_bytes;
    for i in 0..64u64 {
        let key = format!("pre:{i:04}").into_bytes();
        rig.set(&key, &[0x5A; 200]);
    }
    rig.maintain();
    rig.fs.create_dir_all(Path::new(SHARD)).expect("shard dir");
    rig.begun = true;
    let ckpt_id = 1u64;
    let w = rig.table.begin_ckpt_walk(ckpt_id).to_raw();
    let begin_lsn = Lsn::new(SegmentId(1), 64);
    let mut writer = SyncIckWriter::create_v2(
        rig.fs.clone(),
        Path::new(SHARD),
        &CkptConfig::default(),
        0,
        ckpt_id,
        begin_lsn,
        &[NS.0],
    )
    .expect("create ick");
    write_checkpoint_two_pass(&rig, &mut writer, w);
    write_live_set(&mut writer, NS, &rig.table);
    writer.finish().expect("finish ick");
    rig.table.end_ckpt_walk();
    let tier_section = commit_section(&mut rig.table, &mut rig.flush, NS);
    write_unit(
        &rig.fs,
        Path::new(SHARD),
        &UnitFixture {
            tiers: vec![tier_section],
            ..UnitFixture::new(ckpt_id, begin_lsn, KeyHasher::default().identity())
        },
    )
    .expect("manifest swap");
    // The tail: three windows of distinct keys after the publication,
    // demoted live as they would be on a running node (the crashed life
    // never fills its window; the replay re-appends every one of them).
    let value = vec![0xAB; 1000];
    let mut tail_bytes = 0u64;
    let mut i = 0u64;
    while tail_bytes < 3 * window {
        let key = format!("tail:{i:06}").into_bytes();
        rig.set(&key, &value);
        tail_bytes += (key.len() + value.len() + 8) as u64;
        i += 1;
        if i.is_multiple_of(64) {
            rig.maintain();
        }
    }
    rig.maintain();
    assert!(tail_bytes > window, "the regime: the tail alone exceeds the window");

    let fs = rig.fs.clone();
    let model = rig.model.clone();
    let tail = rig.tail.clone();
    drop(rig);

    let manifest = RecoveredUnit::read(&fs, Path::new(SHARD)).expect("read").expect("present");
    let tier = manifest.tier(NS).expect("tier section").clone();
    let recovered = recover_tiered_ns(
        fs.clone(),
        &tier,
        manifest.image().expect("an image"),
        flush_config(NS, FILE_CAPACITY),
        space_config(demote, 0),
        demote,
        2048,
        KeyHasher::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        &mut InstanceIssuer::new(),
    )
    .expect("tier recovery");
    let mut ks = keyspace_with(NS, recovered.table);
    let mut spill = TestSpill::new(NS, recovered.replay);
    let ick_path = Path::new(SHARD).join(inf_log::ckpt::ick_file_name(ckpt_id));
    load_checkpoint(&fs, &ick_path, &mut ks, &mut spill, NS).expect("hybrid load");
    replay_tail(&mut ks, &mut spill, &tail);
    let counters = spill.machine(NS).counters();
    assert!(counters.demote_steps > 0, "the regime engaged: the boot demoted");
    assert!(counters.tier_bytes >= 2 * window, "at least two windows of records left RAM");
    assert_eq!(spill.machine(NS).phase(), ReplayPhase::Spilling);
    let committed = ks.tiered_store(NS).expect("materialized").space().report().committed_bytes;
    assert!(committed <= window, "committed RAM {committed} within the window {window} (D1)");
    let (flush, handles) = handed(finish_boot(&mut ks, &mut spill, NS));
    let table = take_table(&mut ks, NS);
    assert_eq!(handles.len(), flush.sealed().len(), "one held handle per sealed file (D5)");
    assert!(flush.active().is_none(), "the hand-over sealed the boot's active file");
    let mut recovered_rig = Rig { table, fs, flush, model, tail: Vec::new(), begun: false };
    recovered_rig.audit();
}
