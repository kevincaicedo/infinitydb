//! M3-S17 fuzzy-overlap boot test (ADR-0043 R1/R2): a checkpoint may
//! contain a newer document image than an early tail delta, or omit a key
//! whose later delete it observed. Recovery counts both skips and reaches
//! the same canonical state/version as live execution.
#![allow(
    clippy::disallowed_methods,
    reason = "test target: its fixtures' own MANIFEST (ADR-0221 D5)"
)]
#![cfg(feature = "doc")]

use std::path::{Path, PathBuf};

use inf_doc::apply::{ApplyOp, Number};
use inf_doc::path::compile;
use inf_doc::{JsonParser, encode_apply_op};
use inf_foundation::KeyHasher;
use inf_foundation::time::Nanos;
use inf_log::ckpt::SyncIckWriter;
use inf_log::fs::mem::MemFs;
use inf_log::fs::{SegmentFile, SegmentFs};
use inf_log::{
    CkptConfig, DocLineage, FRAME_HEADER_LEN, FrameBuilder, FrameLayout, FrameStamp, FsyncClass,
    LogGeometry, Lsn, Manifest, MutationEffect, NsId, RecordView, SegmentConfig, SegmentId,
    StagingConfig, StagingRing, create_cell_dirs, segment_file_name, write_manifest,
};
use inf_server::{DurableConfig, open_cell_log};
use inf_store::{Keyspace, NsMode, NsSpec, ReplayFindings, StoreConfig, WallAnchor};

const NS: NsId = NsId(16);
const NOW: Nanos = Nanos::from_millis(1);
const ANCHOR: WallAnchor = WallAnchor { internal_ms: 0, unix_ms: 0 };
const LINEAGE_1: DocLineage = DocLineage::FIRST;
const LINEAGE_2: DocLineage = match DocLineage::new(2) {
    Some(lineage) => lineage,
    None => unreachable!(),
};

