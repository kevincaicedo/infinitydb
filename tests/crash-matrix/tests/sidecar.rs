#![allow(
    clippy::disallowed_methods,
    reason = "test-only: whole listings of fixture directories (ADR-0202 D7)"
)]
//! M4.5-S06 sidecar recovery-unit crash rows (ADR-0250; the ADR-0073 D6
//! damage taxonomy made executable at the recovery-driver tier):
//!
//! - `named-unit-loads` — the canary: a published sidecar-bearing unit
//!   boots through `open_cell_log`, loads every index (no walk), arms
//!   tail catch-up, and the loaded trees equal the from-scratch
//!   derivation over the recovered documents.
//! - `mid-write-orphan` — the cut mid-sidecar-write row: a `.ick.new`
//!   orphan truncated inside its 0x06 region sits beside the published
//!   unit. The old unit stays authoritative, boots, loads — and the
//!   orphan is GC'd. Without any published unit at all, the same orphan
//!   yields a clean boot with zero loads and `rebuilt` decisions (the
//!   S05 machine's territory).
//! - `named-unit-torn` — truncation anywhere inside a *published*
//!   sidecar-bearing unit fail-stops (the manifest named it; framing
//!   damage is corruption, §8.4) — a torn unit can never quietly serve.
//! - `damaged-body` — one flipped byte inside a 0x06 body: the boot
//!   proceeds (soft class), the damaged index rebuilds, its neighbor
//!   loads, and the damage is counted (L10).

#[path = "../receipt.rs"]
mod receipt;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use inf_doc::apply::{ApplyOp, Number};
use inf_doc::path::compile;
use inf_doc::{JsonParser, encode_apply_op};
use inf_foundation::KeyHasher;
use inf_foundation::time::Nanos;
use inf_log::ckpt::{SyncIckWriter, ick_file_name, ick_staging_file_name};
use inf_log::fs::mem::MemFs;
use inf_log::fs::{SegmentFile, SegmentFs};
use inf_log::{
    CkptConfig, DocLineage, FRAME_HEADER_LEN, FrameBuilder, FrameLayout, FrameStamp,
    IdxSidecarMeta, Lsn, Manifest, MutationEffect, NsId, RecordView, SegmentConfig, SegmentId,
    SegmentRotor, StagingRing, create_cell_dirs, segment_file_name, write_manifest,
};
use inf_server::{DurableConfig, Recovery, RecoveryProgress, UnitPhase, open_cell_log};
use inf_store::{
    FsyncClass, INDEX_KEY_ENCODING_VERSION, IndexId, IndexKeyBuf, IndexKeyType, IndexScalar,
    IndexSpec, IndexState, Keyspace, NsCatalog, NsMode, NsSpec, OrderedCursor, SidecarBootDecision,
    StoreConfig, WallAnchor, index_key_encode,
};

const NS: NsId = NsId(16);
const CELL: u16 = 0;
const SHARD: &str = "data/shard-0";
const DOCS: u64 = 40;

fn now() -> Nanos {
    Nanos::from_millis(1)
}

fn anchor() -> WallAnchor {
    WallAnchor { internal_ms: 0, unix_ms: 1_750_000_000_000 }
}

fn cfg() -> DurableConfig {
    DurableConfig {
        data_dir: PathBuf::from("data"),
        geometry: crash_matrix::geometry(SegmentConfig {
            segment_bytes: 64 << 10,
            ..Default::default()
        }),
        ckpt: CkptConfig::default(),
        recover: Default::default(),
        flush_bound: 1,
        fua_p50_us_probed: 0,
        device: Default::default(),
        fill: Default::default(),
        group: Default::default(),
        ack_wakes_per_turn: inf_server::limits::ACK_WAKES_PER_TURN,
    }
}

const INDEXES: &[(u32, &str, IndexKeyType)] =
    &[(1, "$.price", IndexKeyType::F64), (2, "$.tag", IndexKeyType::Utf8)];

/// The index-bearing catalog: declarations persisted `ready` pre-crash
/// (`seed_catalog` regresses them and keeps the `was_ready` hint). `ns` is the
/// namespace under the one name, its indexes' ids and generations from
/// `first_index` on.
fn catalog(ns: NsId, first_index: u32) -> NsCatalog {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut template = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    template
        .ns_create(
            NsSpec {
                id: ns,
                name: b"docs".to_vec(),
                mode: NsMode::Durable,
                fsync: Some(FsyncClass::Always),
                policy: None,
                maxmemory: None,
                tier: None,
                path_entries_max: None,
            },
            &census,
        )
        .expect("ns");
    let next = first_index + INDEXES.len() as u32;
    for (id, &(_, path, key_type)) in (first_index..next).zip(INDEXES) {
        template
            .idx_create(IndexSpec {
                id: IndexId(id),
                generation: u64::from(id),
                ns,
                name: format!("by-{id}").into_bytes(),
                program: compile(path.as_bytes()).expect("path").as_bytes().to_vec(),
                key_type,
                state: IndexState::Ready,
            })
            .expect("declare");
    }
    let entries = template.idx_registry().iter().cloned().collect();
    let index =
        inf_store::IndexCatalog { next_id: next, next_generation: u64::from(next), entries };
    template.export_catalog(ns.0 + 1).with_index(index)
}

