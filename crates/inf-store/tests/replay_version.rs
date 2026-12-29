//! Replay gives a document the version its node gave it, whatever the
//! commands were (ADR-0043 D6): a delta names the version it was applied to,
//! so a record replayed one version off drops an acknowledged write. The
//! property drives random commands on dated and undated documents and
//! strings, stages what the durable plane stages, takes fuzzy checkpoints and
//! restarts, and compares every record's bytes, version and deadline with
//! the live store's. A string's version is not compared: no record of the
//! log names one, and a loaded image starts it anew.
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "test target: each call starts its own entry meter, not cell code"
)]
#![cfg(feature = "doc")]

use std::collections::BTreeMap;

use inf_alloc::ArenaConfig;
use inf_doc::apply::{ApplyOp, Number, apply};
use inf_doc::limits::DEPTH_MAX;
use inf_doc::path::{EntryMeter, EvalLimits, compile};
use inf_doc::{
    CanonicalDoc, DocLimits, HEADER_LEN, JsonParser, PathProgram, TapeDoc, decode_apply_op,
    encode_apply_op, serialize_canonical_into,
};
use inf_foundation::time::Nanos;
use inf_log::{FsyncClass, NsId, RecordView, decode_record};
use inf_store::{
    CheckpointImage, DeathRun, ExpireCond, ExpiryBudget, InternalDeadline, JsonLogDecision,
    JsonScalarPatch, JsonSetOptions, JsonSetOutcome, Keyspace, LogFullImage, NoSpill, NsMode,
    NsSpec, ReplayOutcome, SetExpire, SetOptions, StoreConfig, StoreMut, TtlUpdate, WalkCursor,
    WallAnchor, drive_record,
};
use proptest::prelude::*;

const NS: NsId = NsId(16);
/// The internal clock reads Unix milliseconds: deadlines need no conversion.
const ANCHOR: WallAnchor = WallAnchor { internal_ms: 0, unix_ms: 0 };
const ORIGIN_MS: u64 = 1_000;
const KEYS: usize = 4;

fn keyspace() -> Keyspace {
    keyspace_in(ArenaConfig::default())
}

fn keyspace_in(arena: ArenaConfig) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks = Keyspace::new(StoreConfig { arena, ..StoreConfig::default() }, &census);
    let spec = NsSpec {
        id: NS,
        name: b"docs".to_vec(),
        mode: NsMode::Durable,
        fsync: Some(FsyncClass::Always),
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    };
    ks.ns_create(spec, &census).expect("namespace");
    ks
}

fn key(id: usize) -> Vec<u8> {
    format!("k:{id}").into_bytes()
}

fn json(text: &str) -> Vec<u8> {
    JsonParser::new().parse(text.as_bytes()).expect("fixture").to_vec()
}

/// One live record as a client can tell it apart.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Value {
    String(Vec<u8>),
    Document { lineage: u64, version: u32, idoc: Vec<u8> },
}

type State = BTreeMap<Vec<u8>, (Value, Option<u64>)>;

fn state(ks: &mut Keyspace, now: Nanos) -> State {
    let store = ks.ns_store_mut(NS).expect("namespace");
    let mut state = State::new();
    let mut cursor = 0;
    loop {
        cursor = store.digest_checkpoint_images(cursor, 64, now, |key, image, deadline| {
            let value = match image {
                CheckpointImage::String(value) => Value::String(value.to_vec()),
                CheckpointImage::JsonDoc { lineage, version, idoc } => {
                    Value::Document { lineage: lineage.get(), version, idoc: idoc.to_vec() }
                }
            };
            state.insert(key.to_vec(), (value, deadline));
        });
        if cursor == 0 {
            return state;
        }
    }
}

/// A published checkpoint: its images and the log position its walk began at.
/// `walked` holds the position each document was imaged at, for the harness
/// alone: a delta staged before it is the only one the image already holds.
#[derive(Clone, Default)]
struct Checkpoint {
    images: Vec<Vec<u8>>,
    begin: usize,
    life: u32,
    walked: BTreeMap<Vec<u8>, usize>,
}

/// The build a life of the node runs. An earlier one replays a deadline as a
/// version, reads D6 alone, and logs a delta behind a dated image of any life.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Build {
    This,
    Earlier,
}

/// A document read from the log by position alone, versions unread: what the
/// acknowledged operations make of it, in their order.
struct InOrder {
    idoc: Vec<u8>,
    /// The image's, and one for each operation behind it; an earlier build
    /// that patched one version on had moved one more.
    version: u32,
    dated: bool,
    image_life: u32,
    /// The log position a checkpoint's walk imaged it at.
    walked: Option<usize>,
    /// The life of the first patch behind the image.
    first_patch: Option<u32>,
    merged: bool,
}

