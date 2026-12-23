//! ADR-0250's invariant at the store: at the commit of a loaded tree it
//! holds the rows of the documents physically in the store, no more (SC2)
//! and no fewer (SC3), whatever died in the boot. A live node writes a log
//! and a checkpoint whose marks fall anywhere in it; a boot replays both on
//! clocks of its own, the expiry wheel firing at any of its steps. The oracle
//! is each tree made again from the store by evaluating every document.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "test target: each call starts its own entry meter, not cell code"
)]
#![cfg(feature = "doc")]

use std::collections::BTreeSet;
use std::path::Path;
use std::rc::Rc;

use inf_doc::apply::{ApplyOp, Number, apply};
use inf_doc::path::{EntryMeter, EvalLimits, compile, eval};
use inf_doc::{CanonicalDoc, HEADER_LEN, JsonParser, PathProgram, TapeDoc, encode_apply_op};
use inf_foundation::time::Nanos;
use inf_log::ckpt::{IckReaderConfig, SyncIckWriter, ick_file_name, read_ick_hybrid};
use inf_log::fs::SegmentFs as _;
use inf_log::fs::mem::MemFs;
use inf_log::{
    CkptConfig, FsyncClass, IckIdxSidecarStep, IdxSidecarMeta, Lsn, NsId, RecordView, SegmentId,
    decode_record,
};
use inf_store::{
    AttachState, BackfillBudget, CheckpointImage, DeathRun, ExpireCond, ExpiryBudget,
    INDEX_KEY_ENCODING_VERSION, IndexId, IndexKeyBuf, IndexKeyType, IndexScalar, IndexSpec,
    IndexState, InternalDeadline, JsonLogDecision, JsonScalarPatch, JsonSetOptions, KeyHasher,
    Keyspace, LogFullImage, NoSpill, NsMode, NsSpec, OrderedCursor, SetOptions, SidecarBootRow,
    SidecarLoader, StoreConfig, StoreMut, WalkCursor, WallAnchor, drive_record, index_key_encode,
};
use proptest::prelude::*;

/// Two stores, walked one at a time.
const STORES: [NsId; 2] = [NsId(16), NsId(17)];
/// Two indexes a store: one row a document, and several.
const PATHS: [(&str, IndexKeyType); 2] =
    [("$.n", IndexKeyType::I64), ("$.t[*]", IndexKeyType::Utf8)];
/// The live node's internal clock reads Unix milliseconds.
const LIVE: WallAnchor = WallAnchor { internal_ms: 0, unix_ms: 0 };
const ORIGIN_MS: u64 = 1_000;

/// Keys 0 and 1 share one ref (forced aliases, `collision-oracle`), 2 and 3
/// have their own.
const KEYS: usize = 4;

fn key(id: usize) -> Vec<u8> {
    if id >= 2 {
        return format!("k:{id}").into_bytes();
    }
    let mut key = inf_store::COLLISION_KEY_PREFIX.to_vec();
    key.extend_from_slice(&0x9E37_79B9_7F4A_7C15u64.to_le_bytes());
    key.extend_from_slice(&7u64.to_le_bytes());
    key.extend_from_slice(&[b'a' + id as u8; 16]);
    key
}

fn index_of(store: usize, path: usize) -> IndexId {
    IndexId((store * PATHS.len() + path + 1) as u32)
}

fn json(text: &str) -> Vec<u8> {
    JsonParser::new().parse(text.as_bytes()).expect("fixture").to_vec()
}