fn booted_keyspace() -> Keyspace {
    keyspace_of(&catalog(NS, 1))
}

fn keyspace_of(catalog: &NsCatalog) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    ks.seed_catalog(catalog, &census).expect("seed");
    ks
}

fn doc_of(i: u64) -> Vec<u8> {
    let json = format!(r#"{{"price":{}.5,"tag":"t{}"}}"#, i % 23, i % 7);
    JsonParser::new().parse(json.as_bytes()).expect("valid doc")
}

fn key_of(i: u64) -> Vec<u8> {
    format!("d:{i:03}").into_bytes()
}

/// The `(typed key, hash)` entries one document contributes to `path`.
fn entries_of(idoc: &[u8], key: &[u8], path: &str, key_type: IndexKeyType) -> Vec<(Vec<u8>, u64)> {
    use inf_doc::path::{EntryMeter, EvalLimits, eval};
    use inf_doc::{MatchValue, TapeDoc};
    let program = compile(path.as_bytes()).expect("path");
    let tape = TapeDoc::from_validated_bytes(idoc);
    let mut meter = EntryMeter::new();
    let evaluation =
        eval(&program, tape.root(), &EvalLimits::default(), &mut meter).expect("small doc");
    let hash = inf_store::KeyHasher::default().hash(key);
    let mut buf = IndexKeyBuf::new();
    let mut text = Vec::new();
    let mut out = Vec::new();
    for &value in evaluation.values() {
        let scalar = match value {
            MatchValue::I64(v) => IndexScalar::I64(v),
            MatchValue::F64(f) => IndexScalar::F64(f),
            MatchValue::Str(s) => {
                text.clear();
                s.copy_into(&mut text, &mut meter).expect("under the ceiling");
                IndexScalar::Utf8(std::str::from_utf8(&text).expect("a document's text"))
            }
            _ => continue,
        };
        if index_key_encode(key_type, scalar, &mut buf).is_ok() {
            out.push((buf.as_bytes().to_vec(), hash));
        }
    }
    out
}

/// Builds the shard: a log whose one frame carries the ckpt-begin marker
/// plus `tail_ops` post-checkpoint overwrites (the catch-up window), a
/// published sidecar-bearing `ckpt-000001.ick`, and the MANIFEST naming
/// it. Returns the published ick's bytes for the damage rows.
fn build_shard(fs: &MemFs, tail_ops: u64) -> Vec<u8> {
    build_dated_shard(fs, tail_ops, 0, 0)
}

/// [`build_shard`], the first `dated` documents with a deadline one second
/// before the boot, and the sections sealed at `sealed_unix_ms`.
fn build_dated_shard(fs: &MemFs, tail_ops: u64, dated: u64, sealed_unix_ms: u64) -> Vec<u8> {
    let shape = Shape { dated, sealed_unix_ms, ..Shape::of(tail_ops) };
    build_shaped_shard(fs, &shape)
}

/// What a shard holds beside its documents.
struct Shape {
    tail_ops: u64,
    /// The first documents of the tail, dead by the boot.
    expired: usize,
    /// The first documents imaged with a deadline one second before the boot.
    dated: u64,
    sealed_unix_ms: u64,
    /// A document whose rows are those of [`patched`]: a delta of the tail
    /// went before the sections' cut.
    patched: Option<u64>,
}

impl Shape {
    fn of(tail_ops: u64) -> Shape {
        Shape { tail_ops, expired: 0, dated: 0, sealed_unix_ms: 0, patched: None }
    }
}

/// Document `i` after its delta, one more on its price.
fn patched(i: u64) -> Vec<u8> {
    let json = format!(r#"{{"price":{}.5,"tag":"t{}"}}"#, i % 23 + 1, i % 7);
    JsonParser::new().parse(json.as_bytes()).expect("valid doc")
}

fn build_shaped_shard(fs: &MemFs, shape: &Shape) -> Vec<u8> {
    let &Shape { tail_ops, expired, dated, sealed_unix_ms, .. } = shape;
    let config = cfg();
    let dirs = create_cell_dirs(fs, Path::new(SHARD)).expect("dirs");
    let mut rotor =
        SegmentRotor::create_fresh(fs.clone(), dirs.log.clone(), config.geometry).expect("rotor");
    let mut ring = StagingRing::new(config.geometry);
    ring.stage(&MutationEffect::CkptBegin { ckpt_id: 1 }).expect("stage");
    // Tail beyond the checkpoint: overwrites of the first keys with new
    // values (replayed as the tail of a sidecar boot).
    let tail_docs: Vec<(Vec<u8>, Vec<u8>)> =
        (0..tail_ops).map(|i| (key_of(i), doc_of(i + 1000))).collect();
    for (key, idoc) in &tail_docs {
        ring.stage(&MutationEffect::DocFull {
            ns: NS,
            key,
            lineage: DocLineage::FIRST,
            version: 2,
            idoc,
        })
        .expect("stage");
    }
    // Under a deadline no boot stands before.
    for (key, _) in &tail_docs[..expired.min(tail_docs.len())] {
        ring.stage(&MutationEffect::ExpireAt { ns: NS, at_unix_ms: 1, key }).expect("stage");
    }
    rotor.maintain(0).expect("maintain");
    let slot = rotor.begin_frame(ring.pending_frame_len(), 0).expect("reserve");
    let begin_lsn = slot.first_record_lsn();
    let lease = ring.seal(begin_lsn, 0, slot.layout());
    let frame = ring.leased_frame(&lease).to_vec();
    rotor.commit_frame(slot, &frame).expect("commit");
    ring.release(lease);
    let mut file = fs
        .open_write(&dirs.log.join(segment_file_name(rotor.active_segment())))
        .expect("active segment");
    file.sync_data().expect("fdatasync");
    drop(file);

    // The published checkpoint: every document image + both indexes'
    // true entry streams (sorted — the writer canon), FINAL-closed.
    let ckpt_dir = Path::new(SHARD).join("ckpt");
    let mut w = SyncIckWriter::create_v2(
        fs.clone(),
        &ckpt_dir,
        &CkptConfig { section_bytes: 512, ..Default::default() },
        CELL,
        1,
        begin_lsn,
        &[NS.0],
    )
    .expect("create v2");
    let corpus: Vec<(Vec<u8>, Vec<u8>)> = (0..DOCS).map(|i| (key_of(i), doc_of(i))).collect();
    for (key, idoc) in &corpus {
        w.append(&RecordView::DocFull {
            ns: NS,
            key,
            lineage: DocLineage::FIRST,
            version: 1,
            idoc,
        })
        .expect("image");
        if *key < key_of(dated) {
            let at_unix_ms = anchor().unix_ms - 1_000;
            w.append(&RecordView::ExpireAt { ns: NS, at_unix_ms, key }).expect("deadline");
        }
    }
    w.at_wall(sealed_unix_ms);
    for &(id, path, key_type) in INDEXES {
        let meta = IdxSidecarMeta {
            ns: NS.0,
            index_id: id,
            generation: u64::from(id),
            key_encoding_version: INDEX_KEY_ENCODING_VERSION,
            fixed8: key_type.fixed8(),
            maint_rules: inf_store::IDX_MAINT_RULES,
        };
        let mut entries: BTreeSet<(Vec<u8>, u64)> = BTreeSet::new();
        for (i, (key, idoc)) in (0..).zip(&corpus) {
            let idoc = if shape.patched == Some(i) { &patched(i) } else { idoc };
            entries.extend(entries_of(idoc, key, path, key_type));
        }
        for (ordinal, (key, entry_ref)) in entries.iter().enumerate() {
            w.append_idx_entry(&meta, ordinal as u64, key, *entry_ref).expect("entry");
        }
        w.append_idx_final(&meta, entries.len() as u64).expect("final");
    }
    w.finish().expect("publish");
    write_manifest(
        fs,
        Path::new(SHARD),
        &Manifest {
            ckpt_id: 1,
            begin_lsn,
            segments: vec![begin_lsn.segment],
            tiers: vec![],
            key_hash_id: KeyHasher::default().identity(),
        },
    )
    .expect("manifest");
    fs.contents(&ckpt_dir.join(ick_file_name(1))).expect("published bytes")
}

/// One frame's bytes at `at`.
fn frame_at(at: Lsn, records: &[RecordView<'_>], epoch: u32, seq: u64) -> Vec<u8> {
    let mut frame = FrameBuilder::new();
    records.iter().for_each(|record| {
        frame.append(record);
    });
    let first = Lsn::new(at.segment, at.offset + FRAME_HEADER_LEN as u32);
    let stamp = FrameStamp { epoch, seq, covered_lsn: 0 };
    frame.finalize(first, stamp, FrameLayout::Packed).to_vec()
}

/// Writes `bytes` at `at`, and answers the place behind them.
fn write_log(fs: &MemFs, at: Lsn, bytes: &[u8]) -> Lsn {
    let log = Path::new(SHARD).join("log");
    let mut file = fs.open_write(&log.join(segment_file_name(at.segment))).expect("segment");
    file.write_at(u64::from(at.offset), bytes).expect("write");
    file.sync_data().expect("fdatasync");
    Lsn::new(at.segment, at.offset + u32::try_from(bytes.len()).expect("a frame's length"))
}

/// The place behind the shard's one frame.
fn own_end(fs: &MemFs) -> Lsn {
    let own = SegmentId(0);
    let log = Path::new(SHARD).join("log");
    let head = fs.contents(&log.join(segment_file_name(own))).expect("segment 0");
    Lsn::new(own, u32::from_le_bytes(head[4..8].try_into().expect("a frame's length")))
}

/// The deadline of `key`, `before_ms` before the boot.
fn dated(key: &[u8], before_ms: u64) -> RecordView<'_> {
    RecordView::ExpireAt { ns: NS, at_unix_ms: anchor().unix_ms - before_ms, key }
}

/// Document 7, its delta behind it, written again whole.
fn written_again<'a>(key: &'a [u8], idoc: &'a [u8]) -> RecordView<'a> {
    RecordView::DocFull { ns: NS, key, lineage: DocLineage::FIRST, version: 3, idoc }
}

/// The life that made the shard goes on: document 7 is dated, then patched, a
/// frame each. Answers the place behind them.
fn date_and_patch(fs: &MemFs) -> Lsn {
    let seven = key_of(7);
    let (program, mut operand) = (compile(b"$.price").expect("path"), Vec::new());
    let opcode = encode_apply_op(&ApplyOp::NumIncrBy(Number::I64(1)), &mut operand) as u8;
    let delta = RecordView::DocDelta {
        ns: NS,
        key: &seven,
        lineage: DocLineage::FIRST,
        base_version: 1,
        match_count: 1,
        post_len: patched(7).len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    let end = own_end(fs);
    let end = write_log(fs, end, &frame_at(end, &[dated(&seven, 1_000)], 1, 2));
    write_log(fs, end, &frame_at(end, &[delta], 1, 3))
}

/// Continues the shard's log past its one frame: [`date_and_patch`], then a
/// hole, with a dead life's frame past it, and a later life's segment, which
/// writes 7 again and dates 1. The first finish meets the hole, reads the
/// later epoch and lifts it, so the log's last records come after that finish.
fn continue_and_lift(fs: &MemFs) {
    let (one, seven, again) = (key_of(1), key_of(7), doc_of(900));
    let end = date_and_patch(fs);
    let past = Lsn::new(end.segment, end.offset + 63);
    write_log(fs, past, &frame_at(past, &[dated(&one, 900)], 1, 5));
    let later = Lsn::new(SegmentId(1), 0);
    let records = [written_again(&seven, &again), dated(&one, 500)];
    write_log(fs, later, &frame_at(later, &records, 2, 1));
}

fn tree_len(ks: &Keyspace, id: IndexId) -> u64 {
    ks.idx_tree(NS, id).map_or(0, |t| t.len())
}

/// The from-scratch derivation over the *recovered* store, compared to
/// the loaded tree — the equivalence oracle at this tier.
fn assert_tree_matches_store(ks: &Keyspace, id: u32, path: &str, key_type: IndexKeyType) {
    let index = ks.idx_registry().iter().find(|spec| spec.id == IndexId(id)).expect("declared");
    let store = ks.ns_store(index.ns).expect("recovered store");
    let mut truth: BTreeSet<(Vec<u8>, u64)> = BTreeSet::new();
    let mut cursor = 0u64;
    loop {
        cursor = store.digest_checkpoint_images(cursor, 64, now(), |key, image, _| {
            let inf_store::CheckpointImage::JsonDoc { idoc, .. } = image else { return };
            truth.extend(entries_of(idoc, key, path, key_type));
        });
        if cursor == 0 {
            break;
        }
    }
    let tree = ks.idx_tree(index.ns, IndexId(id)).expect("tree");
    let mut walk = OrderedCursor::from_start();
    let mut got: BTreeSet<(Vec<u8>, u64)> = BTreeSet::new();
    while let Some((key, entry_ref)) = tree.cursor_next(&mut walk) {
        got.insert((key.to_vec(), entry_ref.to_raw()));
    }
    assert_eq!(got, truth, "index {id}: loaded+caught-up tree ≠ store derivation");
}

/// Locates the first tag-0x06 block by hopping section headers.
fn find_idx_block(image: &[u8]) -> usize {
    let ns_count = u32::from_le_bytes(image[28..32].try_into().unwrap()) as usize;
    let mut at = 8 + 2 + 2 + 8 + 8 + 4 + ns_count * 4 + 4;
    loop {
        assert!(at < image.len(), "no sidecar section found");
        if image[at] == 6 {
            return at;
        }
        assert_ne!(image[at], 2, "footer reached before any sidecar section");
        let body_len = u32::from_le_bytes(image[at + 1..at + 5].try_into().unwrap()) as usize;
        at += 9 + body_len + 4;
    }
}

#[test]
fn named_sidecar_unit_boots_loads_and_catches_up() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let fs = MemFs::new();
    build_shard(&fs, 5);
    let mut ks = booted_keyspace();
    open_cell_log(fs, &mut ks, CELL, &cfg(), anchor(), now(), &census).expect("boot");
    let info = ks.idx_sidecar_info();
    assert_eq!((info.loaded, info.rebuilt, info.damaged_sections), (2, 0, 0));
    for &(id, ..) in INDEXES {
        assert_eq!(
            ks.idx_registry().cell_state(IndexId(id)),
            Some(IndexState::Ready),
            "a loaded index commits cell-Ready at end of replay"
        );
        assert!(matches!(
            ks.idx_registry().sidecar_boot(IndexId(id)),
            Some(SidecarBootDecision::Loaded { .. })
        ));
    }
    // The tail overwrites (docs 0..5 with new values) were caught up
    // in the tail — the trees equal the post-tail store, not the
    // checkpoint-time one.
    for &(id, path, key_type) in INDEXES {
        assert_tree_matches_store(&ks, id, path, key_type);
    }
}

/// Documents that expired while the node was down, five of them written
/// again since: the boot loads each index and serves no row of a document
/// that is gone (ADR-0250). At a budget of one byte every unit of the
/// reconciliation is a step of its own, and at none it is one step.
#[test]
fn a_deadline_past_at_the_boot_serves_no_row() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut steps = Vec::new();
    for budget in [u64::MAX, 1] {
        let fs = MemFs::new();
        build_dated_shard(&fs, 5, 20, anchor().unix_ms - 2_000);
        let (config, mut ks) = (cfg(), booted_keyspace());
        let census = std::rc::Rc::clone(&census);
        let mut recovery = Recovery::unpinned(fs, CELL, &config, anchor(), now(), census);
        let mut reconciling = 0;
        while recovery.step(&mut ks, budget).expect("boot") != RecoveryProgress::Complete {
            reconciling += u64::from(recovery.unit_row().phase == UnitPhase::Reconcile);
        }
        steps.push(reconciling);
        let info = ks.idx_sidecar_info();
        assert_eq!((info.loaded, info.rebuilt), (2, 0));
        // Twenty documents died, a row of each in either tree; the rows of
        // the five written again went back.
        assert_eq!((info.reconcile_refs, info.rows_removed), (20, 20 * 2));
        for &(id, path, key_type) in INDEXES {
            assert_eq!(ks.idx_registry().cell_state(IndexId(id)), Some(IndexState::Ready));
            assert_tree_matches_store(&ks, id, path, key_type);
        }
    }
    assert_eq!(steps[0], 1, "no budget, one step");
    assert!(steps[1] > 20, "VACUOUS: {} steps at one byte", steps[1]);
}

/// A boot whose clock is behind the one an index section was sealed at: a
/// document reaped before the seal can stand again without its rows, so the
/// index is rebuilt (ADR-0250 D10).
#[test]
fn a_clock_behind_the_seal_rebuilds_the_index() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let fs = MemFs::new();
    build_dated_shard(&fs, 5, 20, anchor().unix_ms + 60_000);
    let mut ks = booted_keyspace();
    open_cell_log(fs, &mut ks, CELL, &cfg(), anchor(), now(), &census).expect("boot");
    for &(id, ..) in INDEXES {
        assert_eq!(
            ks.idx_registry().sidecar_boot(IndexId(id)),
            Some(SidecarBootDecision::Rebuilt {
                reason: inf_store::SidecarRebuildReason::ClockBehind
            })
        );
        assert_eq!(tree_len(&ks, IndexId(id)), 0, "nothing of the sections is kept");
    }
}