/// Documents rebased, documents merged, deltas unfit.
type Met = (u64, u64, u64);

struct Walk {
    at: WalkCursor,
    checkpoint: Checkpoint,
}

/// One durable cell: the live store and what it has staged.
struct Node {
    ks: Keyspace,
    now_ms: u64,
    life: u32,
    build: Build,
    /// An earlier build ran one of the lives.
    mixed: bool,
    /// The life that last logged each document's image.
    imaged: BTreeMap<Vec<u8>, u32>,
    /// Each record with the life that staged it, as its frame's epoch says.
    log: Vec<(u32, Vec<u8>)>,
    checkpoint: Option<Checkpoint>,
    walk: Option<Walk>,
}

impl Node {
    fn new() -> Node {
        let (ks, log) = (keyspace(), Vec::new());
        Node {
            ks,
            now_ms: ORIGIN_MS,
            life: 1,
            build: Build::This,
            mixed: false,
            imaged: BTreeMap::new(),
            log,
            checkpoint: None,
            walk: None,
        }
    }

    fn now(&self) -> Nanos {
        Nanos::from_millis(self.now_ms)
    }

    fn store(&mut self) -> StoreMut<'_> {
        self.ks.ns_store_mut(NS).expect("namespace")
    }

    fn deadline(&self, after_ms: i64) -> InternalDeadline {
        match self.now_ms.checked_add_signed(after_ms) {
            Some(ms) => InternalDeadline::At(Nanos::from_millis(ms)),
            None => InternalDeadline::BeforeOrigin,
        }
    }

    fn stage(&mut self, record: &RecordView<'_>) {
        let mut bytes = Vec::new();
        record.encode_into(&mut bytes);
        self.log.push((self.life, bytes));
    }

    fn stage_deadline(&mut self, key: &[u8], deadline: Option<u64>) {
        if let Some(at_unix_ms) = deadline {
            self.stage(&RecordView::ExpireAt { ns: NS, at_unix_ms, key });
        }
    }

    /// The plane's staging of a string, key or expiry command: the
    /// post-image of every key it names, or the key's delete.
    fn stage_images(&mut self, keys: &[&[u8]]) {
        for key in keys {
            let now = self.now();
            let owned = match self.store().log_full_image(key, None, now) {
                Some(LogFullImage::String(image)) => {
                    Some((Value::String(image.value.to_vec()), image.expire_at_ms))
                }
                Some(LogFullImage::JsonDoc(decision)) => Some(full_of(decision)),
                Some(LogFullImage::NotCarried) => unreachable!("no value was carried"),
                None => None,
            };
            match owned {
                Some((value, deadline)) => self.stage_value(key, &value, deadline),
                None => self.stage(&RecordView::Delete { ns: NS, key }),
            }
        }
    }

    fn stage_value(&mut self, key: &[u8], value: &Value, deadline: Option<u64>) {
        match value {
            Value::String(value) => self.stage(&RecordView::StringPostImage { ns: NS, key, value }),
            Value::Document { lineage, version, idoc } => {
                let lineage = inf_log::DocLineage::new(*lineage).expect("nonzero");
                self.stage(&RecordView::DocFull { ns: NS, key, lineage, version: *version, idoc });
                self.imaged.insert(key.to_vec(), self.life);
            }
        }
        self.stage_deadline(key, deadline);
    }

    /// The plane's staging of one path mutation: a delta, or the full image
    /// the cadence puts in its place.
    fn stage_delta(&mut self, key: &[u8], program: &PathProgram, op: &ApplyOp<'_>, matches: u32) {
        let mut operand = Vec::new();
        let opcode = encode_apply_op(op, &mut operand) as u8;
        let now = self.now();
        let decision = self
            .store()
            .json_log_delta_decision(key, 48 + operand.len(), operand.len(), now)
            .expect("the patched document is live");
        let JsonLogDecision::Delta { lineage, base_version, post_len } = decision else {
            let (value, deadline) = full_of(decision);
            return self.stage_value(key, &value, deadline);
        };
        let dated = state(&mut self.ks, now)[key].1.is_some();
        if self.build == Build::This && dated {
            assert_eq!(self.imaged[key], self.life, "a delta of a later life than its dated image");
        }
        self.stage(&RecordView::DocDelta {
            ns: NS,
            key,
            lineage,
            base_version,
            match_count: matches,
            post_len,
            opcode,
            program: program.as_bytes(),
            operand: &operand,
        });
    }

    /// One path mutation as the server runs it: the in-place lane, else the
    /// planner and a replacement. A mutation that changes nothing logs none.
    fn patch(&mut self, key: &[u8], path: &str, op: &ApplyOp<'_>) {
        let program = compile(path.as_bytes()).expect("path");
        let now = self.now();
        let mut store = self.store();
        let matches = match store.json_patch_scalar(key, &program, op, now) {
            Ok(Some(JsonScalarPatch::Number(_) | JsonScalarPatch::Toggled(_))) => 1,
            Ok(Some(JsonScalarPatch::Unsupported(_))) => {
                let bytes = store.json_freeze(key, now).expect("a document").expect("live");
                let doc = TapeDoc::from_validated_bytes(&bytes);
                let limits = EvalLimits { max_matches: store.doc_max_path_matches() };
                let bound = store.doc_limits();
                let outcome =
                    apply(&doc, &program, op, &limits, bound, &mut EntryMeter::new()).ok();
                let Some((document, results)) =
                    outcome.and_then(|o| o.document.map(|document| (document, o.results.len())))
                else {
                    return;
                };
                assert!(store.json_replace(key, &document, now).expect("replaced"));
                u32::try_from(results).expect("few")
            }
            Ok(Some(JsonScalarPatch::Missing | JsonScalarPatch::Skipped) | None) | Err(_) => return,
        };
        self.stage_delta(key, &program, op, matches);
    }

    fn set_document(&mut self, key: &[u8], text: &str, expire: SetExpire) {
        let idoc = json(text);
        let now = self.now();
        let opts = JsonSetOptions { expire, ..JsonSetOptions::default() };
        let document = CanonicalDoc::validate(&idoc).expect("canonical");
        match self.store().json_set(key, &document, opts, now) {
            // The wire's `JSON.SET` only keeps a deadline; a past one here
            // leaves no live record, as `EXPIRE`'s does.
            Ok(JsonSetOutcome::Applied) => self.stage_images(&[key]),
            Ok(JsonSetOutcome::Removed) => self.stage(&RecordView::Delete { ns: NS, key }),
            Ok(JsonSetOutcome::Skipped) | Err(_) => {}
        }
    }

    fn walk_checkpoint(&mut self, entries: usize) {
        let (begin, life) = (self.log.len(), self.life);
        let now = self.now();
        let mut walk = self.walk.take().unwrap_or_else(|| Walk {
            at: WalkCursor { group: 0, chain: None },
            checkpoint: Checkpoint { begin, life, ..Checkpoint::default() },
        });
        let Checkpoint { images, walked, .. } = &mut walk.checkpoint;
        let done = self.store().scan_checkpoint_images_bounded(
            &mut walk.at,
            entries,
            now,
            |key, image, deadline| {
                let mut bytes = Vec::new();
                let record = match image {
                    CheckpointImage::String(value) => {
                        RecordView::StringPostImage { ns: NS, key, value }
                    }
                    CheckpointImage::JsonDoc { lineage, version, idoc } => {
                        RecordView::DocFull { ns: NS, key, lineage, version, idoc }
                    }
                };
                record.encode_into(&mut bytes);
                images.push(bytes);
                if let Some(at_unix_ms) = deadline {
                    let mut bytes = Vec::new();
                    RecordView::ExpireAt { ns: NS, at_unix_ms, key }.encode_into(&mut bytes);
                    images.push(bytes);
                }
                walked.insert(key.to_vec(), begin);
                true
            },
        );
        if done {
            self.checkpoint = Some(walk.checkpoint);
        } else {
            self.walk = Some(walk);
        }
    }

    /// A boot of what is on disk: the checkpoint's images, then the log from
    /// the position its walk began at.
    fn boot(&self) -> Result<Keyspace, String> {
        let mut ks = keyspace();
        let none = Checkpoint::default();
        let checkpoint = self.checkpoint.as_ref().unwrap_or(&none);
        for image in &checkpoint.images {
            self.replay(&mut ks, image)?;
        }
        // The begin marker heads the tail, in the checkpoint's own life.
        if self.checkpoint.is_some() {
            ks.replay_frame(checkpoint.life);
        }
        for (at, (life, bytes)) in self.log.iter().enumerate().skip(checkpoint.begin) {
            ks.replay_frame(*life);
            let outcome = self.replay(&mut ks, bytes)?;
            let (record, _) = decode_record(bytes).expect("a staged record");
            let RecordView::DocDelta { key, .. } = record else { continue };
            // The harness's own word on each stale delta: the image holds it
            // where the walk imaged the key behind it.
            let held = checkpoint.walked.get(key).is_some_and(|imaged| at < *imaged);
            match outcome {
                ReplayOutcome::Applied | ReplayOutcome::SkippedDocDeltaMissing => {}
                ReplayOutcome::SkippedDocDeltaStale if held => {}
                _ => return Err(format!("record {at} ({outcome:?}, held {held}): {record:?}")),
            }
        }
        Ok(ks)
    }

    fn replay(&self, ks: &mut Keyspace, bytes: &[u8]) -> Result<ReplayOutcome, String> {
        let (record, _) = decode_record(bytes).expect("a staged record");
        drive_record(ks, &record, self.now(), ANCHOR, &mut NoSpill, u64::MAX)
            .map_err(|refusal| format!("the boot refused {record:?}: {refusal:?}"))
    }

    /// An earlier build's boot: D6 alone, and a version for each deadline.
    fn boot_earlier(&self) -> Result<Keyspace, String> {
        let mut ks = keyspace();
        let now = self.now();
        let none = Checkpoint::default();
        let checkpoint = self.checkpoint.as_ref().unwrap_or(&none);
        let tail = self.log.iter().skip(checkpoint.begin).map(|(_, bytes)| bytes);
        for bytes in checkpoint.images.iter().chain(tail) {
            self.replay(&mut ks, bytes)?;
            let (record, _) = decode_record(bytes).expect("a staged record");
            let RecordView::ExpireAt { key, .. } = record else { continue };
            let mut store = ks.ns_store_mut(NS).expect("namespace");
            if let Ok(Some(idoc)) = store.json_freeze(key, now) {
                let document = CanonicalDoc::validate(&idoc).expect("canonical");
                assert!(store.json_replace(key, &document, now).expect("replaced"));
            }
        }
        // Its live writes count every document's cadence from zero.
        for key in state(&mut ks, now).keys() {
            let _ = ks.ns_store_mut(NS).expect("namespace").json_log_full(key, now);
        }
        Ok(ks)
    }

    /// The documents on disk by the log's order, and what a boot should say
    /// it met: documents rebased, documents merged, deltas unfit.
    fn in_order(&self) -> (BTreeMap<Vec<u8>, InOrder>, Met) {
        let mut documents: BTreeMap<Vec<u8>, InOrder> = BTreeMap::new();
        let mut met = (0, 0, 0);
        let none = Checkpoint::default();
        let checkpoint = self.checkpoint.as_ref().unwrap_or(&none);
        let images = checkpoint.images.iter().map(|bytes| (None, checkpoint.life, bytes));
        let tail = self.log.iter().enumerate().skip(checkpoint.begin);
        let tail = tail.map(|(at, (life, bytes))| (Some(at), *life, bytes));
        for (at, life, bytes) in images.chain(tail) {
            match decode_record(bytes).expect("a staged record").0 {
                RecordView::DocFull { key, version, idoc, .. } => {
                    let walked = at.is_none().then(|| checkpoint.walked[key]);
                    let read = InOrder {
                        idoc: idoc.to_vec(),
                        version,
                        dated: false,
                        image_life: life,
                        walked,
                        first_patch: None,
                        merged: false,
                    };
                    documents.insert(key.to_vec(), read);
                }
                RecordView::ExpireAt { key, at_unix_ms, .. } => {
                    if at_unix_ms < self.now_ms {
                        documents.remove(key);
                    } else if let Some(read) = documents.get_mut(key) {
                        read.dated = true;
                    }
                }
                RecordView::DocDelta { key, match_count, opcode, program, operand, .. } => {
                    let Some(read) = documents.get_mut(key) else { continue };
                    let held = read.walked.is_some_and(|walked| at < Some(walked));
                    if held && read.first_patch.is_none() {
                        continue;
                    }
                    if read.first_patch.is_none() {
                        let rebased = u32::from(read.dated && life > read.image_life);
                        met.0 += u64::from(rebased);
                        read.version += rebased;
                    }
                    let first = *read.first_patch.get_or_insert(life);
                    if read.dated && first == read.image_life && life > first {
                        met.1 += u64::from(!read.merged);
                        read.merged = true;
                    }
                    read.version += 1;
                    let program = PathProgram::from_bytes(program).expect("program");
                    let op = decode_apply_op(opcode, operand).expect("operation");
                    let edited = {
                        let doc = TapeDoc::from_validated_bytes(&read.idoc);
                        let limits = EvalLimits { max_matches: match_count };
                        let bound = DocLimits::new(DEPTH_MAX, 1 << 20);
                        apply(&doc, &program, &op, &limits, bound, &mut EntryMeter::new())
                            .ok()
                            .and_then(|outcome| outcome.document)
                    };
                    match edited {
                        Some(document) => read.idoc = document.as_bytes().to_vec(),
                        None => met.2 += 1,
                    }
                }
                RecordView::StringPostImage { key, .. } | RecordView::Delete { key, .. } => {
                    documents.remove(key);
                }
                record => panic!("not staged here: {record:?}"),
            }
        }
        (documents, met)
    }

    /// Boots `build` and serves from there. This build's boot is the live
    /// store in all but the bytes an earlier build served without a patch the
    /// log holds: those are the log's, in its order, and the boot says so.
    fn restart(&mut self, build: Build) -> Result<(), String> {
        let now = self.now();
        let earlier = (build == Build::Earlier).then(|| self.boot_earlier()).and_then(Result::ok);
        // An earlier build may refuse a healthy log: this one takes over.
        self.build = if earlier.is_some() { Build::Earlier } else { Build::This };
        self.mixed |= earlier.is_some();
        self.ks = match earlier {
            Some(ks) => ks,
            None => {
                let mut booted = self.boot()?;
                let live = state(&mut self.ks, now);
                let (documents, met) = self.in_order();
                let mut want = live.clone();
                for (key, (value, _)) in &mut want {
                    let Value::Document { version, idoc, .. } = value else { continue };
                    let read = documents.get(key).ok_or("the log holds no such document")?;
                    *version = read.version;
                    idoc.clone_from(&read.idoc);
                }
                if !self.mixed && want != live {
                    return Err(format!("the log's order {want:#?}\nlive {live:#?}"));
                }
                let replayed = state(&mut booted, now);
                if want != replayed {
                    return Err(format!("wanted {want:#?}\nreplayed {replayed:#?}"));
                }
                let said = booted.replay_findings();
                let counts = (said.rebased_docs, said.merged_docs, said.unfit_deltas);
                if counts != met
                    || said.dropped_deltas != 0
                    || said.is_empty() != (met == (0, 0, 0))
                {
                    return Err(format!("the log holds {met:?}, the boot said {said:?}"));
                }
                booted
            }
        };
        self.life += 1;
        self.walk = None;
        Ok(())
    }
}