/// The padding makes a patch's delta shorter than its document's image, so
/// the cadence logs the delta.
fn document(n: i64, tags: &str) -> Vec<u8> {
    let tags: Vec<String> = tags.chars().map(|tag| format!("\"{tag}\"")).collect();
    json(&format!(r#"{{"n":{n},"t":[{}],"pad":"{}"}}"#, tags.join(","), "p".repeat(300)))
}

fn census() -> Rc<inf_foundation::bounded::CapCensus> {
    inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0
}

/// A cell of two durable stores with their indexes converged and served.
fn live_keyspace() -> Keyspace {
    let census = census();
    let mut ks = Keyspace::new(StoreConfig::default(), &census);
    for (at, ns) in STORES.into_iter().enumerate() {
        let spec = NsSpec {
            id: ns,
            name: format!("docs-{at}").into_bytes(),
            mode: NsMode::Durable,
            fsync: Some(FsyncClass::Always),
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: None,
        };
        ks.ns_create(spec, &census).expect("namespace");
        for (path, &(text, key_type)) in PATHS.iter().enumerate() {
            let id = index_of(at, path);
            let program = compile(text.as_bytes()).expect("path").as_bytes().to_vec();
            ks.idx_create(IndexSpec {
                id,
                generation: u64::from(id.0),
                ns,
                name: format!("idx-{}", id.0).into_bytes(),
                program,
                key_type,
                state: IndexState::Declared,
            })
            .expect("declare");
        }
    }
    converge(&mut ks, Nanos::from_millis(ORIGIN_MS));
    ks
}

fn converge(ks: &mut Keyspace, now: Nanos) {
    for _ in 0..64 {
        if ks.idx_backfill_tick(now, BackfillBudget::default()).active == 0 {
            return;
        }
    }
    panic!("the backfill did not converge in 64 ticks");
}

fn wheel(ks: &mut Keyspace, now: Nanos) {
    ks.expire_tick(now, ExpiryBudget::default(), &mut DeathRun::new());
}

// ---- the oracle ------------------------------------------------------------

type Rows = BTreeSet<(Vec<u8>, u64)>;

/// Every pair the documents physically in the store yield: read at the
/// clock's origin, where no record is past its deadline, so a record that
/// nothing has reaped is among them.
fn owed(ks: &mut Keyspace, ns: NsId, (path, key_type): (&str, IndexKeyType)) -> Rows {
    let program = compile(path.as_bytes()).expect("path");
    let mut store = ks.ns_store_mut(ns).expect("registered");
    let (mut keys, mut cursor) = (Vec::new(), 0u64);
    loop {
        cursor = store.scan(cursor, 512, Nanos(0), |key| keys.push(key.to_vec()));
        if cursor == 0 {
            break;
        }
    }
    let mut rows = Rows::new();
    for key in &keys {
        let Ok(Some(read)) = store.json_get(key, Nanos(0)) else { continue };
        let mut meter = EntryMeter::new();
        let found = eval(&program, read.root, &EvalLimits::default(), &mut meter).expect("small");
        let mut encoded = IndexKeyBuf::new();
        for &value in found.values() {
            let mut text = Vec::new();
            let scalar = match value {
                inf_doc::MatchValue::I64(n) => IndexScalar::I64(n),
                inf_doc::MatchValue::Str(s) => {
                    s.copy_into(&mut text, &mut meter).expect("small");
                    IndexScalar::Utf8(std::str::from_utf8(&text).expect("a document's text"))
                }
                _ => continue,
            };
            if index_key_encode(key_type, scalar, &mut encoded).is_ok() {
                rows.insert((encoded.as_bytes().to_vec(), KeyHasher::default().hash(key)));
            }
        }
    }
    rows
}

fn held(ks: &Keyspace, ns: NsId, id: IndexId) -> Rows {
    let tree = ks.idx_tree(ns, id).expect("tree");
    let (mut rows, mut cursor) = (Rows::new(), OrderedCursor::from_start());
    while let Some((key, entry_ref)) = tree.cursor_next(&mut cursor) {
        rows.insert((key.to_vec(), entry_ref.to_raw()));
    }
    rows
}

/// SC2 and SC3 of each committed tree, judged apart; a tree that did not
/// commit holds nothing.
fn faults(ks: &mut Keyspace) -> Vec<String> {
    let mut faults = Vec::new();
    for (at, ns) in STORES.into_iter().enumerate() {
        for (path, &shape) in PATHS.iter().enumerate() {
            let id = index_of(at, path);
            let tree = held(ks, ns, id);
            if ks.idx_phase(ns, id) != Some(AttachState::Converged) {
                if !tree.is_empty() {
                    faults.push(format!("index {}: rows and not converged", id.0));
                }
                continue;
            }
            let owed = owed(ks, ns, shape);
            let (stale, missing) = (&tree - &owed, &owed - &tree);
            if !stale.is_empty() {
                faults.push(format!("SC2, index {}: stale {stale:02x?}", id.0));
            }
            if !missing.is_empty() {
                faults.push(format!("SC3, index {}: missing {missing:02x?}", id.0));
            }
        }
    }
    faults
}

// ---- the live node ---------------------------------------------------------

/// One write of the sidecar phase: rows that joined one section, and the
/// clock when it was sealed.
#[derive(Clone, Debug)]
struct Leaf {
    store: usize,
    path: usize,
    ordinal: u64,
    rows: Vec<(Vec<u8>, u64)>,
    /// The index's whole count, on its last section.
    total: Option<u64>,
    opened_ms: u64,
    sealed_ms: u64,
}

/// A checkpoint being written, or one published.
#[derive(Clone, Default)]
struct File {
    /// The log position its record walk began at.
    begin: usize,
    images: Vec<Vec<u8>>,
    leaves: Vec<Leaf>,
    /// The log position it was published at: the log's end is not before it.
    published: usize,
}

/// Where the writer of a checkpoint stands.
struct Writer {
    file: File,
    store: usize,
    walk: Option<WalkCursor>,
    path: usize,
    cursor: OrderedCursor,
    emitted: u64,
    open: Option<Leaf>,
}

struct Node {
    ks: Keyspace,
    now_ms: u64,
    log: Vec<Vec<u8>>,
    writer: Option<Writer>,
    file: Option<File>,
}

type Value = (u64, u32, Vec<u8>);

fn full_of(decision: JsonLogDecision) -> (Value, Option<u64>) {
    let JsonLogDecision::Full { lineage, version, idoc, expire_at_ms } = decision else {
        panic!("a full image: {decision:?}")
    };
    ((lineage.get(), version, idoc), expire_at_ms)
}

impl Node {
    fn new() -> Node {
        let (ks, log) = (live_keyspace(), Vec::new());
        Node { ks, now_ms: ORIGIN_MS, log, writer: None, file: None }
    }

    fn now(&self) -> Nanos {
        Nanos::from_millis(self.now_ms)
    }

    fn stage(&mut self, record: &RecordView<'_>) {
        let mut bytes = Vec::new();
        record.encode_into(&mut bytes);
        self.log.push(bytes);
    }

    /// A write as its command runs it: bracketed, the guard held around it.
    fn write<R>(
        &mut self,
        ns: NsId,
        key: &[u8],
        mutate: impl FnOnce(&mut StoreMut<'_>, Nanos) -> R,
    ) -> R {
        let now = self.now();
        self.ks.idx_bracket_enter(ns).expect("the guard is free");
        let bracket = self.ks.idx_bracket_begin(ns, &[key], None).expect("small documents");
        let result = mutate(&mut self.ks.ns_store_mut(ns).expect("registered"), now);
        self.ks.idx_bracket_commit(ns, bracket);
        self.ks.idx_bracket_exit(ns);
        result
    }

    fn stage_document(&mut self, ns: NsId, key: &[u8], value: Value, deadline: Option<u64>) {
        let (lineage, version, idoc) = value;
        let lineage = inf_log::DocLineage::new(lineage).expect("nonzero");
        self.stage(&RecordView::DocFull { ns, key, lineage, version, idoc: &idoc });
        if let Some(at_unix_ms) = deadline {
            self.stage(&RecordView::ExpireAt { ns, at_unix_ms, key });
        }
    }

    /// The post-image of `key`, or its delete.
    fn stage_image(&mut self, ns: NsId, key: &[u8]) {
        let now = self.now();
        let mut store = self.ks.ns_store_mut(ns).expect("registered");
        match store.log_full_image(key, now) {
            Some(LogFullImage::JsonDoc(decision)) => {
                let (value, deadline) = full_of(decision);
                self.stage_document(ns, key, value, deadline);
            }
            Some(LogFullImage::String(image)) => {
                let value = image.value.to_vec();
                self.stage(&RecordView::StringPostImage { ns, key, value: &value });
            }
            None => self.stage(&RecordView::Delete { ns, key }),
        }
    }

    fn set_document(&mut self, ns: NsId, key: &[u8], idoc: &[u8]) {
        let document = CanonicalDoc::validate(idoc).expect("canonical");
        // A string at the key refuses the document.
        let set = self.write(ns, key, |store, now| {
            store.json_set(key, &document, JsonSetOptions::default(), now)
        });
        if set.is_ok() {
            self.stage_image(ns, key);
        }
    }

    /// One path mutation as the server runs it: the in-place lane, else the
    /// planner and a replacement; logged as a delta, or as the full image the
    /// cadence puts in its place.
    fn patch(&mut self, ns: NsId, key: &[u8], path: &str, op: &ApplyOp<'_>) {
        let program = compile(path.as_bytes()).expect("path");
        let patched = self.write(ns, key, |store, now| {
            match store.json_patch_scalar(key, &program, op, now) {
                Ok(Some(JsonScalarPatch::Number(_) | JsonScalarPatch::Toggled(_))) => true,
                Ok(Some(JsonScalarPatch::Unsupported(_))) => {
                    let bytes = store.json_freeze(key, now).expect("a document").expect("live");
                    let doc = TapeDoc::from_validated_bytes(&bytes);
                    let limits = EvalLimits { max_matches: store.doc_max_path_matches() };
                    let bound = store.doc_limits();
                    apply(&doc, &program, op, &limits, bound, &mut EntryMeter::new())
                        .ok()
                        .and_then(|outcome| outcome.document)
                        .is_some_and(|next| store.json_replace(key, &next, now).expect("replaced"))
                }
                _ => false,
            }
        });
        if patched {
            self.stage_delta(ns, key, &program, op);
        }
    }

    fn stage_delta(&mut self, ns: NsId, key: &[u8], program: &PathProgram, op: &ApplyOp<'_>) {
        let mut operand = Vec::new();
        let opcode = encode_apply_op(op, &mut operand) as u8;
        let now = self.now();
        let decision = self
            .ks
            .ns_store_mut(ns)
            .expect("registered")
            .json_log_delta_decision(key, 48 + operand.len(), operand.len(), now)
            .expect("the patched document is live");
        let JsonLogDecision::Delta { lineage, base_version, post_len } = decision else {
            let (value, deadline) = full_of(decision);
            return self.stage_document(ns, key, value, deadline);
        };
        self.stage(&RecordView::DocDelta {
            ns,
            key,
            lineage,
            base_version,
            match_count: 1,
            post_len,
            opcode,
            program: program.as_bytes(),
            operand: &operand,
        });
    }

    fn step(&mut self, step: &Step) {
        match *step {
            Step::Set(store, id, n, tags) => {
                self.set_document(STORES[store], &key(id), &document(i64::from(n), tags));
            }
            Step::Add(store, id, by) => {
                let op = ApplyOp::NumIncrBy(Number::I64(i64::from(by)));
                self.patch(STORES[store], &key(id), "$.n", &op);
            }
            Step::Push(store, id, tag) => {
                let elements = json(&format!(r#"["{tag}"]"#))[HEADER_LEN..].to_vec();
                let op = ApplyOp::ArrAppend { elements: &elements };
                self.patch(STORES[store], &key(id), "$.t", &op);
            }
            Step::Expire(store, id, after_ms) => {
                let at = Nanos::from_millis(self.now_ms + u64::from(after_ms));
                let (ns, key) = (STORES[store], key(id));
                let dated = self.write(ns, &key, |s, now| {
                    s.expire(&key, Some(InternalDeadline::At(at)), ExpireCond::Always, now)
                });
                if dated {
                    self.stage_image(ns, &key);
                }
            }
            Step::Delete(store, id) => {
                let (ns, key) = (STORES[store], key(id));
                if self.write(ns, &key, |s, now| s.del(&key, now)) {
                    self.stage(&RecordView::Delete { ns, key: &key });
                }
            }
            Step::Text(store, id) => {
                let (ns, key) = (STORES[store], key(id));
                self.write(ns, &key, |s, now| s.set(&key, b"text", SetOptions::default(), now))
                    .expect("set");
                self.stage_image(ns, &key);
            }
            Step::Wait(ms) => self.now_ms += u64::from(ms),
            Step::Wheel => {
                let now = self.now();
                wheel(&mut self.ks, now);
            }
            Step::Begin => {
                self.writer.get_or_insert_with(|| Writer {
                    file: File { begin: self.log.len(), ..File::default() },
                    store: 0,
                    walk: Some(WalkCursor::START),
                    path: 0,
                    cursor: OrderedCursor::from_start(),
                    emitted: 0,
                    open: None,
                });
            }
            Step::Images(count) => self.write_images(count),
            Step::Rows(count) => self.write_rows(count),
            Step::Seal => {
                let now_ms = self.now_ms;
                if let Some(writer) = self.writer.as_mut() {
                    writer.seal(now_ms, None);
                }
            }
        }
    }

    /// A slice of the record walk, each record's image with its deadline.
    fn write_images(&mut self, count: usize) {
        let now = self.now();
        let Some(writer) = self.writer.as_mut() else { return };
        let Some(at) = writer.walk.as_mut() else { return };
        let ns = STORES[writer.store];
        let images = &mut writer.file.images;
        let mut store = self.ks.ns_store_mut(ns).expect("registered");
        let done =
            store.scan_checkpoint_images_bounded(at, count.max(1), now, |key, image, deadline| {
                let mut stage = |record: RecordView<'_>| {
                    let mut bytes = Vec::new();
                    record.encode_into(&mut bytes);
                    images.push(bytes);
                };
                match image {
                    CheckpointImage::String(value) => {
                        stage(RecordView::StringPostImage { ns, key, value });
                    }
                    CheckpointImage::JsonDoc { lineage, version, idoc } => {
                        stage(RecordView::DocFull { ns, key, lineage, version, idoc });
                    }
                }
                if let Some(at_unix_ms) = deadline {
                    stage(RecordView::ExpireAt { ns, at_unix_ms, key });
                }
                true
            });
        if done {
            writer.store += 1;
            writer.walk = (writer.store < STORES.len()).then_some(WalkCursor::START);
            if writer.walk.is_none() {
                writer.store = 0;
            }
        }
    }

    /// A slice of the sidecar phase: up to `count` rows into the open
    /// section, sealed with its index's last row.
    fn write_rows(&mut self, count: u32) {
        let (now_ms, log_end) = (self.now_ms, self.log.len());
        let Some(writer) = self.writer.as_mut().filter(|w| w.walk.is_none()) else { return };
        let (store, path) = (writer.store, writer.path);
        let open = writer.open.get_or_insert(Leaf {
            store,
            path,
            ordinal: writer.emitted,
            rows: Vec::new(),
            total: None,
            opened_ms: now_ms,
            sealed_ms: 0,
        });
        let count = count.max(1);
        let pulled = self.ks.idx_sidecar_emit(
            STORES[store],
            index_of(store, path),
            &mut writer.cursor,
            count,
            |key, entry_ref| open.rows.push((key.to_vec(), entry_ref)),
        );
        writer.emitted += u64::from(pulled);
        if pulled == count {
            return;
        }
        writer.seal(now_ms, Some(writer.emitted));
        (writer.cursor, writer.emitted) = (OrderedCursor::from_start(), 0);
        writer.path += 1;
        if writer.path < PATHS.len() {
            return;
        }
        (writer.path, writer.store) = (0, store + 1);
        if writer.store == STORES.len() {
            let mut file = self.writer.take().expect("the writer that just ended").file;
            file.published = log_end;
            self.file = Some(file);
        }
    }

    /// The checkpoint under way, written to its end with nothing between.
    fn publish(&mut self) {
        self.step(&Step::Begin);
        while self.writer.is_some() {
            self.write_images(usize::MAX);
            self.write_rows(u32::MAX);
        }
    }
}

impl Writer {
    fn seal(&mut self, now_ms: u64, total: Option<u64>) {
        if let Some(mut leaf) = self.open.take() {
            (leaf.sealed_ms, leaf.total) = (now_ms, total);
            self.file.leaves.push(leaf);
        }
    }
}

/// What the live node does, a checkpoint's marks among it.
#[derive(Clone, Debug)]
enum Step {
    Set(usize, usize, i8, &'static str),
    Add(usize, usize, i8),
    Push(usize, usize, char),
    Expire(usize, usize, u8),
    Delete(usize, usize),
    Text(usize, usize),
    Wait(u8),
    Wheel,
    Begin,
    Images(usize),
    Rows(u32),
    Seal,
}

// ---- the boot --------------------------------------------------------------

/// A boot of what a history left: its clocks and where its wheel fires.
#[derive(Clone, Debug)]
struct Boot {
    /// Replay's one clock, from the live node's last reading.
    clock_ms: i16,
    /// The internal clock starts at the boot, or runs with Unix time.
    fresh_origin: bool,
    /// Before the boot's step `i`, the running clock moves by this many
    /// milliseconds and the wheel fires; `None`, neither. Read in a circle.
    wheel: Vec<Option<u8>>,
}

impl Boot {
    fn at(clock_ms: i16) -> Boot {
        Boot { clock_ms, fresh_origin: true, wheel: vec![None] }
    }
}

/// A boot under way: replay's clock is fixed, the running one moves.
struct Booting<'a> {
    ks: Keyspace,
    boot: &'a Boot,
    anchor: WallAnchor,
    /// Replay's.
    now: Nanos,
    running: Nanos,
    steps: usize,
}

impl Booting<'_> {
    /// The wheel may fire before each step of a boot.
    fn tick(&mut self) {
        let fires = self.boot.wheel[self.steps % self.boot.wheel.len()];
        self.steps += 1;
        if let Some(ms) = fires {
            self.running.0 += u64::from(ms) * 1_000_000;
            wheel(&mut self.ks, self.running);
        }
    }

    fn replay(&mut self, bytes: &[u8]) {
        self.tick();
        let (record, _) = decode_record(bytes).expect("a staged record");
        drive_record(&mut self.ks, &record, self.now, self.anchor, &mut NoSpill, u64::MAX)
            .unwrap_or_else(|refusal| panic!("the boot refused {record:?}: {refusal:?}"));
    }
}

/// The file's sections, as the engine's writer frames them.
fn sections_of(file: &File) -> (MemFs, std::path::PathBuf) {
    let (fs, dir) = (MemFs::new(), Path::new("/ckpt"));
    fs.create_dir_all(dir).expect("directory");
    let begin = Lsn::new(SegmentId(1), 64);
    let cfg = CkptConfig { section_bytes: 1 << 16, ..CkptConfig::default() };
    let named = STORES.map(|ns| ns.0);
    let mut writer =
        SyncIckWriter::create_v2(fs.clone(), dir, &cfg, 0, 1, begin, &named).expect("create");
    for leaf in &file.leaves {
        let id = index_of(leaf.store, leaf.path);
        let meta = IdxSidecarMeta {
            ns: STORES[leaf.store].0,
            index_id: id.0,
            generation: u64::from(id.0),
            key_encoding_version: INDEX_KEY_ENCODING_VERSION,
            fixed8: PATHS[leaf.path].1.fixed8(),
            maint_rules: inf_store::IDX_MAINT_RULES,
        };
        for (at, (key, entry_ref)) in leaf.rows.iter().enumerate() {
            let ordinal = leaf.ordinal + at as u64;
            writer.append_idx_entry(&meta, ordinal, key, *entry_ref).expect("entry");
        }
        if let Some(total) = leaf.total {
            writer.append_idx_final(&meta, total).expect("final");
        }
    }
    writer.finish().expect("finish");
    (fs, dir.join(ick_file_name(1)))
}

/// Boots `node`'s file and log, and judges each tree at its commit, after
/// the rebuilds the boot asked, and once every dated document has died.
fn boot(node: &Node, boot: &Boot) -> (Vec<SidecarBootRow>, Result<(), String>) {
    let none = File::default();
    let file = node.file.as_ref().unwrap_or(&none);
    let unix_ms = node.now_ms.saturating_add_signed(i64::from(boot.clock_ms));
    let (anchor, now) = if boot.fresh_origin {
        (WallAnchor { internal_ms: 0, unix_ms: unix_ms - 1 }, Nanos::from_millis(1))
    } else {
        (LIVE, Nanos::from_millis(unix_ms))
    };
    let census = census();
    let mut ks = Keyspace::new(StoreConfig::default(), &census);
    let entries = node.ks.idx_registry().iter().cloned().collect();
    let index = inf_store::IndexCatalog { next_id: 100, next_generation: 100, entries };
    ks.seed_catalog(&node.ks.export_catalog(100).with_index(index), &census).expect("seed");
    let mut booting = Booting { ks, boot, anchor, now, running: now, steps: 0 };
    let mut loader = SidecarLoader::default();
    for image in &file.images {
        booting.replay(image);
    }
    let (fs, path) = sections_of(file);
    let shared = std::cell::RefCell::new(&mut booting);
    read_ick_hybrid(
        &fs,
        &path,
        IckReaderConfig::default(),
        |_| Ok::<(), ()>(()),
        |_| Ok(()),
        |_| Ok(()),
        |_| Ok(()),
        |step| {
            let mut booting = shared.borrow_mut();
            booting.tick();
            let IckIdxSidecarStep::Section(section) = step else { panic!("a whole section") };
            loader.apply_section(&mut booting.ks, &section);
            Ok(())
        },
    )
    .expect("the file loads");
    booting.tick();
    loader.finish_load(&mut booting.ks);
    for record in &node.log[file.begin..] {
        booting.replay(record);
    }
    booting.tick();
    let rows = loader.commit_ready(&mut booting.ks);
    (rows, judge(booting))
}

fn judge(booting: Booting<'_>) -> Result<(), String> {
    let Booting { mut ks, running, .. } = booting;
    let after = |when: &str, faults: Vec<String>| match faults.is_empty() {
        true => Ok(()),
        false => Err(format!("{when}: {faults:#?}")),
    };
    after("at the commit", faults(&mut ks))?;
    converge(&mut ks, running);
    after("the rebuilds done", faults(&mut ks))?;
    let late = Nanos(running.0 + 3_600_000_000_000);
    for _ in 0..64 {
        wheel(&mut ks, late);
    }
    after("every deadline past", faults(&mut ks))
}

// ---- the named histories ---------------------------------------------------

/// The histories that always run, each with the boot that meets it.
fn histories() -> Vec<(&'static str, Vec<Step>, Boot)> {
    let set = |n, tags| Step::Set(0, 2, n, tags);
    let cut = || vec![Step::Begin, Step::Images(9), Step::Images(9)];
    let rows = || vec![Step::Rows(9); 4];
    let of = |parts: Vec<Vec<Step>>| parts.concat();
    let reaped = vec![Step::Wait(20), Step::Wheel];
    vec![
        (
            "its image is past its deadline",
            of(vec![vec![set(7, "a"), Step::Expire(0, 2, 10)], cut(), rows()]),
            Boot::at(50),
        ),
        (
            "the image, then a full image in the tail",
            of(vec![
                vec![set(7, "a"), Step::Expire(0, 2, 10)],
                cut(),
                rows(),
                vec![Step::Delete(0, 2), set(9, "b")],
            ]),
            Boot::at(50),
        ),
        (
            "the image, then a delta before the cut",
            of(vec![
                vec![set(7, "a"), Step::Expire(0, 2, 10)],
                cut(),
                vec![Step::Add(0, 2, 5), Step::Push(0, 2, 'c')],
                rows(),
            ]),
            Boot::at(50),
        ),
        (
            "created, dated and patched in the tail, the file cut after",
            of(vec![
                cut(),
                vec![set(7, "a"), Step::Expire(0, 2, 10)],
                vec![Step::Add(0, 2, 5), Step::Push(0, 2, 'c')],
                rows(),
            ]),
            Boot::at(50),
        ),
        (
            "imaged undated, then dated and patched before the cut",
            of(vec![
                vec![set(7, "a")],
                cut(),
                vec![Step::Expire(0, 2, 10), Step::Add(0, 2, 5), Step::Push(0, 2, 'c')],
                rows(),
            ]),
            Boot::at(50),
        ),
        (
            "the wheel reaps it between its image and its rows",
            of(vec![vec![set(7, "a"), Step::Expire(0, 2, 10)], cut(), rows()]),
            Boot { wheel: vec![None, None, Some(40)], ..Boot::at(0) },
        ),
        (
            "reaped live before the cut, and the clock set back",
            of(vec![vec![set(7, "a"), Step::Expire(0, 2, 10)], cut(), reaped, rows()]),
            Boot::at(-15),
        ),
    ]
}

/// Falsifier 1's named histories: each boots to trees that hold the rows of
/// the documents that stand, and no other.
#[test]
fn each_named_history_boots_to_the_documents_rows() {
    let mut red = Vec::new();
    for (name, steps, clocks) in histories() {
        let mut node = Node::new();
        steps.iter().for_each(|step| node.step(step));
        assert!(node.file.is_some(), "{name}: the checkpoint was published");
        for fresh_origin in [true, false] {
            let (_, verdict) = boot(&node, &Boot { fresh_origin, ..clocks.clone() });
            if let Err(fault) = verdict {
                red.push(format!("{name}, a fresh origin {fresh_origin}: {fault}"));
            }
        }
    }
    assert!(red.is_empty(), "{} red: {}", red.len(), red.join("\n"));
}

// ---- the draws -------------------------------------------------------------

fn step() -> impl Strategy<Value = Step> {
    let (store, id) = (|| 0..STORES.len(), || 0..KEYS);
    let tags = prop::sample::select(vec!["", "a", "ab", "bcd"]);
    prop_oneof![
        5 => (store(), id(), 0i8..4, tags).prop_map(|(s, k, n, t)| Step::Set(s, k, n, t)),
        4 => (store(), id(), 1i8..4).prop_map(|(s, k, by)| Step::Add(s, k, by)),
        4 => (store(), id(), prop::char::range('a', 'd')).prop_map(|(s, k, t)| Step::Push(s, k, t)),
        6 => (store(), id(), 1u8..60).prop_map(|(s, k, ms)| Step::Expire(s, k, ms)),
        1 => (store(), id()).prop_map(|(s, k)| Step::Delete(s, k)),
        1 => (store(), id()).prop_map(|(s, k)| Step::Text(s, k)),
        3 => (1u8..40).prop_map(Step::Wait),
        2 => Just(Step::Wheel),
        2 => Just(Step::Begin),
        5 => (1usize..5).prop_map(Step::Images),
        5 => (1u32..8).prop_map(Step::Rows),
        2 => Just(Step::Seal),
    ]
}

fn clocks() -> impl Strategy<Value = Boot> {
    let wheel = prop::collection::vec(prop::option::weighted(0.4, 0u8..30), 1..24);
    (-60i16..90, any::<bool>(), wheel).prop_map(|(clock_ms, fresh_origin, wheel)| Boot {
        clock_ms,
        fresh_origin,
        wheel,
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2_000, ..ProptestConfig::default() })]

    /// SC1 at every boot clock: the marks of the file, replay's clock, the
    /// running clock and the wheel's firings are drawn apart from each other.
    #[test]
    fn a_loaded_tree_equals_the_documents_at_every_boot_clock(
        before in prop::collection::vec(step(), 0..30),
        during in prop::collection::vec(step(), 0..40),
        tail in prop::collection::vec(step(), 0..10),
        clocks in clocks(),
    ) {
        let mut node = Node::new();
        before.iter().chain([&Step::Begin]).chain(&during).for_each(|step| node.step(step));
        if node.writer.is_some() || node.file.is_none() {
            node.publish();
        }
        tail.iter().for_each(|step| node.step(step));
        let (_, verdict) = boot(&node, &clocks);
        prop_assert!(verdict.is_ok(), "{}", verdict.unwrap_err());
    }
}