#[test]
fn mid_sidecar_write_orphan_is_harmless_and_collected() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let fs = MemFs::new();
    let published = build_shard(&fs, 3);
    // The cut-mid-sidecar-write shape: a staging orphan truncated inside
    // its 0x06 region (a next checkpoint that never finished).
    let cut_at = find_idx_block(&published) + 20;
    let orphan_path = Path::new(SHARD).join("ckpt").join(ick_staging_file_name(2));
    let mut orphan = fs.create_meta(&orphan_path).expect("orphan");
    orphan.write_at(0, &published[..cut_at]).expect("write");
    drop(orphan);

    let mut ks = booted_keyspace();
    let (_rotor, stats, _seed) =
        open_cell_log(fs.clone(), &mut ks, CELL, &cfg(), anchor(), now(), &census).expect("boot");
    // The old unit stays authoritative and its sidecars load.
    assert_eq!(ks.idx_sidecar_info().loaded, 2, "the published unit is untouched by the orphan");
    assert!(stats.stale_files_removed >= 1, "the orphan is boot-GC'd");
    let names = fs.list_dir(&Path::new(SHARD).join("ckpt")).expect("dir");
    assert!(!names.iter().any(|n| n.ends_with(".ick.new")), "no orphan survives boot");
}

/// The reconciliation reads the documents after the log's last record
/// (ADR-0250 D9), at a boot in one step a phase and at one cut into steps of a
/// byte: the row of a delta lost to a deadline is met in the log's own life,
/// and the finish sends the boot back to its replay over a hole it lifts.
#[test]
fn the_walk_reads_the_documents_after_the_logs_last_record() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    for budget in [u64::MAX, 1] {
        let fs = MemFs::new();
        build_shaped_shard(&fs, &Shape { patched: Some(7), ..Shape::of(3) });
        continue_and_lift(&fs);
        let (config, mut ks) = (cfg(), booted_keyspace());
        let census = std::rc::Rc::clone(&census);
        let mut recovery = Recovery::unpinned(fs, CELL, &config, anchor(), now(), census);
        let (mut phases, mut walked) = (Vec::new(), 0);
        while recovery.step(&mut ks, budget).expect("boot") != RecoveryProgress::Complete {
            let phase = recovery.unit_row().phase;
            walked += u64::from(phase == UnitPhase::Reconcile);
            if phases.last() != Some(&phase) {
                phases.push(phase);
            }
        }
        // Every step of the walk after every step of the replay.
        let replayed = phases.iter().rposition(|&phase| phase == UnitPhase::Replay);
        let walk = phases.iter().position(|&phase| phase == UnitPhase::Reconcile);
        assert!(replayed.is_some() && replayed < walk, "{phases:?}");
        let finishes = phases.iter().filter(|&&phase| phase == UnitPhase::Finish).count();
        assert_eq!(finishes, 2, "VACUOUS: the boot met no hole it lifts: {phases:?}");
        assert!(budget > 1 || walked > 1, "VACUOUS: {walked} steps of the walk at one byte");
        assert_eq!(recovery.finish().stats.stale_residue_slacks, 1);
        let info = ks.idx_sidecar_info();
        assert_eq!((info.loaded, info.rebuilt), (2, 0));
        for &(id, path, key_type) in INDEXES {
            assert_eq!(ks.idx_registry().cell_state(IndexId(id)), Some(IndexState::Ready));
            assert_tree_matches_store(&ks, id, path, key_type);
        }
        assert_eq!((info.reconcile_refs, info.rows_removed), (1, 1), "the patched price of 7");
    }
}

