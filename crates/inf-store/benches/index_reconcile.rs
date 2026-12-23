#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the wall clock is the instrument, not cell code"
)]
//! The index reconciliation of a boot (ADR-0250 D9): the rows of the
//! documents that died in it out of the loaded trees, and back what the
//! documents written again since yield. The images, the sections and the
//! tail go through the boot's own path; the walk alone is timed.
//!
//! Shapes: `wide`, a row in each of four indexes a document; `deep`, one
//! index and 1,000 rows a document; `long`, 100 rows a document under string
//! keys of 1,000 bytes that share their first 980.
//!
//! Run: `taskset -c 4 cargo bench -p inf-store --bench index_reconcile`
//! Env: `INF_BENCH_SHAPE`, `INF_BENCH_DOCS`, `INF_BENCH_DEAD` (documents dead
//! at the boot in a thousand, one leg each, in order: repeat one for the
//! control). One document in five of the dead is written again by the tail.

use std::path::Path;
use std::time::Instant;

use inf_doc::JsonParser;
use inf_doc::path::compile;
use inf_foundation::time::Nanos;
use inf_log::ckpt::{IckReaderConfig, SyncIckWriter, ick_file_name, read_ick_hybrid};
use inf_log::fs::SegmentFs as _;
use inf_log::fs::mem::MemFs;
use inf_log::{
    CkptConfig, DocLineage, FsyncClass, IckIdxSidecarStep, IdxSidecarMeta, Lsn, NsId, RecordView,
    SegmentId,
};
use inf_store::{
    INDEX_KEY_ENCODING_VERSION, IndexCatalog, IndexId, IndexKeyBuf, IndexKeyType, IndexScalar,
    IndexSpec, IndexState, Keyspace, NoSpill, NsMode, NsSpec, ReconcileStep, SidecarBootDecision,
    SidecarLoader, StoreConfig, WallAnchor, drive_record, index_key_encode,
};

const NS: NsId = NsId(16);
const NOW: Nanos = Nanos(1_000_000);
const ANCHOR: WallAnchor = WallAnchor { internal_ms: 0, unix_ms: 1_000_000 };

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

/// A document's rows in one index, ascending over the documents.
struct Shape {
    paths: &'static [&'static str],
    key_type: IndexKeyType,
    rows: u64,
}

impl Shape {
    fn named(name: &str) -> (Shape, u64) {
        let shape = |paths, key_type, rows| Shape { paths, key_type, rows };
        match name {
            "wide" => (shape(&["$.a", "$.b", "$.c", "$.d"], IndexKeyType::I64, 1), 10_000_000),
            "deep" => (shape(&["$.t[*]"], IndexKeyType::I64, 1_000), 40_000),
            "long" => (shape(&["$.t[*]"], IndexKeyType::Utf8, 100), 4_000),
            other => panic!("INF_BENCH_SHAPE is wide, deep or long, not {other}"),
        }
    }

    fn text(&self, row: u64) -> String {
        format!("{:p<980}{row:020}", "")
    }