fn full_of(decision: JsonLogDecision) -> (Value, Option<u64>) {
    let JsonLogDecision::Full { lineage, version, idoc, expire_at_ms } = decision else {
        panic!("a full image: {decision:?}")
    };
    (Value::Document { lineage: lineage.get(), version, idoc }, expire_at_ms)
}

#[derive(Clone, Debug)]
enum Patch {
    Number(i64),
    Toggle,
    Member(u8, i64),
    DropMember(u8),
    Push(i64),
    Text,
}

#[derive(Clone, Debug)]
enum Ttl {
    Clear,
    Keep,
    After(i64),
}

#[derive(Clone, Debug)]
enum Op {
    Document(usize, i64, Ttl),
    Patch(usize, Patch),
    String(usize, i64, Ttl),
    Add(usize, i64),
    Append(usize),
    Expire(usize, i64, ExpireCond),
    Persist(usize),
    GetEx(usize, Ttl),
    Delete(usize),
    Rename(usize, usize),
    Copy(usize, usize, bool),
    Pass(u64),
    Walk(usize),
    Restart(Build),
}

const PAD: &str = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";

fn run(node: &mut Node, op: &Op) -> Result<(), String> {
    let now = node.now();
    let expire = |node: &Node, ttl: &Ttl| match ttl {
        Ttl::Clear => SetExpire::Clear,
        Ttl::Keep => SetExpire::Keep,
        Ttl::After(ms) => match node.deadline(*ms) {
            InternalDeadline::At(at) => SetExpire::At(at),
            InternalDeadline::BeforeOrigin => SetExpire::BeforeOrigin,
        },
    };
    match op {
        Op::Document(id, n, ttl) => {
            let expire = expire(node, ttl);
            let text = format!(
                r#"{{"n":{n},"f":true,"a":[1],"s":"","m":{{}},"pad":"{PAD}{PAD}{PAD}{PAD}"}}"#
            );
            node.set_document(&key(*id), &text, expire);
        }
        Op::Patch(id, patch) => {
            let key = key(*id);
            // The header-less canonical fragment of `text`.
            let fragment = |text: &str| json(text)[HEADER_LEN..].to_vec();
            match patch {
                Patch::Number(by) => {
                    node.patch(&key, "$.n", &ApplyOp::NumIncrBy(Number::I64(*by)));
                }
                Patch::Toggle => node.patch(&key, "$.f", &ApplyOp::Toggle),
                Patch::Member(name, value) => {
                    let value = fragment(&value.to_string());
                    let name = format!("m{name}");
                    let op = ApplyOp::SetMember { key: name.as_bytes(), fragment: &value };
                    node.patch(&key, "$.m", &op);
                }
                Patch::DropMember(name) => node.patch(&key, &format!("$.m.m{name}"), &ApplyOp::Del),
                Patch::Push(value) => {
                    let elements = fragment(&format!("[{value}]"));
                    node.patch(&key, "$.a", &ApplyOp::ArrAppend { elements: &elements });
                }
                Patch::Text => node.patch(&key, "$.s", &ApplyOp::StrAppend(b"tail")),
            }
        }
        Op::String(id, n, ttl) => {
            let opts = SetOptions { expire: expire(node, ttl), ..SetOptions::default() };
            node.store().set(&key(*id), n.to_string().as_bytes(), opts, now).expect("set");
            node.stage_images(&[&key(*id)]);
        }
        Op::Add(id, by) => {
            if node.store().incr_by(&key(*id), *by, now).is_ok() {
                node.stage_images(&[&key(*id)]);
            }
        }
        Op::Append(id) => {
            if node.store().append(&key(*id), b"7", now).is_ok() {
                node.stage_images(&[&key(*id)]);
            }
        }
        Op::Expire(id, after, cond) => {
            let at = node.deadline(*after);
            let _ = node.store().expire(&key(*id), Some(at), *cond, now);
            node.stage_images(&[&key(*id)]);
        }
        Op::Persist(id) => {
            let _ = node.store().expire(&key(*id), None, ExpireCond::Always, now);
            node.stage_images(&[&key(*id)]);
        }
        Op::GetEx(id, ttl) => {
            let update = match ttl {
                Ttl::Clear => TtlUpdate::Persist,
                Ttl::Keep => TtlUpdate::Keep,
                Ttl::After(ms) => match node.deadline(*ms) {
                    InternalDeadline::At(at) => TtlUpdate::At(at),
                    InternalDeadline::BeforeOrigin => TtlUpdate::BeforeOrigin,
                },
            };
            let _ = node.store().get_ex(&key(*id), update, now);
            node.stage_images(&[&key(*id)]);
        }
        Op::Delete(id) => {
            node.store().del(&key(*id), now);
            node.stage_images(&[&key(*id)]);
        }
        Op::Rename(source, target) => {
            if node.store().rename(&key(*source), &key(*target), now).is_ok() {
                node.stage_images(&[&key(*source), &key(*target)]);
            }
        }
        Op::Copy(source, target, replace) => {
            if source != target
                && node.store().copy(&key(*source), &key(*target), *replace, now).is_ok()
            {
                node.stage_images(&[&key(*source), &key(*target)]);
            }
        }
        Op::Pass(ms) => {
            node.now_ms += ms;
            let now = node.now();
            node.store().expire_tick(now, ExpiryBudget::default(), &mut DeathRun::new());
        }
        Op::Walk(entries) => node.walk_checkpoint(*entries),
        Op::Restart(build) => return node.restart(*build),
    }
    Ok(())
}