/// A crash tears the log's last frame, at any byte of it. No boot serves its
/// records, and the loaded trees hold the rows of what the frames before it
/// leave: the row of a delta lost to a deadline goes all the same.
#[test]
fn a_torn_last_frame_leaves_the_rows_of_the_frames_before_it() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let (one, seven, again) = (key_of(1), key_of(7), doc_of(900));
    let records = [written_again(&seven, &again), dated(&one, 500)];
    let (mut torn, mut whole, mut kept) = (0, 0, 0);
    // Bound: one frame's bytes.
    let frame_bytes = loop {
        let fs = MemFs::new();
        build_shaped_shard(&fs, &Shape { patched: Some(7), ..Shape::of(3) });
        let end = date_and_patch(&fs);
        let frame = frame_at(end, &records, 1, 4);
        write_log(&fs, end, &frame[..kept]);
        let (config, mut ks) = (cfg(), booted_keyspace());
        // One boot in steps of a byte, the next in one step a phase.
        let budget = if kept % 2 == 0 { 1 } else { u64::MAX };
        let census = std::rc::Rc::clone(&census);
        let mut recovery = Recovery::unpinned(fs, CELL, &config, anchor(), now(), census);
        while recovery.step(&mut ks, budget).expect("boot") != RecoveryProgress::Complete {}
        torn += usize::from(recovery.finish().stats.torn_truncated_at.is_some());
        let info = ks.idx_sidecar_info();
        assert_eq!((info.loaded, info.rebuilt), (2, 0), "{kept} bytes");
        for &(id, path, key_type) in INDEXES {
            assert_eq!(ks.idx_registry().cell_state(IndexId(id)), Some(IndexState::Ready));
            assert_tree_matches_store(&ks, id, path, key_type);
        }
        assert_eq!((info.reconcile_refs, info.rows_removed), (1, 1), "{kept} bytes");
        let mut store = ks.ns_store_mut(NS).expect("recovered store");
        // The frame's two records, both or neither.
        let applied = store.exists(&seven, now());
        assert_ne!(store.exists(&one, now()), applied, "{kept} bytes");
        whole += u64::from(applied);
        if kept == frame.len() {
            assert!(applied, "the whole frame is replayed");
            break kept;
        }
        kept += 1;
    };
    assert_eq!(whole, 1, "a frame short of its last byte is replayed");
    assert_eq!(torn, frame_bytes - 1, "VACUOUS: a prefix that met no torn frame");
}