    fn document(&self, doc: u64, parser: &mut JsonParser) -> Vec<u8> {
        let rows = doc * self.rows..(doc + 1) * self.rows;
        let json = match self.key_type {
            IndexKeyType::Utf8 => {
                let rows: Vec<_> = rows.map(|row| format!("\"{}\"", self.text(row))).collect();
                format!(r#"{{"t":[{}]}}"#, rows.join(","))
            }
            _ if self.rows == 1 => format!(r#"{{"a":{doc},"b":{doc},"c":{doc},"d":{doc}}}"#),
            _ => {
                let rows: Vec<_> = rows.map(|row| row.to_string()).collect();
                format!(r#"{{"t":[{}]}}"#, rows.join(","))
            }
        };
        parser.parse(json.as_bytes()).expect("a document").to_vec()
    }

    fn encode(&self, row: u64, out: &mut IndexKeyBuf) {
        match self.key_type {
            IndexKeyType::Utf8 => {
                index_key_encode(self.key_type, IndexScalar::Utf8(&self.text(row)), out)
            }
            _ => index_key_encode(self.key_type, IndexScalar::I64(row as i64), out),
        }
        .expect("a row");
    }
}

fn key(doc: u64) -> Vec<u8> {
    format!("d:{doc:09}").into_bytes()
}

fn seeded(shape: &Shape) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut template = Keyspace::new(StoreConfig::default(), &census);
    let spec = NsSpec {
        id: NS,
        name: b"bench".to_vec(),
        mode: NsMode::Durable,
        fsync: Some(FsyncClass::Always),
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    };
    template.ns_create(spec, &census).expect("namespace");
    let index = |(at, path): (usize, &&str)| IndexSpec {
        id: IndexId(at as u32 + 1),
        generation: at as u64 + 1,
        ns: NS,
        name: format!("i{at}").into_bytes(),
        program: compile(path.as_bytes()).expect("path").as_bytes().to_vec(),
        key_type: shape.key_type,
        state: IndexState::Ready,
    };
    let entries = shape.paths.iter().enumerate().map(index).collect();
    let index = IndexCatalog { next_id: 100, next_generation: 100, entries };
    let mut ks = Keyspace::new(StoreConfig::default(), &census);
    ks.seed_catalog(&template.export_catalog(100).with_index(index), &census).expect("seed");
    ks
}

/// The sections of every index, as a checkpoint writes them.
fn sections(shape: &Shape, docs: u64, ks: &Keyspace) -> (MemFs, std::path::PathBuf) {
    let (fs, dir) = (MemFs::new(), Path::new("/ckpt"));
    fs.create_dir_all(dir).expect("directory");
    let (cfg, begin) = (CkptConfig::default(), Lsn::new(SegmentId(1), 64));
    let mut writer =
        SyncIckWriter::create_v2(fs.clone(), dir, &cfg, 0, 1, begin, &[NS.0]).expect("file");
    let mut encoded = IndexKeyBuf::new();
    for at in 0..shape.paths.len() as u64 {
        let meta = IdxSidecarMeta {
            ns: NS.0,
            index_id: at as u32 + 1,
            generation: at + 1,
            key_encoding_version: INDEX_KEY_ENCODING_VERSION,
            fixed8: shape.key_type.fixed8(),
            maint_rules: inf_store::IDX_MAINT_RULES,
        };
        for doc in 0..docs {
            let entry_ref = ks.hasher().hash(&key(doc));
            for row in doc * shape.rows..(doc + 1) * shape.rows {
                shape.encode(row, &mut encoded);
                writer.append_idx_entry(&meta, row, encoded.as_bytes(), entry_ref).expect("row");
            }
        }
        writer.append_idx_final(&meta, docs * shape.rows).expect("final");
    }
    writer.finish().expect("finish");
    (fs, dir.join(ick_file_name(1)))
}

fn leg(shape: &Shape, docs: u64, dead_per_mille: u64) {
    let (mut ks, mut parser) = (seeded(shape), JsonParser::new());
    let mut loader = SidecarLoader::open(&mut ks, NOW, ANCHOR);
    let apply = |ks: &mut Keyspace, record: &RecordView<'_>| {
        drive_record(ks, record, NOW, ANCHOR, &mut NoSpill, u64::MAX).expect("a record");
    };
    let dead = |doc: u64| (doc * 7_919) % 1_000 < dead_per_mille;
    let full = |ks: &mut Keyspace, parser: &mut JsonParser, doc: u64| {
        let (key, idoc) = (key(doc), shape.document(doc, parser));
        let (lineage, version) = (DocLineage::FIRST, 1);
        apply(ks, &RecordView::DocFull { ns: NS, key: &key, lineage, version, idoc: &idoc });
    };
    for doc in 0..docs {
        full(&mut ks, &mut parser, doc);
        if dead(doc) {
            apply(&mut ks, &RecordView::ExpireAt { ns: NS, at_unix_ms: 1, key: &key(doc) });
        }
    }
    let (fs, path) = sections(shape, docs, &ks);
    read_ick_hybrid(
        &fs,
        &path,
        IckReaderConfig::default(),
        |_| Ok::<(), ()>(()),
        |_| Ok(()),
        |_| Ok(()),
        |_| Ok(()),
        |step| {
            let IckIdxSidecarStep::Section(section) = step else { panic!("a damaged section") };
            loader.apply_section(&mut ks, &section);
            Ok(())
        },
    )
    .expect("the file");
    drop(fs);
    loader.finish_load(&mut ks);
    for doc in (0..docs).filter(|&doc| dead(doc) && doc % 5 == 0) {
        full(&mut ks, &mut parser, doc);
    }
    let (start, mut steps, mut step_max) = (Instant::now(), 0u64, 0);
    let reconciled = loop {
        let step = Instant::now();
        match loader.reconcile(&mut ks) {
            ReconcileStep::Done(reconciled) => break reconciled,
            ReconcileStep::Working { .. } => steps += 1,
        }
        step_max = step_max.max(step.elapsed().as_nanos());
    };
    let walk = start.elapsed();
    let did = reconciled.report();
    let rows = loader.commit_ready(&mut ks, reconciled);
    let served = rows.iter().all(|r| matches!(r.decision, SidecarBootDecision::Loaded { .. }));
    println!(
        "dead {dead_per_mille}/1000: {:.3} s, {} rows read, {} refs, {} taken, {} put back, \
         {} charges at {:.1} ns, {steps} units, the longest {} us, {}",
        walk.as_secs_f64(),
        did.rows_read,
        did.refs_taken,
        did.rows_taken,
        did.rows_put_back,
        did.charges,
        walk.as_nanos() as f64 / did.charges.max(1) as f64,
        step_max / 1_000,
        if served { "loaded" } else { "stopped at a bound" }
    );
}

fn main() {
    let name = env("INF_BENCH_SHAPE", "wide");
    let (shape, docs) = Shape::named(&name);
    let docs = env("INF_BENCH_DOCS", &docs.to_string()).parse().expect("INF_BENCH_DOCS");
    println!("{name}: {docs} documents, {} rows", docs * shape.rows * shape.paths.len() as u64);
    for dead in env("INF_BENCH_DEAD", "0 10 50 0 10").split_whitespace() {
        leg(&shape, docs, dead.parse().expect("INF_BENCH_DEAD"));
    }
}