fn ttl() -> impl Strategy<Value = Ttl> {
    prop_oneof![
        2 => Just(Ttl::Clear),
        1 => Just(Ttl::Keep),
        3 => (-5i64..200).prop_map(Ttl::After),
    ]
}

fn patch() -> impl Strategy<Value = Patch> {
    prop_oneof![
        4 => (-600i64..600).prop_map(Patch::Number),
        1 => Just(Patch::Toggle),
        2 => (0u8..3, any::<i64>()).prop_map(|(name, value)| Patch::Member(name, value)),
        1 => (0u8..3).prop_map(Patch::DropMember),
        1 => (0i64..9).prop_map(Patch::Push),
        1 => Just(Patch::Text),
    ]
}

fn op(earlier: bool) -> impl Strategy<Value = Op> {
    let key = || 0usize..KEYS;
    let cond = prop_oneof![
        4 => Just(ExpireCond::Always),
        1 => Just(ExpireCond::IfNoExpiry),
        1 => Just(ExpireCond::IfHasExpiry),
        1 => Just(ExpireCond::IfGreater),
        1 => Just(ExpireCond::IfLess),
    ];
    prop_oneof![
        4 => (key(), 0i64..200, ttl()).prop_map(|(k, n, t)| Op::Document(k, n, t)),
        12 => (key(), patch()).prop_map(|(k, p)| Op::Patch(k, p)),
        1 => (key(), 0i64..200, ttl()).prop_map(|(k, n, t)| Op::String(k, n, t)),
        1 => (key(), 0i64..200).prop_map(|(k, n)| Op::Add(k, n)),
        1 => key().prop_map(Op::Append),
        4 => (key(), -5i64..200, cond).prop_map(|(k, ms, c)| Op::Expire(k, ms, c)),
        1 => key().prop_map(Op::Persist),
        1 => (key(), ttl()).prop_map(|(k, t)| Op::GetEx(k, t)),
        1 => key().prop_map(Op::Delete),
        1 => (key(), key()).prop_map(|(a, b)| Op::Rename(a, b)),
        1 => (key(), key(), any::<bool>()).prop_map(|(a, b, r)| Op::Copy(a, b, r)),
        2 => (0u64..60).prop_map(Op::Pass),
        3 => (1usize..5).prop_map(Op::Walk),
        3 => any::<bool>().prop_map(move |old| {
            Op::Restart(if old && earlier { Build::Earlier } else { Build::This })
        }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 1024,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_replayed_store_is_the_live_one(ops in proptest::collection::vec(op(false), 1..80)) {
        let mut node = Node::new();
        for op in ops.iter().chain([&Op::Restart(Build::This)]) {
            if let Err(why) = run(&mut node, op) {
                prop_assert!(false, "{:?}: {}", op, why);
            }
        }
    }

    /// The same where some lives are an earlier build's (ADR-0043 A1.3).
    #[test]
    fn a_log_an_earlier_build_carried_over_a_restart_reads_in_its_order(
        ops in proptest::collection::vec(op(true), 1..80)
    ) {
        let mut node = Node::new();
        for op in ops.iter().chain([&Op::Restart(Build::This)]) {
            if let Err(why) = run(&mut node, op) {
                prop_assert!(false, "{:?}: {}", op, why);
            }
        }
    }
}

const HOUR_MS: i64 = 3_600_000;

fn history(ops: &[Op]) -> Result<Node, String> {
    let mut node = Node::new();
    for op in ops {
        run(&mut node, op)?;
    }
    Ok(node)
}

/// The defect's shortest history: the checkpoint's image stands at the
/// version the delta names, and its deadline moves no version.
#[test]
fn a_patch_after_a_dated_documents_checkpoint_is_there_after_a_restart() {
    history(&[
        Op::Document(0, 7, Ttl::Clear),
        Op::Expire(0, HOUR_MS, ExpireCond::Always),
        Op::Walk(64),
        Op::Patch(0, Patch::Number(548)),
        Op::Restart(Build::This),
    ])
    .expect("the acknowledged patch");
}

/// The same from the log alone, for each command that leaves a deadline.
#[test]
fn a_patch_after_a_dated_image_is_there_after_a_restart() {
    let dated: [&[Op]; 5] = [
        &[Op::Document(0, 7, Ttl::After(HOUR_MS))],
        &[Op::Document(0, 7, Ttl::Clear), Op::Expire(0, HOUR_MS, ExpireCond::Always)],
        &[Op::Document(0, 7, Ttl::After(HOUR_MS)), Op::Document(0, 8, Ttl::Keep)],
        &[Op::Document(1, 7, Ttl::After(HOUR_MS)), Op::Rename(1, 0)],
        &[Op::Document(1, 7, Ttl::After(HOUR_MS)), Op::Copy(1, 0, true)],
    ];
    for dated in dated {
        let patched = [Op::Patch(0, Patch::Number(1)), Op::Restart(Build::This)];
        history(&[dated, &patched].concat()).unwrap_or_else(|why| panic!("{dated:?}: {why}"));
    }
}

/// Two patches: the second names the version the first left, so a boot that
/// drops the first meets a document of another length and refuses the log.
#[test]
fn a_dated_documents_log_of_two_patches_boots() {
    history(&[
        Op::Document(0, 7, Ttl::After(HOUR_MS)),
        Op::Patch(0, Patch::Member(1, 1)),
        Op::Patch(0, Patch::Number(1)),
        Op::Restart(Build::This),
    ])
    .expect("a healthy log boots");
}

/// The first patch after a boot logs an image of a dated document (ADR-0043
/// A1.2), and of no other: a boot does not make every document pay one.
#[test]
fn only_a_dated_document_logs_an_image_at_its_first_patch_after_a_boot() {
    for (ttl, image) in [(Ttl::Clear, false), (Ttl::After(HOUR_MS), true)] {
        let document = Op::Document(0, 7, ttl);
        let patch = Op::Patch(0, Patch::Number(1));
        let ops = [document, Op::Restart(Build::This), patch.clone(), patch];
        let node = history(&ops).expect("no record is lost");
        let life = node.life;
        let mut images = Vec::new();
        for (_, bytes) in node.log.iter().filter(|(of, _)| *of == life) {
            match decode_record(bytes).expect("a record").0 {
                RecordView::DocFull { .. } => images.push(true),
                RecordView::DocDelta { .. } => images.push(false),
                RecordView::ExpireAt { .. } => {}
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(images, [image, false], "image: {image}");
    }
}

/// A record is live through its deadline's millisecond and gone after it, in
/// the replayed store as in the live one.
#[test]
fn a_record_at_its_deadlines_millisecond_is_replayed() {
    let document = Op::Document(0, 7, Ttl::After(5));
    let string = Op::String(1, 7, Ttl::After(5));
    let node = history(&[document.clone(), string.clone(), Op::Pass(5), Op::Restart(Build::This)]);
    let mut node = node.expect("the deadline's millisecond");
    let now = node.now();
    assert_eq!(state(&mut node.ks, now).len(), 2, "both live at their deadline");
    let mut node =
        history(&[document, string, Op::Pass(6), Op::Restart(Build::This)]).expect("one past it");
    let now = node.now();
    assert!(state(&mut node.ks, now).is_empty(), "both gone past it");
}

/// A deadline whose write the arena refuses fails the boot by name, as an
/// image's does: a record that kept its image and lost its deadline would
/// never expire. The deadline's bytes move some value sizes to the next size
/// class, which asks the full arena for a slot.
#[test]
fn a_deadline_the_arena_refuses_fails_the_boot() {
    const CHUNK: usize = 64 << 10;
    let mut refused_deadlines = 0;
    for len in (1000..1100).step_by(4) {
        let arena = ArenaConfig { chunk_size: CHUNK, max_resident: Some(CHUNK) };
        let mut ks = keyspace_in(arena);
        let value = vec![b'v'; len];
        let at_unix_ms = ORIGIN_MS + 1_000_000;
        let now = Nanos::from_millis(ORIGIN_MS);
        let apply = |ks: &mut Keyspace, record: &RecordView<'_>| {
            drive_record(ks, record, now, ANCHOR, &mut NoSpill, u64::MAX)
        };
        for id in 0..1000 {
            let key = format!("k{id:04}").into_bytes();
            let image = RecordView::StringPostImage { ns: NS, key: &key, value: &value };
            if apply(&mut ks, &image).is_err() {
                break;
            }
            let deadline = RecordView::ExpireAt { ns: NS, at_unix_ms, key: &key };
            if apply(&mut ks, &deadline).is_err() {
                refused_deadlines += 1;
                break;
            }
            let (_, stands) = state(&mut ks, now).remove(&key).expect("the image");
            assert!(stands.is_some(), "len {len}: {id} stands with no deadline, in silence");
        }
    }
    assert!(refused_deadlines > 0, "no deadline met a full arena");
}

/// An earlier build's lives, by hand: the wire histories of ADR-0043 A1.3.
/// Each ends on what the document holds and what the boot says.
#[test]
fn an_earlier_builds_restart_is_read_as_the_log_orders_it() {
    let dated = Op::Document(0, 7, Ttl::After(HOUR_MS));
    let number = |by| Op::Patch(0, Patch::Number(by));
    let earlier = Op::Restart(Build::Earlier);
    let rows: [(&str, Vec<Op>, i64, Met); 7] = [
        (
            "a: patched one version on",
            vec![dated.clone(), earlier.clone(), number(1)],
            8,
            (1, 0, 0),
        ),
        (
            "a: the later patches name what the first one left",
            vec![
                dated.clone(),
                earlier.clone(),
                number(1),
                earlier.clone(),
                number(1),
                earlier.clone(),
                number(1),
            ],
            10,
            (1, 0, 0),
        ),
        (
            "b: a first patch dropped, then another",
            vec![dated.clone(), number(548), earlier.clone(), number(548)],
            1103,
            (0, 1, 0),
        ),
        (
            "b: once a document, whatever the patches",
            vec![dated.clone(), number(1), earlier.clone(), number(1), earlier.clone(), number(1)],
            10,
            (0, 1, 0),
        ),
        (
            "c: a patch inside what the first one removed",
            vec![
                Op::Document(0, 7, Ttl::Clear),
                Op::Patch(0, Patch::Member(1, 5)),
                Op::Expire(0, HOUR_MS, ExpireCond::Always),
                Op::Patch(0, Patch::DropMember(1)),
                earlier.clone(),
                Op::Patch(0, Patch::DropMember(1)),
                number(1),
            ],
            8,
            (0, 1, 1),
        ),
        (
            "an undated document is none of them",
            vec![Op::Document(0, 7, Ttl::Clear), number(1), earlier.clone(), number(1)],
            9,
            (0, 0, 0),
        ),
        (
            "a checkpoint of the earlier build's own life buries the drop",
            vec![dated, number(1), earlier, Op::Walk(64), number(1)],
            8,
            (0, 0, 0),
        ),
    ];
    for (name, ops, want, met) in rows {
        let mut node = history(&ops).unwrap_or_else(|why| panic!("{name}: {why}"));
        run(&mut node, &Op::Restart(Build::This)).unwrap_or_else(|why| panic!("{name}: {why}"));
        let said = node.ks.replay_findings().clone();
        assert_eq!((said.rebased_docs, said.merged_docs, said.unfit_deltas), met, "{name}");
        assert_eq!(said.read_keys.len(), usize::from(met != (0, 0, 0)), "{name}: {said:?}");
        let now = node.now();
        let (Value::Document { idoc, .. }, _) = &state(&mut node.ks, now)[&key(0)] else {
            panic!("{name}: no document")
        };
        let doc = TapeDoc::from_validated_bytes(idoc);
        let mut text = Vec::new();
        serialize_canonical_into(&doc, &mut text);
        let text = String::from_utf8(text).expect("text");
        assert!(text.contains(&format!("\"n\":{want},")), "{name}: {text}");
    }
}