/// The namespace is dropped since the checkpoint and made again under its
/// name, and the new one holds the dropped one's keys: its indexes are not in
/// the file, so they are rebuilt from its own documents, and no row or image
/// of the dropped one reaches them, though each ref is the same.
#[test]
fn a_namespace_made_again_takes_no_row_of_the_one_dropped() {
    use inf_store::SidecarRebuildReason::NoSidecar;
    const AGAIN: NsId = NsId(17);
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    for budget in [u64::MAX, 1] {
        let fs = MemFs::new();
        build_dated_shard(&fs, 5, 20, anchor().unix_ms - 2_000);
        let documents: Vec<_> = (0..4).map(|i| (key_of(i), doc_of(i + 500))).collect();
        let mut records: Vec<_> = documents
            .iter()
            .map(|(key, idoc)| RecordView::DocFull {
                ns: AGAIN,
                key,
                lineage: DocLineage::FIRST,
                version: 1,
                idoc,
            })
            .collect();
        let at_unix_ms = anchor().unix_ms - 1_000;
        records.push(RecordView::ExpireAt { ns: AGAIN, at_unix_ms, key: &documents[0].0 });
        let end = own_end(&fs);
        write_log(&fs, end, &frame_at(end, &records, 1, 2));

        let ids = [IndexId(3), IndexId(4)];
        let mut catalog = catalog(AGAIN, ids[0].0);
        catalog.dropped.push(NS.0);
        let (config, mut ks) = (cfg(), keyspace_of(&catalog));
        let census = std::rc::Rc::clone(&census);
        let mut recovery = Recovery::unpinned(fs, CELL, &config, anchor(), now(), census);
        while recovery.step(&mut ks, budget).expect("boot") != RecoveryProgress::Complete {}
        let stats = recovery.finish().stats;
        // Its images and their deadlines are read, and the tail's five; none
        // is applied, and the drop explains each.
        assert_eq!((stats.ckpt_records, stats.records_skipped), (DOCS + 20, 5), "VACUOUS");
        assert_eq!(stats.records_skipped_unknown_ns, 0);

        let info = ks.idx_sidecar_info();
        assert_eq!((info.loaded, info.rebuilt, info.reconcile_refs), (0, 2, 0));
        for id in ids {
            let decision = ks.idx_registry().sidecar_boot(id);
            assert_eq!(decision, Some(SidecarBootDecision::Rebuilt { reason: NoSidecar }));
            assert_eq!(ks.idx_registry().cell_state(id), Some(IndexState::Backfilling));
            assert_eq!(ks.idx_tree(AGAIN, id).map_or(0, |tree| tree.len()), 0);
        }
        for _ in 0..64 {
            if ks.idx_backfill_tick(now(), inf_store::BackfillBudget::default()).active == 0 {
                break;
            }
        }
        for (id, &(_, path, key_type)) in ids.into_iter().zip(INDEXES) {
            assert_eq!(ks.idx_registry().cell_state(id), Some(IndexState::Ready));
            assert_tree_matches_store(&ks, id.0, path, key_type);
            assert_eq!(ks.idx_tree(AGAIN, id).map_or(0, |tree| tree.len()), 3, "three stand");
        }
    }
}