fn config() -> DurableConfig {
    DurableConfig {
        data_dir: PathBuf::from("data"),
        // A quarter of the segment: two frames and a block fit it (ADR-0221 D3).
        geometry: LogGeometry::new(
            StagingConfig::with_capacity(16 << 10),
            SegmentConfig { segment_bytes: 1 << 16, ..Default::default() },
        )
        .expect("the fixture's log geometry"),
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

fn keyspace() -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    ks.ns_create(
        NsSpec {
            id: NS,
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
    .expect("namespace");
    ks
}

#[test]
fn fuzzy_checkpoint_overlap_counts_stale_and_missing_deltas() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let fs = MemFs::new();
    let cfg = config();
    let dirs = create_cell_dirs(&fs, Path::new("data/shard-0")).expect("dirs");
    let mut rotor =
        inf_log::SegmentRotor::create_fresh(fs.clone(), dirs.log, cfg.geometry).expect("rotor");
    let mut ring = StagingRing::new(cfg.geometry);

    let marker = ring.stage(&MutationEffect::CkptBegin { ckpt_id: 1 }).expect("marker");
    let lease = ring.flush_into(&mut rotor, 0).expect("flush").expect("marker frame");
    let begin_lsn = lease.lsn_of(marker);
    ring.release(lease);

    // The fuzzy walker saw key `a` after its first delta (version 2), and
    // saw key `b` after a later delete, so `b` is absent from the image.
    let checkpoint_a = JsonParser::new().parse(br#"{"n":2}"#).expect("fixture");
    let mut writer =
        SyncIckWriter::create(fs.clone(), &dirs.ckpt, &cfg.ckpt, 0, 1, begin_lsn, &[NS.0])
            .expect("ick");
    writer
        .append(&RecordView::DocFull {
            ns: NS,
            key: b"a",
            lineage: LINEAGE_1,
            version: 2,
            idoc: &checkpoint_a,
        })
        .expect("doc full");
    // Key `c` was deleted and recreated after an old tail delta. The
    // walker captured the new incarnation, so replay must skip that old
    // delta even when its u24 version could collide.
    let checkpoint_c = JsonParser::new().parse(br#"{"other":true}"#).expect("fixture");
    writer
        .append(&RecordView::DocFull {
            ns: NS,
            key: b"c",
            lineage: LINEAGE_2,
            version: 1,
            idoc: &checkpoint_c,
        })
        .expect("recreated doc full");
    writer.finish().expect("publish ick");

    let program = compile(b"$.n").expect("path");
    let mut operand = Vec::new();
    let opcode = encode_apply_op(&ApplyOp::NumIncrBy(Number::I64(1)), &mut operand) as u8;
    let stale = MutationEffect::DocDelta {
        ns: NS,
        key: b"a",
        lineage: LINEAGE_1,
        base_version: 1,
        match_count: 1,
        post_len: checkpoint_a.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    let apply = MutationEffect::DocDelta {
        ns: NS,
        key: b"a",
        lineage: LINEAGE_1,
        base_version: 2,
        match_count: 1,
        post_len: checkpoint_a.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    let missing = MutationEffect::DocDelta {
        ns: NS,
        key: b"b",
        lineage: LINEAGE_1,
        base_version: 1,
        match_count: 1,
        post_len: checkpoint_a.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    for effect in [stale, apply, missing, MutationEffect::Delete { ns: NS, key: b"b" }] {
        ring.stage(&effect).expect("tail record");
    }
    let old_c = MutationEffect::DocDelta {
        ns: NS,
        key: b"c",
        lineage: LINEAGE_1,
        base_version: 4,
        match_count: 1,
        post_len: checkpoint_a.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    ring.stage(&old_c).expect("old-incarnation delta");
    ring.stage(&MutationEffect::Delete { ns: NS, key: b"c" }).expect("recreate delete");
    ring.stage(&MutationEffect::DocFull {
        ns: NS,
        key: b"c",
        lineage: LINEAGE_2,
        version: 1,
        idoc: &checkpoint_c,
    })
    .expect("recreate full");
    let lease = ring.flush_into(&mut rotor, 0).expect("flush").expect("tail frame");
    ring.release(lease);

    write_manifest(
        &fs,
        Path::new("data/shard-0"),
        &Manifest {
            ckpt_id: 1,
            begin_lsn,
            segments: vec![SegmentId(0)],
            tiers: Vec::new(),
            key_hash_id: KeyHasher::default().identity(),
        },
    )
    .expect("manifest");
    drop(rotor);

    let mut recovered = keyspace();
    let (_rotor, stats, _manifest) =
        open_cell_log(fs, &mut recovered, 0, &cfg, ANCHOR, NOW, &census).expect("boot recovery");
    assert_eq!(stats.doc_deltas_skipped_stale, 2);
    assert_eq!(stats.doc_deltas_skipped_missing, 1);

    let mut store = recovered.ns_store_mut(NS).expect("namespace");
    let read = store.json_get(b"a", NOW).unwrap().unwrap();
    assert_eq!(read.version, 3);
    let want = JsonParser::new().parse(br#"{"n":3}"#).expect("fixture");
    assert_eq!(store.json_freeze(b"a", NOW).unwrap().unwrap(), want);
    assert!(store.json_get(b"b", NOW).unwrap().is_none());
    assert_eq!(store.json_freeze(b"c", NOW).unwrap().unwrap(), checkpoint_c);
}

/// The log lives of ADR-0043 A1.3 and A1.4 are the frames' epochs, and the
/// checkpoint's is its begin marker's, not that of an earlier life whose
/// frames share the floor segment. In the checkpoint's life a delta behind an
/// image is one the image holds; in a later one it is a write lost. A delta
/// one version ahead of a dated image is an earlier build's in a later life.
#[test]
fn a_boot_reads_its_deltas_by_the_epoch_of_their_frames() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let fs = MemFs::new();
    let cfg = config();
    let dirs = create_cell_dirs(&fs, Path::new("data/shard-0")).expect("dirs");
    let mut rotor =
        inf_log::SegmentRotor::create_fresh(fs.clone(), dirs.log, cfg.geometry).expect("rotor");
    let mut life = |epoch: u32, effects: &[MutationEffect<'_>]| {
        let mut ring = StagingRing::new(cfg.geometry);
        ring.set_frame_epoch(epoch);
        let staged = effects.iter().map(|effect| ring.stage(effect).expect("record"));
        let first = staged.collect::<Vec<_>>()[0];
        let lease = ring.flush_into(&mut rotor, 0).expect("flush").expect("a frame");
        let lsn = lease.lsn_of(first);
        ring.release(lease);
        lsn
    };

    let document = JsonParser::new().parse(br#"{"n":2}"#).expect("fixture");
    let program = compile(b"$.n").expect("path");
    let mut operand = Vec::new();
    let opcode = encode_apply_op(&ApplyOp::NumIncrBy(Number::I64(1)), &mut operand) as u8;
    let delta = |key, base_version| MutationEffect::DocDelta {
        ns: NS,
        key,
        lineage: LINEAGE_1,
        base_version,
        match_count: 1,
        post_len: document.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    life(1, &[MutationEffect::Delete { ns: NS, key: b"before" }]);
    // The walk saw `held` after its delta, which the marker's life logged.
    let marker = MutationEffect::CkptBegin { ckpt_id: 1 };
    let begin_lsn = life(2, &[marker, delta(b"held", 1)]);
    life(3, &[delta(b"dated", 3), delta(b"lost", 1)]);

    let mut writer =
        SyncIckWriter::create(fs.clone(), &dirs.ckpt, &cfg.ckpt, 0, 1, begin_lsn, &[NS.0])
            .expect("ick");
    for key in [&b"held"[..], b"dated", b"lost"] {
        let image =
            RecordView::DocFull { ns: NS, key, lineage: LINEAGE_1, version: 2, idoc: &document };
        writer.append(&image).expect("image");
        if key == b"dated" {
            let deadline = RecordView::ExpireAt { ns: NS, at_unix_ms: 3_600_000, key };
            writer.append(&deadline).expect("deadline");
        }
    }
    writer.finish().expect("publish ick");
    let manifest = Manifest {
        ckpt_id: 1,
        begin_lsn,
        segments: vec![SegmentId(0)],
        tiers: Vec::new(),
        key_hash_id: KeyHasher::default().identity(),
    };
    write_manifest(&fs, Path::new("data/shard-0"), &manifest).expect("manifest");
    drop(rotor);

    let mut recovered = keyspace();
    let (_rotor, stats, _manifest) =
        open_cell_log(fs, &mut recovered, 0, &cfg, ANCHOR, NOW, &census).expect("boot recovery");
    assert_eq!((stats.doc_deltas_skipped_stale, stats.doc_deltas_skipped_missing), (1, 0));
    let wanted = ReplayFindings {
        rebased_docs: 1,
        dropped_deltas: 1,
        read_keys: vec![b"dated".to_vec()],
        dropped_keys: vec![b"lost".to_vec()],
        ..ReplayFindings::default()
    };
    assert_eq!(*recovered.replay_findings(), wanted);
    let mut store = recovered.ns_store_mut(NS).expect("namespace");
    let versions = [&b"held"[..], b"dated", b"lost"]
        .map(|key| store.json_get(key, NOW).unwrap().expect("live").version);
    assert_eq!(versions, [2, 4, 2]);
}

/// Frames placed by hand in preallocated segments: the lives and offsets no
/// one writer leaves together.
struct Placed {
    fs: MemFs,
    log: PathBuf,
}

impl Placed {
    fn new(segments: u32) -> Placed {
        let fs = MemFs::new();
        let log = create_cell_dirs(&fs, Path::new("data/shard-0")).expect("dirs").log;
        for segment in (0..segments).map(SegmentId) {
            let path = log.join(segment_file_name(segment));
            fs.create_segment(&path, 1 << 16).expect("a segment");
        }
        Placed { fs, log }
    }

    fn write(&self, at: Lsn, bytes: &[u8]) -> u32 {
        let path = self.log.join(segment_file_name(at.segment));
        let mut file = self.fs.open_write(&path).expect("open");
        file.write_at(u64::from(at.offset), bytes).expect("write");
        at.offset + bytes.len() as u32
    }

    /// The first frame of log life `epoch`, at `at`; returns its end.
    fn first_of(&self, epoch: u32, at: Lsn, records: &[RecordView<'_>]) -> u32 {
        let mut frame = FrameBuilder::new();
        for record in records {
            frame.append(record);
        }
        let first = Lsn::new(at.segment, at.offset + FRAME_HEADER_LEN as u32);
        let stamp = FrameStamp { epoch, seq: 1, covered_lsn: 0 };
        self.write(at, frame.finalize(first, stamp, FrameLayout::Packed))
    }

    /// A format-v1 frame, which has no stamp (ADR-0031 D2), in segment 0.
    fn unstamped(&self, offset: u32, record: &RecordView<'_>) -> u32 {
        let mut body = Vec::new();
        record.encode_into(&mut body);
        let mut frame = b"IFR1".to_vec();
        for word in [20 + body.len() as u32 + 4, 1, 0, offset + 20] {
            frame.extend_from_slice(&word.to_le_bytes());
        }
        frame.extend_from_slice(&body);
        frame.extend_from_slice(&inf_simd::crc32c(&frame).to_le_bytes());
        self.write(Lsn::new(SegmentId(0), offset), &frame)
    }

    fn boot(self) -> (Keyspace, inf_server::RecoverStats) {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = keyspace();
        let (_rotor, stats, _manifest) =
            open_cell_log(self.fs, &mut ks, 0, &config(), ANCHOR, NOW, &census)
                .expect("a healthy log boots");
        (ks, stats)
    }
}

/// Every frame's life is read against the checkpoint's, wherever its begin
/// marker stands: first in its segment, between two lives, or last, the later
/// life opening the next segment at a lower offset (ADR-0043 A1.2). A wrong
/// life refuses a healthy log or calls a delta the image holds a loss.
#[test]
fn every_frame_has_its_life_wherever_the_begin_marker_stands() {
    let document = JsonParser::new().parse(br#"{"n":2}"#).expect("fixture").to_vec();
    let program = compile(b"$.n").expect("path");
    let mut operand = Vec::new();
    let by = ApplyOp::NumIncrBy(Number::I64(1));
    let opcode = encode_apply_op(&by, &mut operand) as u8;
    let lineage = LINEAGE_1;
    let delta = |key, base_version| RecordView::DocDelta {
        ns: NS,
        key,
        lineage,
        base_version,
        match_count: 1,
        post_len: document.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    // An earlier life's frame stands before the marker's or does not; the
    // later life opens the next segment or does not.
    for (name, before, next) in
        [("first", false, false), ("between", true, false), ("last", true, true)]
    {
        let log = Placed::new(1 + u32::from(next));
        let mut at = Lsn::new(SegmentId(0), 0);
        if before {
            let filler = RecordView::StringPostImage { ns: NS, key: b"f", value: &[b'x'; 900] };
            at.offset = log.first_of(1, at, &[filler]);
        }
        let begin_lsn = Lsn::new(at.segment, at.offset + FRAME_HEADER_LEN as u32);
        // The walk imaged `held` behind its delta, which the marker's life logged.
        let marker = RecordView::CkptBegin { ns: NsId(0), ckpt_id: 1 };
        at.offset = log.first_of(2, at, &[marker, delta(b"held", 1), delta(b"own", 2)]);
        if next {
            at = Lsn::new(SegmentId(1), 0);
        }
        // An earlier build's next life: one ahead of its dated image, and one
        // on a document whose first patch it had dropped.
        log.first_of(3, at, &[delta(b"rebased", 3), delta(b"own", 3), delta(b"lost", 1)]);

        let fs = log.fs.clone();
        let dirs = create_cell_dirs(&fs, Path::new("data/shard-0")).expect("dirs");
        let ckpt = config().ckpt;
        let mut writer =
            SyncIckWriter::create(fs.clone(), &dirs.ckpt, &ckpt, 0, 1, begin_lsn, &[NS.0])
                .expect("ick");
        for key in [&b"held"[..], b"own", b"rebased", b"lost"] {
            let image = RecordView::DocFull { ns: NS, key, lineage, version: 2, idoc: &document };
            writer.append(&image).expect("image");
            let at_unix_ms = 4_000_000_000_000;
            writer.append(&RecordView::ExpireAt { ns: NS, at_unix_ms, key }).expect("deadline");
        }
        writer.finish().expect("publish ick");
        let manifest = Manifest {
            ckpt_id: 1,
            begin_lsn,
            segments: (0..=at.segment.0).map(SegmentId).collect(),
            tiers: Vec::new(),
            key_hash_id: KeyHasher::default().identity(),
        };
        write_manifest(&fs, Path::new("data/shard-0"), &manifest).expect("manifest");

        let (mut ks, stats) = log.boot();
        assert_eq!(stats.doc_deltas_skipped_stale, 1, "{name}");
        let said = ks.replay_findings().clone();
        assert_eq!((said.rebased_docs, said.merged_docs), (1, 1), "{name}");
        assert_eq!((said.unfit_deltas, said.dropped_deltas), (0, 1), "{name}");
        assert_eq!(said.dropped_keys, [b"lost"], "{name}");
        let mut store = ks.ns_store_mut(NS).expect("namespace");
        let served = [&b"held"[..], b"own", b"rebased", b"lost"].map(|key| {
            let bytes = store.json_freeze(key, NOW).expect("readable").expect("live");
            let doc = inf_doc::TapeDoc::from_validated_bytes(&bytes);
            let mut text = Vec::new();
            inf_doc::serialize_canonical_into(&doc, &mut text);
            String::from_utf8(text).expect("text")
        });
        let wanted = [r#"{"n":2}"#, r#"{"n":4}"#, r#"{"n":3}"#, r#"{"n":2}"#];
        assert_eq!(served, wanted, "{name}");
    }
}

/// A frame with no stamp is of the log's first life, never a checkpoint's: a
/// delta behind a document it wrote is a loss said (ADR-0043 A1.4). No build
/// wrote a document in one; the reading holds without that.
#[test]
fn a_document_in_an_unstamped_frame_is_no_checkpoints() {
    let document = JsonParser::new().parse(br#"{"n":2}"#).expect("fixture").to_vec();
    let program = compile(b"$.n").expect("path");
    let (key, lineage) = (&b"k"[..], LINEAGE_1);
    let mut operand = Vec::new();
    let op = ApplyOp::Toggle;
    let opcode = encode_apply_op(&op, &mut operand) as u8;
    let log = Placed::new(1);
    let at = log
        .unstamped(0, &RecordView::DocFull { ns: NS, key, lineage, version: 2, idoc: &document });
    log.unstamped(
        at,
        &RecordView::DocDelta {
            ns: NS,
            key,
            lineage,
            base_version: 1,
            match_count: 1,
            post_len: 1,
            opcode,
            program: program.as_bytes(),
            operand: &operand,
        },
    );

    let (ks, stats) = log.boot();
    assert_eq!(stats.doc_deltas_skipped_stale, 0);
    let said = ks.replay_findings();
    assert_eq!((said.dropped_deltas, &said.dropped_keys[..]), (1, &[b"k".to_vec()][..]));
}
