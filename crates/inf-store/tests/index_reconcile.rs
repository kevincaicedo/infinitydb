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
    INDEX_KEY_ENCODING_VERSION, IndexId, IndexKeyBuf, IndexKeyType, IndexReplay, IndexScalar,
    IndexSpec, IndexState, InternalDeadline, JsonLogDecision, JsonScalarPatch, JsonSetOptions,
    KeyHasher, Keyspace, LogFullImage, NoSpill, NsMode, NsSpec, OrderedCursor, ReconcileBounds,
    ReconcileReport, ReconcileStep, SetOptions, SidecarBootDecision, SidecarBootRow, SidecarLoader,
    SidecarRebuildReason, StoreConfig, StoreMut, WalkCursor, WallAnchor, drive_record,
    index_key_encode,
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

/// Ids from here on share one ref, another than 0's and 1's.
const FAMILY: usize = 100;

fn key(id: usize) -> Vec<u8> {
    if (2..FAMILY).contains(&id) {
        return format!("k:{id}").into_bytes();
    }
    let member = if id >= FAMILY { id - FAMILY } else { id };
    let mut key = inf_store::COLLISION_KEY_PREFIX.to_vec();
    key.extend_from_slice(&0x9E37_79B9_7F4A_7C15u64.to_le_bytes());
    key.extend_from_slice(&(id / FAMILY).to_le_bytes());
    key.extend_from_slice(&[b'a' + member as u8; 16]);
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
    let (mut rows, mut cursor) = (Rows::new(), OrderedCursor::from_start());
    // No record and no section made the store: it holds no tree.
    let Some(tree) = ks.idx_tree(ns, id) else { return rows };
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
    /// The life that stages, as its frames' epoch says.
    life: u32,
    log: Vec<(u32, Vec<u8>)>,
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
        Node { ks, now_ms: ORIGIN_MS, life: 1, log, writer: None, file: None }
    }

    fn now(&self) -> Nanos {
        Nanos::from_millis(self.now_ms)
    }

    fn stage(&mut self, record: &RecordView<'_>) {
        let mut bytes = Vec::new();
        record.encode_into(&mut bytes);
        self.log.push((self.life, bytes));
    }

    /// A write as its command runs it: bracketed, the guard held around it.
    fn write<R>(
        &mut self,
        ns: NsId,
        keys: &[&[u8]],
        mutate: impl FnOnce(&mut StoreMut<'_>, Nanos) -> R,
    ) -> R {
        let now = self.now();
        self.ks.idx_bracket_enter(ns).expect("the guard is free");
        let bracket = self.ks.idx_bracket_begin(ns, keys, None).expect("small documents");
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
        match store.log_full_image(key, None, now) {
            Some(LogFullImage::JsonDoc(decision)) => {
                let (value, deadline) = full_of(decision);
                self.stage_document(ns, key, value, deadline);
            }
            Some(LogFullImage::String(image)) => {
                let value = image.value.to_vec();
                self.stage(&RecordView::StringPostImage { ns, key, value: &value });
            }
            Some(LogFullImage::NotCarried) => unreachable!("no value was carried"),
            None => self.stage(&RecordView::Delete { ns, key }),
        }
    }

    fn set_document(&mut self, ns: NsId, key: &[u8], idoc: &[u8]) {
        let document = CanonicalDoc::validate(idoc).expect("canonical");
        // A string at the key refuses the document.
        let set = self.write(ns, &[key], |store, now| {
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
        let patched = self.write(ns, &[key], |store, now| {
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
                let dated = self.write(ns, &[&key], |s, now| {
                    s.expire(&key, Some(InternalDeadline::At(at)), ExpireCond::Always, now)
                });
                if dated {
                    self.stage_image(ns, &key);
                }
            }
            Step::Delete(store, id) => {
                let (ns, key) = (STORES[store], key(id));
                if self.write(ns, &[&key], |s, now| s.del(&key, now)) {
                    self.stage(&RecordView::Delete { ns, key: &key });
                }
            }
            Step::Rename(store, from, to) => {
                let (ns, source, target) = (STORES[store], key(from), key(to));
                let moved =
                    self.write(ns, &[&source, &target], |s, now| s.rename(&source, &target, now));
                // One key named twice is a write of nothing.
                if moved.expect("under the store's bounds") && from != to {
                    self.stage(&RecordView::Delete { ns, key: &source });
                    self.stage_image(ns, &target);
                }
            }
            Step::Text(store, id) => {
                let (ns, key) = (STORES[store], key(id));
                self.write(ns, &[&key], |s, now| s.set(&key, b"text", SetOptions::default(), now))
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
    /// The value and its deadline, whole, to another key of the store.
    Rename(usize, usize, usize),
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
    /// Bounds and filter bits other than the shipped ones.
    narrow: Option<(ReconcileBounds, Option<u32>)>,
    /// The matches a path may have in a document, where the boot's
    /// configuration lowers them.
    matches: Option<u32>,
    /// The stores stand before the boot opens, or its first record makes each.
    met: bool,
    /// The store dropped at the first unit that holds a table.
    dropped: Option<usize>,
}

impl Boot {
    fn at(clock_ms: i16) -> Boot {
        Boot {
            clock_ms,
            fresh_origin: true,
            wheel: vec![None],
            narrow: None,
            matches: None,
            met: false,
            dropped: None,
        }
    }
}

/// Units of one row over a filter of 64 bits, so that refs nobody noted are
/// taken too: `refs` a store and `charges` a cell at most.
fn narrow(refs: u64, charges: u64) -> Option<(ReconcileBounds, Option<u32>)> {
    Some((ReconcileBounds { refs, charges, run_rows: 1 }, Some(6)))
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
        // The clock moves behind the section's first row, to its seal.
        writer.at_wall(if leaf.rows.is_empty() { leaf.sealed_ms } else { leaf.opened_ms });
        for (at, (key, entry_ref)) in leaf.rows.iter().enumerate() {
            let ordinal = leaf.ordinal + at as u64;
            writer.append_idx_entry(&meta, ordinal, key, *entry_ref).expect("entry");
            writer.at_wall(leaf.sealed_ms);
        }
        if let Some(total) = leaf.total {
            writer.append_idx_final(&meta, total).expect("final");
        }
    }
    writer.finish().expect("finish");
    (fs, dir.join(ick_file_name(1)))
}

/// What a unit of the walk reads at most: its table's 4,096 slots, or 256
/// rows of these short keys.
const UNIT_BYTES_MAX: u64 = 8 * 4_096;

/// What a boot decided, what its walk did, and SC2 with SC3.
struct Booted {
    rows: Vec<SidecarBootRow>,
    report: ReconcileReport,
    /// Documents of ADR-0043 A1's three readings.
    findings: (u64, u64, u64),
    verdict: Result<(), String>,
    /// The bytes its units of the walk passed.
    bytes: u64,
    /// The memory the reconciliation held after the log's last record and
    /// after each unit.
    held: Vec<u64>,
}

/// Boots `node`'s file and log, and judges each tree at its commit, after
/// the rebuilds the boot asked, and once every dated document has died.
fn boot(node: &Node, boot: &Boot) -> Booted {
    let none = File::default();
    let file = node.file.as_ref().unwrap_or(&none);
    let unix_ms = node.now_ms.saturating_add_signed(i64::from(boot.clock_ms));
    let (anchor, now) = if boot.fresh_origin {
        (WallAnchor { internal_ms: 0, unix_ms: unix_ms - 1 }, Nanos::from_millis(1))
    } else {
        (LIVE, Nanos::from_millis(unix_ms))
    };
    let census = census();
    let shipped = StoreConfig::default();
    let doc_max_path_matches = boot.matches.unwrap_or(shipped.doc_max_path_matches);
    let mut ks = Keyspace::new(StoreConfig { doc_max_path_matches, ..shipped }, &census);
    let entries = node.ks.idx_registry().iter().cloned().collect();
    let index = inf_store::IndexCatalog { next_id: 100, next_generation: 100, entries };
    ks.seed_catalog(&node.ks.export_catalog(100).with_index(index), &census).expect("seed");
    if boot.met {
        for ns in STORES {
            let _ = ks.ns_store_mut(ns).expect("registered");
        }
    }
    let mut booting = Booting { ks, boot, anchor, now, running: now, steps: 0 };
    let mut loader = SidecarLoader::open(&mut booting.ks, now, anchor);
    if let Some((bounds, bits)) = boot.narrow {
        loader.reconcile_for_tests(&booting.ks, bounds, bits);
    }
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
    // The begin marker heads the tail, in the checkpoint's own life.
    booting.ks.replay_frame(1);
    for (life, record) in &node.log[file.begin..] {
        booting.ks.replay_frame(*life);
        booting.replay(record);
    }
    let (mut bytes, mut charges, mut held) = (0, 0, Vec::new());
    let mut dropped = false;
    let reconciled = loop {
        held.push(booting.ks.idx_boot_scratch_for_tests());
        // The cell's figure holds it, beside what an idle cell keeps.
        let scratch = booting.ks.report().doc_scratch_bytes;
        let idle = scratch - held[held.len() - 1];
        assert!(idle < 1 << 19, "{idle} bytes of scratch beside {held:?}");
        booting.tick();
        match loader.reconcile(&mut booting.ks) {
            ReconcileStep::Working { bytes: passed, charges: spent } => {
                assert!(passed <= UNIT_BYTES_MAX, "a unit of {passed} bytes");
                (bytes, charges) = (bytes + passed, charges + spent);
                let walked = booting.ks.idx_boot_scratch_for_tests();
                if let Some(store) = boot.dropped.filter(|_| walked > held[0] && !dropped) {
                    let name = format!("docs-{store}");
                    booting.ks.ns_drop_uncataloged(name.as_bytes()).expect("dropped");
                    dropped = true;
                }
            }
            ReconcileStep::Done(reconciled) => break reconciled,
        }
    };
    assert_eq!(charges, reconciled.report().charges, "the units' charges");
    // A row's ref is eight bytes, beside its key: no row is read for free.
    assert!(bytes > 8 * reconciled.report().rows_read || bytes == 0, "{bytes} bytes read");
    assert_eq!(bytes == 0, reconciled.report().rows_read == 0, "{bytes} bytes read");
    booting.tick();
    let report = reconciled.report();
    let found = booting.ks.replay_findings();
    let findings = (found.rebased_docs, found.merged_docs, found.unfit_deltas);
    assert_eq!(dropped, boot.dropped.is_some(), "VACUOUS: no table was held");
    let rows = loader.commit_ready(&mut booting.ks, reconciled);
    assert_eq!(booting.ks.idx_boot_scratch_for_tests(), 0, "held past the commit");
    Booted { rows, report, findings, verdict: judge(booting), bytes, held }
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
    // Past the commit no store is in a boot, and a death notes nothing.
    assert!(!ks.idx_notes_held_for_tests(), "the filter outlives its boot");
    assert_eq!(STORES.map(|ns| ks.idx_replay_for_tests(ns)), [IndexReplay::Off; 2]);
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
            // The key it moves to is imaged live, and written whole with a
            // deadline by a command that is no write of a document.
            "moved over an imaged document with its deadline, the file cut after",
            of(vec![
                vec![Step::Set(0, 3, 1, "b"), set(7, "a"), Step::Expire(0, 2, 10)],
                cut(),
                vec![Step::Rename(0, 2, 3), Step::Add(0, 3, 5)],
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
            of(vec![vec![set(7, "a"), Step::Expire(0, 2, 10)], cut(), reaped.clone(), rows()]),
            Boot::at(-15),
        ),
        (
            // The boot's clock is past the first row and before the deadline.
            "reaped live while a section was open, and the clock set back",
            of(vec![
                vec![Step::Set(0, 3, 1, "a"), set(7, "a"), Step::Expire(0, 2, 10)],
                cut(),
                vec![Step::Rows(1)],
                reaped.clone(),
                rows(),
            ]),
            Boot::at(-15),
        ),
        (
            // The wheel runs past the cut before the document's image is
            // read; replay, whose clock is set back, lets it stand.
            "reaped live before the cut, which only the running clock is past",
            of(vec![vec![set(7, "a"), Step::Expire(0, 2, 10)], cut(), reaped, rows()]),
            Boot { wheel: [vec![Some(40)], vec![None; 63]].concat(), ..Boot::at(-15) },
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
            for narrow in [None, narrow(u64::MAX, u64::MAX)] {
                let booted = boot(&node, &Boot { fresh_origin, narrow, ..clocks.clone() });
                if let Err(fault) = booted.verdict {
                    let filter = if narrow.is_some() { "narrow" } else { "shipped" };
                    red.push(format!(
                        "{name}, a fresh origin {fresh_origin}, the filter {filter}: {fault}"
                    ));
                    continue;
                }
                // A clock set back discards; every other history loads.
                let decided = reasons(&booted);
                let behind = decided.contains(&Some(SidecarRebuildReason::ClockBehind));
                let as_owed = if clocks.clock_ms < 0 { behind } else { decided == [None; 4] };
                assert!(as_owed, "{name}: {decided:?}");
            }
        }
    }
    assert!(red.is_empty(), "{} red: {}", red.len(), red.join("\n"));
}

fn play(steps: &[Step]) -> Node {
    let mut node = Node::new();
    steps.iter().for_each(|step| node.step(step));
    node
}

fn reasons(booted: &Booted) -> Vec<Option<SidecarRebuildReason>> {
    let reason = |row: &SidecarBootRow| match row.decision {
        SidecarBootDecision::Loaded { .. } => None,
        SidecarBootDecision::Rebuilt { reason } => Some(reason),
    };
    booted.rows.iter().map(reason).collect()
}

/// A file of this build, its tail continued by an earlier build that had
/// dropped a patch (ADR-0043 A1.3): its deltas name the versions and lengths
/// of documents that build held, and replay makes others of them. The rows
/// are the documents' that replay makes, whether they stand or die.
#[test]
fn a_tail_an_earlier_build_continued_leaves_the_documents_rows() {
    // The shape, whether life 1 patched the document behind its image, and
    // life 2's delta: its path, and the versions it names past the image's.
    let shapes = [
        ("a deadline counted as a version", false, "$.n", 1, (1, 0, 0)),
        ("a patch dropped, the next applied", true, "$.n", 1, (0, 1, 0)),
        ("a patch dropped, the next unfit", true, "$.gone", 1, (0, 1, 1)),
    ];
    for (name, patched, path, past, findings) in shapes {
        let mut steps = vec![Step::Set(0, 2, 7, "a"), Step::Expire(0, 2, 200), Step::Begin];
        steps.extend([Step::Images(9), Step::Images(9)]);
        steps.extend(vec![Step::Rows(9); 4]);
        if patched {
            steps.push(Step::Add(0, 2, 100));
        }
        let mut node = play(&steps);
        let image = node.file.as_ref().expect("published").images[0].clone();
        let (record, _) = decode_record(&image).expect("staged");
        let RecordView::DocFull { ns, key, lineage, version, idoc } = record else {
            panic!("the document's image: {record:?}")
        };
        let program = compile(path.as_bytes()).expect("path");
        let mut operand = Vec::new();
        let opcode = encode_apply_op(&ApplyOp::NumIncrBy(Number::I64(1)), &mut operand) as u8;
        node.life = 2;
        node.stage(&RecordView::DocDelta {
            ns,
            key,
            lineage,
            base_version: version + past,
            match_count: 1,
            post_len: idoc.len() as u32,
            opcode,
            program: program.as_bytes(),
            operand: &operand,
        });
        for clock_ms in [0, 300] {
            let booted = boot(&node, &Boot::at(clock_ms));
            assert_eq!(booted.verdict, Ok(()), "{name}, {clock_ms} ms on");
            if clock_ms == 0 {
                assert_eq!(booted.findings, findings, "VACUOUS: {name}");
            }
            assert_eq!(reasons(&booted), [None; 4], "{name}");
        }
    }
}

/// A dead document's ref can be a live one's: the row both held stays, the
/// row the dead one held alone goes, and every member that stands gets its
/// own rows back.
#[test]
fn a_dead_document_leaves_its_live_aliases_their_rows() {
    let cut = [Step::Begin, Step::Images(9), Step::Images(9)];
    let rows = vec![Step::Rows(9); 4];
    // The living alias holds the dead one's value, or another.
    for (alias, gone) in [(7, 0), (8, 1)] {
        let mut steps = vec![Step::Set(0, 0, 7, "a"), Step::Expire(0, 0, 10)];
        steps.push(Step::Set(0, 1, alias, "a"));
        steps.extend(cut.iter().chain(&rows).cloned());
        let booted = boot(&play(&steps), &Boot::at(50));
        assert_eq!(booted.verdict, Ok(()), "the alias holds {alias}");
        let ReconcileReport { refs_taken, rows_taken, rows_put_back, .. } = booted.report;
        assert_eq!(refs_taken, 1);
        assert_eq!(rows_taken - rows_put_back, gone, "the alias holds {alias}");
    }
    // Two living members of a ref the narrow filter takes for a dead one.
    let mut steps = vec![Step::Set(0, 0, 1, "ab"), Step::Set(0, 1, 2, "bc")];
    steps.extend([Step::Set(1, 0, 3, "a"), Step::Expire(1, 0, 10)]);
    steps.extend(cut.iter().chain(&rows).cloned());
    let booted = boot(&play(&steps), &Boot { narrow: narrow(99, 9_999), ..Boot::at(50) });
    assert_eq!(booted.verdict, Ok(()), "both members stand");
    assert_eq!((booted.report.refs_taken, booted.report.rows_put_back), (2, 5));
}

/// An index whose rows the file lacks is rebuilt, and the walk passes it by
/// to the trees that loaded; a store the images never named is made by the
/// tail, and serves as any other.
#[test]
fn a_tree_that_did_not_load_is_no_part_of_the_walk() {
    use SidecarRebuildReason::NoSidecar;
    let mut steps = vec![Step::Set(0, 0, 7, "ab"), Step::Expire(0, 0, 10), Step::Set(0, 1, 8, "b")];
    steps.extend([Step::Begin, Step::Images(9), Step::Images(9)]);
    steps.extend(vec![Step::Rows(9); 4]);
    steps.extend([Step::Set(1, 2, 5, "c"), Step::Expire(1, 2, 200), Step::Set(1, 3, 6, "d")]);
    let mut node = play(&steps);
    let file = node.file.as_mut().expect("published");
    file.leaves.retain(|leaf| (leaf.store, leaf.path) == (0, 1));
    let booted = boot(&node, &Boot::at(50));
    assert_eq!(booted.verdict, Ok(()));
    let absent = Some(NoSidecar);
    assert_eq!(reasons(&booted), [absent, None, absent, absent]);
    let ReconcileReport { refs_taken, rows_taken, rows_put_back, .. } = booted.report;
    assert_eq!((refs_taken, rows_taken, rows_put_back), (1, 2, 1));
}

/// A table of more slots than one unit reads is drained whole, and each unit
/// says what it read.
#[test]
fn a_table_past_one_unit_gives_every_ref_its_rows_back() {
    let mut node = Node::new();
    let tags: Vec<String> = (0..2_100).map(|tag| format!("\"{tag:04}\"")).collect();
    node.set_document(STORES[0], &key(2), &json(&format!(r#"{{"n":1,"t":[{}]}}"#, tags.join(","))));
    for step in [Step::Set(0, 0, 7, "a"), Step::Expire(0, 0, 10), Step::Set(0, 1, 8, "a")] {
        node.step(&step);
    }
    node.publish();
    let booted = boot(&node, &Boot::at(50));
    assert_eq!(booted.verdict, Ok(()));
    assert_eq!(reasons(&booted), [None; 4]);
    let ReconcileReport { rows_read, refs_taken, rows_put_back, .. } = booted.report;
    assert_eq!((rows_read, refs_taken, rows_put_back), (2_104, 1, 2));
    // Its 4,206 slots at the least, and no row of fewer than nine bytes.
    assert!(booted.bytes >= 8 * 4_206 + 9 * rows_read, "{} bytes", booted.bytes);
}

/// A document that stands but has more rows than this boot's configuration
/// lets one have cannot be given its own back: its store is rebuilt.
#[test]
fn a_document_past_its_matches_commits_no_tree_of_its_store() {
    use SidecarRebuildReason::Unreconciled;
    let mut steps = vec![Step::Set(0, 0, 7, "a"), Step::Expire(0, 0, 10)];
    steps.extend([Step::Set(0, 1, 8, "abcde"), Step::Set(1, 2, 1, "a")]);
    steps.extend([Step::Begin, Step::Images(9), Step::Images(9)]);
    steps.extend(vec![Step::Rows(9); 4]);
    let node = play(&steps);
    let with = |matches| reasons(&boot(&node, &Boot { matches: Some(matches), ..Boot::at(50) }));
    assert_eq!(with(5), [None; 4], "five are at the bound");
    assert_eq!(with(4), [Some(Unreconciled), Some(Unreconciled), None, None]);
}

/// A group past its enumeration's bound: the death is noted before the
/// enumeration refuses, so the walk stops that store and commits none of its
/// trees; and where the wheel's own hook stops it first, its cause stands.
#[test]
fn a_group_too_large_to_ask_commits_no_tree_of_its_store() {
    use SidecarRebuildReason::{Degraded, Unreconciled};
    const MEMBERS: usize = 10;
    let mut stopped = 0;
    for dated in 0..MEMBERS {
        let mut steps = vec![Step::Set(0, 2, 90, "a"), Step::Expire(0, 2, 10)];
        for member in 0..MEMBERS {
            steps.push(Step::Set(0, FAMILY + member, member as i8, "a"));
        }
        steps.push(Step::Expire(0, FAMILY + dated, 20));
        steps.extend([Step::Begin, Step::Images(99), Step::Images(99)]);
        steps.extend(vec![Step::Rows(99); 4]);
        let node = play(&steps);
        let booted = boot(&node, &Boot::at(50));
        assert_eq!(booted.verdict, Ok(()), "member {dated} dies at its image");
        assert_eq!(reasons(&booted), [Some(Unreconciled), Some(Unreconciled), None, None]);
        // The wheel reaps it in the walk: before its images, 26 records, the
        // four sections, the footer and the tail's 0 records.
        let steps_before = node.file.as_ref().expect("published").images.len() + 4 + 1 + 1;
        let mut wheel = vec![None; 64];
        wheel[steps_before] = Some(15);
        let booted = boot(&node, &Boot { wheel, narrow: narrow(99, 9_999), ..Boot::at(12) });
        assert_eq!(booted.verdict, Ok(()), "member {dated} dies in the walk");
        stopped += u32::from(reasons(&booted)[0] == Some(Degraded));
    }
    assert_eq!(stopped, MEMBERS as u32, "VACUOUS: the wheel's hook stopped no store");
}

/// Falsifier 1's bounds, each at its edge: the store that crosses one is
/// rebuilt whole, and the store after it is walked on its own.
#[test]
fn a_bound_crossed_commits_no_tree_of_its_store() {
    use SidecarRebuildReason::Unreconciled;
    let mut steps = Vec::new();
    for id in 2..7 {
        steps.extend([Step::Set(0, id, id as i8, "ab"), Step::Expire(0, id, 10)]);
    }
    steps.extend([Step::Set(1, 2, 1, "a"), Step::Expire(1, 2, 10)]);
    steps.extend([Step::Begin, Step::Images(9), Step::Images(9)]);
    steps.extend(vec![Step::Rows(99); 4]);
    let node = play(&steps);
    let runs = |refs, charges, run_rows| {
        let bounds = ReconcileBounds { refs, charges, run_rows };
        let booted = boot(&node, &Boot { narrow: Some((bounds, Some(26))), ..Boot::at(50) });
        assert_eq!(booted.verdict, Ok(()), "refs {refs}, charges {charges}");
        booted
    };
    let with = |refs, charges| runs(refs, charges, 256);
    let whole = with(5, u64::MAX);
    assert_eq!(reasons(&whole), [None; 4], "five refs are at the bound");
    assert_eq!((whole.report.refs_taken, whole.report.rows_put_back), (6, 0));
    // A key of at most 16 bytes weighs 21, a ref asked 20.
    assert_eq!(whole.report.charges, 21 * whole.report.rows_taken + 20 * 6);
    assert_eq!(reasons(&with(5, whole.report.charges)), [None; 4], "the charges at theirs");
    // The rows alone cross it: the first store in its second run, the other
    // in its first.
    assert_eq!(runs(5, 21, 1).report.rows_taken, 3, "a run past the bound");
    let refs = with(4, u64::MAX);
    assert_eq!(reasons(&refs), [Some(Unreconciled), Some(Unreconciled), None, None]);
    let charges = with(5, whole.report.charges - 1);
    assert_eq!(reasons(&charges), [None, None, Some(Unreconciled), Some(Unreconciled)]);
    // The filter's memory refused: which documents died is unknown.
    let bounds = ReconcileBounds { refs: 99, charges: u64::MAX, run_rows: 256 };
    let lost = boot(&node, &Boot { narrow: Some((bounds, None)), ..Boot::at(50) });
    assert_eq!(lost.verdict, Ok(()));
    assert_eq!(reasons(&lost), [Some(Unreconciled); 4]);
}

/// Past the cell's charges, a store stops at the first row it takes and not
/// before: one whose documents all stand is read whole and commits.
#[test]
fn a_store_that_takes_no_row_commits_past_the_cells_charges() {
    use SidecarRebuildReason::Unreconciled;
    let mut steps = vec![Step::Set(0, 2, 1, "ab"), Step::Expire(0, 2, 10), Step::Set(1, 3, 1, "a")];
    steps.extend([Step::Begin, Step::Images(9), Step::Images(9)]);
    steps.extend(vec![Step::Rows(99); 4]);
    let node = play(&steps);
    let bounds = ReconcileBounds { refs: 99, charges: 1, run_rows: 256 };
    let booted = boot(&node, &Boot { narrow: Some((bounds, Some(26))), ..Boot::at(50) });
    assert_eq!(booted.verdict, Ok(()));
    assert_eq!(reasons(&booted), [Some(Unreconciled), Some(Unreconciled), None, None]);
}

/// The clock's edge: a document reaped at its deadline, the file sealed in the
/// same millisecond. A boot one before it lets the document stand, so the file
/// is behind it; a boot at it does not, and loads the file.
#[test]
fn a_boot_one_millisecond_before_the_cut_loads_no_section() {
    use SidecarRebuildReason::ClockBehind;
    let mut steps = vec![Step::Set(0, 2, 7, "a"), Step::Expire(0, 2, 10)];
    steps.extend([Step::Begin, Step::Images(9), Step::Images(9), Step::Wait(10), Step::Wheel]);
    steps.extend(vec![Step::Rows(9); 4]);
    let node = play(&steps);
    for (clock_ms, reason) in [(-1, Some(ClockBehind)), (0, None)] {
        let booted = boot(&node, &Boot::at(clock_ms));
        assert_eq!(booted.verdict, Ok(()), "at {clock_ms} ms");
        assert_eq!(reasons(&booted), [reason; 4], "at {clock_ms} ms");
    }
}

/// A store that stands before the boot opens is in the boot from its first
/// image too, whichever of the cell's it is.
#[test]
fn a_store_made_before_the_boot_notes_its_dead() {
    let mut steps = Vec::new();
    // A key of its own each: one ref in both would be noted by either store.
    for store in 0..STORES.len() {
        steps.extend([Step::Set(store, 2 + store, 7, "a"), Step::Expire(store, 2 + store, 10)]);
    }
    steps.extend([Step::Begin, Step::Images(9), Step::Images(9)]);
    steps.extend(vec![Step::Rows(9); 4]);
    let booted = boot(&play(&steps), &Boot { met: true, ..Boot::at(50) });
    assert_eq!(booted.verdict, Ok(()));
    assert_eq!(reasons(&booted), [None; 4]);
    assert_eq!((booted.report.refs_taken, booted.report.rows_put_back), (2, 0));
}

/// What a boot holds to reconcile is in the cell's memory figure: the filter
/// from the first death, and the table of the store it walks while it walks.
#[test]
fn the_walks_memory_is_the_cells_scratch() {
    let filter = 1 << 23;
    let mut steps = vec![Step::Set(0, 2, 7, "a"), Step::Expire(0, 2, 10), Step::Set(1, 3, 1, "a")];
    steps.extend([Step::Begin, Step::Images(9), Step::Images(9)]);
    steps.extend(vec![Step::Rows(9); 4]);
    let node = play(&steps);
    let held = boot(&node, &Boot::at(50)).held;
    assert_eq!((held[0], held[held.len() - 1]), (filter, filter), "no table before or after");
    // The one row of each of the store's two trees, twice, in slots of eight
    // bytes.
    assert_eq!(held.iter().max(), Some(&(filter + 4 * 8)));
    assert_eq!(boot(&node, &Boot::at(5)).held, [0], "no document died");
}

/// A namespace dropped while its trees are walked, its refs taken and none
/// asked yet: the walk leaves it at its next unit with the table freed, and
/// the other store is walked and commits.
#[test]
fn a_store_dropped_in_its_walk_gives_its_table_back() {
    let filter = 1 << 23;
    let mut steps = vec![Step::Set(0, 2, 7, "a"), Step::Expire(0, 2, 10), Step::Set(1, 3, 1, "a")];
    steps.extend([Step::Begin, Step::Images(9), Step::Images(9)]);
    steps.extend(vec![Step::Rows(9); 4]);
    let booted = boot(&play(&steps), &Boot { dropped: Some(0), ..Boot::at(50) });
    assert_eq!(booted.verdict, Ok(()));
    assert_eq!(reasons(&booted), [None; 2], "the other store's two indexes");
    let table_at = booted.held.iter().position(|&held| held > filter).expect("a table");
    assert_eq!(booted.held[table_at + 1], filter, "{:?}", booted.held);
}

/// The cell keeps no more scratch after a document of a megabyte of rows than
/// after a small one, and no filter once its boot has loaded no tree.
#[test]
fn the_walk_keeps_neither_a_documents_rows_nor_a_filter_nobody_asks() {
    let mut node = Node::new();
    let tags: Vec<String> = (0..1_000).map(|tag| format!("\"{tag:01000}\"")).collect();
    node.set_document(STORES[0], &key(0), &json(&format!(r#"{{"n":1,"t":[{}]}}"#, tags.join(","))));
    node.step(&Step::Expire(0, 0, 10));
    node.publish();
    // Written again in the tail, it stands: its rows leave and go back.
    node.step(&Step::Delete(0, 0));
    node.set_document(STORES[0], &key(0), &json(&format!(r#"{{"n":2,"t":[{}]}}"#, tags.join(","))));
    let booted = boot(&node, &Boot { narrow: narrow(99, u64::MAX), ..Boot::at(50) });
    assert_eq!(booted.verdict, Ok(()));
    assert!(booted.report.rows_put_back > 1_000, "VACUOUS: {:?}", booted.report);

    // Dead at the boot's clock, and the sections sealed after it.
    let mut steps = vec![Step::Set(0, 2, 7, "a"), Step::Expire(0, 2, 10)];
    steps.extend([Step::Begin, Step::Images(9), Step::Images(9), Step::Wait(20)]);
    steps.extend(vec![Step::Rows(9); 4]);
    let refused = boot(&play(&steps), &Boot::at(-5));
    assert_eq!(reasons(&refused), [Some(SidecarRebuildReason::ClockBehind); 4]);
    assert_eq!((refused.held, refused.verdict), (vec![0], Ok(())));
}

/// An evaluation's charges count beside the rows it moves: a document of
/// 1,000 elements under an index of one row pays for its walk.
#[test]
fn a_document_s_evaluation_counts_among_the_charges() {
    let mut node = Node::new();
    let tags: Vec<String> = (0..1_000).map(|tag| format!("\"{tag:04}\"")).collect();
    node.set_document(STORES[0], &key(0), &json(&format!(r#"{{"n":1,"t":[{}]}}"#, tags.join(","))));
    node.step(&Step::Set(0, 1, 2, "a"));
    node.step(&Step::Expire(0, 1, 10));
    node.publish();
    let booted = boot(&node, &Boot { narrow: narrow(99, u64::MAX), ..Boot::at(50) });
    assert_eq!(booted.verdict, Ok(()));
    let ReconcileReport { refs_taken, rows_taken, rows_put_back, charges, .. } = booted.report;
    assert_eq!((rows_taken, rows_put_back), (1_003, 1_001));
    // A key of at most 16 bytes weighs 21, a ref asked 20.
    let moved = 21 * (rows_taken + rows_put_back) + 20 * refs_taken;
    assert!(charges >= moved + 1_000, "{charges} charges, {moved} for the rows moved");
}

/// A boot in which no document died, or only by a record whose bracket covers
/// it, notes nothing and walks nothing.
#[test]
fn a_death_its_bracket_covers_is_not_noted() {
    let mut steps = vec![Step::Set(0, 2, 7, "a"), Step::Set(0, 3, 8, "b"), Step::Begin];
    steps.extend([Step::Images(9), Step::Images(9)]);
    steps.extend(vec![Step::Rows(9); 4]);
    steps.extend([Step::Delete(0, 2), Step::Set(0, 3, 9, "c"), Step::Expire(0, 3, 200)]);
    let booted = boot(&play(&steps), &Boot::at(50));
    assert_eq!(booted.verdict, Ok(()));
    assert_eq!(reasons(&booted), [None; 4]);
    assert_eq!(booted.report, ReconcileReport::default(), "a walk over trees nobody left stale");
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
        2 => (store(), id(), id()).prop_map(|(s, from, to)| Step::Rename(s, from, to)),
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
    let bounds = prop_oneof![
        1 => Just(None),
        2 => Just(narrow(u64::MAX, u64::MAX)),
        // The bounds' leg: stores stop in either half.
        2 => (1u64..6, 20u64..900).prop_map(|(refs, charges)| narrow(refs, charges)),
    ];
    (-60i16..90, any::<bool>(), any::<bool>(), wheel, bounds).prop_map(
        |(clock_ms, fresh_origin, met, wheel, narrow)| Boot {
            fresh_origin,
            wheel,
            narrow,
            met,
            ..Boot::at(clock_ms)
        },
    )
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
        let booted = boot(&node, &clocks);
        prop_assert!(booted.verdict.is_ok(), "{}", booted.verdict.unwrap_err());
    }
}