/// A log with no checkpoint loads no tree, so a document that dies in its
/// replay is noted by nobody and the boot takes no memory for it (ADR-0250
/// D9); over a checkpoint the same log's deaths are noted.
#[test]
fn a_death_in_a_log_with_no_checkpoint_is_not_noted() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    for published in [true, false] {
        let fs = MemFs::new();
        build_shaped_shard(&fs, &Shape { expired: 2, ..Shape::of(3) });
        if !published {
            fs.remove_file(&Path::new(SHARD).join("MANIFEST")).expect("unpublish");
            let file = Path::new(SHARD).join("ckpt").join(ick_file_name(1));
            fs.remove_file(&file).expect("unpublish");
        }
        let (config, mut ks) = (cfg(), booted_keyspace());
        let census = std::rc::Rc::clone(&census);
        let mut recovery = Recovery::unpinned(fs, CELL, &config, anchor(), now(), census);
        let mut held = false;
        while recovery.step(&mut ks, 1).expect("boot") != RecoveryProgress::Complete {
            held |= ks.idx_notes_held_for_tests();
        }
        assert_eq!(held, published, "a checkpoint: {published}");
        assert!(!ks.idx_notes_held_for_tests(), "the boot is over");
    }
}

#[test]
fn mid_sidecar_write_without_any_published_unit_rebuilds() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    // Nothing was ever published: only the log and the torn `.ick.new`.
    let fs = MemFs::new();
    let published = build_shard(&fs, 0);
    let ckpt_dir = Path::new(SHARD).join("ckpt");
    fs.remove_file(&Path::new(SHARD).join("MANIFEST")).expect("unpublish");
    fs.remove_file(&ckpt_dir.join(ick_file_name(1))).expect("unpublish");
    let cut_at = find_idx_block(&published) + 20;
    let mut orphan = fs.create_meta(&ckpt_dir.join(ick_staging_file_name(1))).expect("orphan");
    orphan.write_at(0, &published[..cut_at]).expect("write");
    drop(orphan);

    let mut ks = booted_keyspace();
    open_cell_log(fs, &mut ks, CELL, &cfg(), anchor(), now(), &census).expect("boot");
    let info = ks.idx_sidecar_info();
    assert_eq!(info.loaded, 0, "an unpublished torn sidecar never loads");
    assert_eq!(info.rebuilt, 2, "every declaration records its rebuild decision");
    for &(id, ..) in INDEXES {
        assert_eq!(
            ks.idx_registry().sidecar_boot(IndexId(id)),
            Some(SidecarBootDecision::Rebuilt {
                reason: inf_store::SidecarRebuildReason::NoSidecar
            })
        );
        assert_eq!(tree_len(&ks, IndexId(id)), 0, "the S05 machine owns the rebuild");
    }
}

#[test]
fn truncated_published_sidecar_unit_fail_stops() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    // The manifest named it — framing damage anywhere is corruption
    // (§8.4), sidecar sections included: a torn unit never quietly
    // serves. Sweep cut points across the file, denser near the tail
    // (where the sidecar sections and footer live).
    let fs0 = MemFs::new();
    let published = build_shard(&fs0, 2);
    let idx_at = find_idx_block(&published);
    let mut cuts: Vec<usize> = (1..published.len()).step_by(211).collect();
    cuts.extend((idx_at..published.len()).step_by(53));
    for cut in cuts {
        let fs = MemFs::new();
        build_shard(&fs, 2);
        let path = Path::new(SHARD).join("ckpt").join(ick_file_name(1));
        fs.remove_file(&path).expect("replace");
        let mut torn = fs.create_meta(&path).expect("torn");
        torn.write_at(0, &published[..cut]).expect("write");
        drop(torn);
        let mut ks = booted_keyspace();
        let err = open_cell_log(fs, &mut ks, CELL, &cfg(), anchor(), now(), &census);
        assert!(err.is_err(), "cut at {cut}/{} must fail-stop", published.len());
    }
}

#[test]
fn damaged_sidecar_body_rebuilds_one_index_and_boots() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let fs = MemFs::new();
    let published = build_shard(&fs, 2);
    // Flip one byte inside the first 0x06 body (past the 44-byte meta):
    // the section CRC catches it, the boot continues, that index
    // rebuilds, the neighbor loads (ADR-0073 D6 / ADR-0250 D4).
    let at = find_idx_block(&published) + 9 + 44 + 3;
    let path = Path::new(SHARD).join("ckpt").join(ick_file_name(1));
    let mut image = published.clone();
    image[at] ^= 0x40;
    fs.remove_file(&path).expect("replace");
    let mut damaged = fs.create_meta(&path).expect("damaged");
    damaged.write_at(0, &image).expect("write");
    drop(damaged);

    let mut ks = booted_keyspace();
    open_cell_log(fs, &mut ks, CELL, &cfg(), anchor(), now(), &census)
        .expect("body damage never refuses a boot (L2)");
    let info = ks.idx_sidecar_info();
    assert_eq!(info.damaged_sections, 1, "the damage is counted (L10)");
    assert_eq!(info.loaded + info.rebuilt, 2);
    assert!(info.rebuilt >= 1, "the damaged stream resolves as a rebuild");
    assert!(info.loaded >= 1, "one section's damage never spreads to the neighbor");
}

/// ADR-0250 D6's commit gate at the
/// recovery-driver tier: a trip during the replayed tail — planted
/// through `idx_apply_trip`, the ADR-0139 D5 post-half backstop, in the
/// first replayed bracket — turns the load into a rebuild. The cell
/// never reports `Ready` over a tree the veto says stopped tracking the
/// tail; the S05 machine rebuilds from zero. Row `degraded-tail-rebuilds`
/// in `m45.toml`.
#[test]
fn a_tail_trip_turns_the_load_into_a_rebuild() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    use inf_foundation::fault::{self, FaultSpec};
    let fs = MemFs::new();
    build_shard(&fs, 5);
    let mut ks = booted_keyspace();
    fault::arm(inf_store::fault::IDX_APPLY_TRIP, FaultSpec::Nth(1));
    let boot = open_cell_log(fs, &mut ks, CELL, &cfg(), anchor(), now(), &census);
    let fired = fault::fired(inf_store::fault::IDX_APPLY_TRIP);
    fault::disarm(inf_store::fault::IDX_APPLY_TRIP);
    boot.expect("a vetoed tree never refuses a boot (L2)");
    assert_eq!(fired, 1, "the planted trip fired once, in the replayed tail");
    // A loaded tree's stop discards every loaded tree: the trip is counted
    // at the commit, each index rebuilt for `Degraded` (below), and no
    // degrade counter moves in a replay (ADR-0223 D19).
    assert_eq!(ks.idx_counters_total().degraded_trips, 0, "a replay's trip is no degrade");

    // The commit gate: pre-fix the loaded indexes committed cell-Ready
    // with the veto set — the shape a query would answer from.
    for &(id, ..) in INDEXES {
        let id = IndexId(id);
        let state = ks.idx_registry().cell_state(id);
        let veto = ks.idx_degraded(NS, id);
        let decision = ks.idx_registry().sidecar_boot(id);
        assert_ne!(
            state,
            Some(IndexState::Ready),
            "index {} committed cell-Ready over a vetoed tree (veto {veto:?}, \
             decision {decision:?})",
            id.0
        );
        assert_eq!(
            decision,
            Some(SidecarBootDecision::Rebuilt {
                reason: inf_store::SidecarRebuildReason::Degraded
            }),
            "index {} records the veto as its rebuild reason",
            id.0
        );
        assert_eq!(veto, Some(false), "discharged into the boot-fresh state");
        assert_eq!(tree_len(&ks, id), 0, "the suspect tree is gone");
    }
    let info = ks.idx_sidecar_info();
    assert_eq!((info.loaded, info.rebuilt), (0, 2), "the fold records two rebuilds");

    // The S05 machine rebuilds from zero: the trees equal the post-tail
    // store, and the cell re-earns Ready the ordinary way.
    for _ in 0..64 {
        if ks.idx_backfill_tick(now(), inf_store::BackfillBudget::default()).active == 0 {
            break;
        }
    }
    for &(id, path, key_type) in INDEXES {
        assert_eq!(ks.idx_registry().cell_state(IndexId(id)), Some(IndexState::Ready));
        assert_eq!(ks.idx_degraded(NS, IndexId(id)), Some(false));
        assert_tree_matches_store(&ks, id, path, key_type);
    }
    ks.assert_no_removal_degraded();
    receipt::verified("idx_apply_trip", "degraded-tail-rebuilds");
}
