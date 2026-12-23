//! M4.5-S06 — the sidecar loader's correctness suite (plan S06 ACs;
//! schema + semantics ADR-0250, constraints ADR-0073).
//!
//! # The case table (written before the tests)
//!
//! - # — leg — outcome
//! - ---|-----|---------
//! - 1 — fuzzy emission (mutations racing the cursor) → fresh boot → load → tail → commit —
//!   every index `Loaded`; trees ≡ the from-scratch oracle; no jobs
//! - 2 — generation mismatch (rebuilt after the checkpoint) — `Rebuilt{generation-mismatch}`, tree
//!   empty, S05 rebuild converges
//! - 3 — encoding-version mismatch — `Rebuilt{encoding-version}` + rebuild
//! - 4 — key-scheme mismatch — `Rebuilt{scheme-mismatch}` + rebuild
//! - 5 — ordinal gap across sections — `Rebuilt{non-contiguous}` + rebuild
//! - 6 — cross-section key regression — `Rebuilt{out-of-order}` + rebuild
//! - 7 — stream without FINAL (abandoned mid-emission) — `Rebuilt{incomplete}` + rebuild
//! - 8 — sections after FINAL — `Rebuilt{after-final}` + rebuild
//! - 9 — sections naming a dropped declaration — swallowed; other indexes unaffected
//! - 10 — empty converged tree (zero-entry FINAL) — `Loaded{0}`
//! - 11 — tail deletes / overwrites / string-overwrite deaths in the tail — remove-may-miss
//!   legal; converges
//! - 12 — damaged-section notes — counted in the INFO fold, never fatal
//! - 13 — a veto raised by the replayed tail (the post-half eval overflow, client-reachable) —
//!   `Rebuilt{degraded}`, tree empty, veto clear, cell stays `Backfilling`; S05 rebuild converges
//!   (ADR-0250 D6, F-L07-04)
//!
//! `TotalMismatch` is reachable only from hand-forged bytes (the writer
//! asserts the total, and `NonContiguous` fires first on every writer-
//! producible shape) — `fuzz_index_sidecar` owns that space; the loader
//! branch is unit-visible here only through the reason vocabulary.
//!
//! Strictness: after `commit_ready` the trees are converged and the
//! live path runs `Strict` — the post-commit mutations at the end of
//! leg 1 would fire the found/fresh debug asserts on any divergence.

#![allow(
    clippy::disallowed_methods,
    reason = "test target: each call starts its own entry meter, not cell code"
)]
#![cfg(feature = "doc")]

use std::collections::BTreeSet;
use std::path::Path;

use inf_doc::path::{EntryMeter, EvalLimits, compile, eval};
use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::time::Nanos;
use inf_log::ckpt::{IckReaderConfig, SyncIckWriter, ick_file_name, read_ick_hybrid};
use inf_log::fs::mem::MemFs;
use inf_log::fs::{SegmentFile as _, SegmentFs as _};
use inf_log::{
    CkptConfig, DocLineage, IckIdxSidecarStep, IdxSidecarMeta, IdxSidecarRules, Lsn, RecordView,
    SegmentId,
};
use inf_store::KeyHasher;
use inf_store::NoSpill;
use inf_store::{
    AttachState, BackfillBudget, FsyncClass, INDEX_KEY_ENCODING_VERSION, IndexId, IndexKeyBuf,
    IndexKeyType, IndexScalar, IndexSpec, IndexState, Keyspace, MaintLimits, NsId, NsMode, NsSpec,
    OrderedCursor, SetOptions, SidecarBootDecision, SidecarLoader, SidecarRebuildReason,
    StoreConfig, WallAnchor, index_key_encode,
};

const NS: NsId = NsId(16);
const ANCHOR: WallAnchor = WallAnchor { internal_ms: 0, unix_ms: 0 };

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // SplitMix64 — seeds in the test, never ambient randomness (L7).
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn parse(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("valid test JSON")
}

/// The S04/S05 index set: scalar chains plus the `[*]` multi-match case.
const INDEXES: &[(u32, &str, IndexKeyType)] = &[
    (1, "$.price", IndexKeyType::F64),
    (2, "$.name", IndexKeyType::Utf8),
    (3, "$.qty", IndexKeyType::I64),
    (4, "$.tags[*]", IndexKeyType::Utf8),
];

fn durable_keyspace() -> Keyspace {
    durable_keyspace_with(StoreConfig::default())
}

fn durable_keyspace_with(cfg: StoreConfig) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks =
        Keyspace::new(cfg, &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0);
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

fn declare_indexes(ks: &mut Keyspace) {
    for &(id, path, key_type) in INDEXES {
        let program = compile(path.as_bytes()).expect("valid path").as_bytes().to_vec();
        ks.idx_create(IndexSpec {
            id: IndexId(id),
            generation: u64::from(id),
            ns: NS,
            name: format!("idx-{id}").into_bytes(),
            program,
            key_type,
            state: IndexState::Declared,
        })
        .expect("declare");
    }
}

fn random_doc(rng: &mut Rng) -> String {
    let price = match rng.below(4) {
        0 => format!("{}", rng.below(100)),
        1 => format!("{}.5", rng.below(100)),
        2 => "\"not-a-number\"".to_string(),
        _ => format!("-{}.25", rng.below(50)),
    };
    let name = match rng.below(4) {
        0 => "\"alpha\"",
        1 => "\"beta\"",
        2 => "null",
        _ => "\"gamma\"",
    };
    let qty = format!("{}", rng.below(1000));
    let tags = match rng.below(3) {
        0 => r#"["a","a","b"]"#,
        1 => r#"["x"]"#,
        _ => "[]",
    };
    format!(r#"{{"price":{price},"name":{name},"qty":{qty},"tags":{tags}}}"#)
}

fn key_of(i: u64) -> Vec<u8> {
    format!("doc:{i:04}").into_bytes()
}

/// The same universe as forced 64-bit aliases (`collision-oracle`,
/// ADR-0232 D3): groups of four keys share one `PkRef`, and `random_doc`
/// draws from few values, so most groups share tree entries.
fn alias_key_of(i: u64) -> Vec<u8> {
    let (group, member) = (i / 4, i % 4);
    let mut key = inf_store::COLLISION_KEY_PREFIX.to_vec();
    key.extend_from_slice(&group.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes());
    key.extend_from_slice(&group.to_le_bytes());
    key.extend_from_slice(&[b'a' + member as u8; 16]);
    key
}

/// The tail-record model: what phase-B live mutations replay as on the
/// fresh node (the log vocabulary, applied via `apply_record`).
enum TailOp {
    Doc(Vec<u8>, Vec<u8>),
    Del(Vec<u8>),
    Str(Vec<u8>, Vec<u8>),
}

/// Drive one live mutation through the bracket exactly as the plane
/// does, recording its tail-replay record.
fn live_op(ks: &mut Keyspace, rng: &mut Rng, now: Nanos, tail: &mut Vec<TailOp>) {
    live_op_over(key_of, ks, rng, now, tail);
}

fn live_op_over(
    key_of: fn(u64) -> Vec<u8>,
    ks: &mut Keyspace,
    rng: &mut Rng,
    now: Nanos,
    tail: &mut Vec<TailOp>,
) {
    let key = key_of(rng.below(160));
    match rng.below(8) {
        0..=4 => {
            let doc = parse(&random_doc(rng));
            // `WRONGTYPE` over a string key is a refusal: nothing changed,
            // so nothing is logged — the tail is what the node applied.
            let applied = bracketed(ks, &[&key], |s| {
                s.json_set(
                    &key,
                    &CanonicalDoc::validate(&doc).expect("canonical fixture"),
                    Default::default(),
                    now,
                )
                .is_ok()
            });
            if applied {
                tail.push(TailOp::Doc(key, doc));
            }
        }
        5..=6 => {
            bracketed(ks, &[&key], |s| s.del(&key, now));
            tail.push(TailOp::Del(key));
        }
        _ => {
            // A string image over a doc key is an overwrite death — the
            // replay arm's remove-may-miss case (leg 11).
            bracketed(ks, &[&key], |s| {
                let _ = s.set(&key, b"plain", SetOptions::default(), now);
            });
            tail.push(TailOp::Str(key, b"plain".to_vec()));
        }
    }
}

fn bracketed<R>(
    ks: &mut Keyspace,
    keys: &[&[u8]],
    mutate: impl FnOnce(&mut inf_store::StoreMut<'_>) -> R,
) -> R {
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, keys, None).expect("reservation headroom");
    let mut store = ks.ns_store_mut(NS).expect("registered");
    let result = mutate(&mut store);
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    result
}

fn backfill_to_convergence(ks: &mut Keyspace, now: Nanos) {
    for _ in 0..64 {
        let stats = ks.idx_backfill_tick(now, BackfillBudget::default());
        if stats.active == 0 {
            return;
        }
    }
    panic!("backfill did not converge in 64 ticks");
}

// ---- the from-scratch oracle (S04's, retargeted at the named ns) ----------

fn oracle_entries(
    ks: &mut Keyspace,
    path: &str,
    key_type: IndexKeyType,
    now: Nanos,
) -> BTreeSet<(Vec<u8>, u64)> {
    let mut store = ks.ns_store_mut(NS).expect("registered");
    let mut keys: Vec<Vec<u8>> = Vec::new();
    let mut cursor = 0u64;
    loop {
        cursor = store.scan(cursor, 512, now, |k| keys.push(k.to_vec()));
        if cursor == 0 {
            break;
        }
    }
    let mut expected = BTreeSet::new();
    let program = compile(path.as_bytes()).expect("valid path");
    for key in &keys {
        let Ok(Some(read)) = store.json_get(key, now) else { continue };
        let mut meter = EntryMeter::new();
        let evaluation = eval(&program, read.root, &EvalLimits::default(), &mut meter)
            .expect("test docs are small");
        let hash = KeyHasher::default().hash(key);
        let mut buf = IndexKeyBuf::new();
        let mut text = Vec::new();
        for &value in evaluation.values() {
            let scalar = match value {
                inf_doc::MatchValue::Null => IndexScalar::Null,
                inf_doc::MatchValue::Bool(b) => IndexScalar::Bool(b),
                inf_doc::MatchValue::I64(v) => IndexScalar::I64(v),
                inf_doc::MatchValue::F64(f) => IndexScalar::F64(f),
                inf_doc::MatchValue::Str(s) => {
                    text.clear();
                    s.copy_into(&mut text, &mut meter).expect("under the ceiling");
                    IndexScalar::Utf8(std::str::from_utf8(&text).expect("a document's text"))
                }
                _ => continue,
            };
            if index_key_encode(key_type, scalar, &mut buf).is_ok() {
                expected.insert((buf.as_bytes().to_vec(), hash));
            }
        }
    }
    expected
}

fn tree_entries(ks: &Keyspace, id: IndexId) -> BTreeSet<(Vec<u8>, u64)> {
    let tree = ks.idx_tree(NS, id).expect("tree");
    let mut cursor = OrderedCursor::from_start();
    let mut out = BTreeSet::new();
    while let Some((key, entry_ref)) = tree.cursor_next(&mut cursor) {
        out.insert((key.to_vec(), entry_ref.to_raw()));
    }
    out
}

/// Serializes `ks`'s converged trees into a `.ick`-shaped file exactly
/// as the checkpoint driver does — chunked through the re-seek cursor
/// with `mutate` racing between chunks (the fuzzy window) — and returns
/// the validated sections re-read from the file.
fn emit_sidecars(
    ks: &mut Keyspace,
    chunk: u32,
    mut mutate: impl FnMut(&mut Keyspace),
    rewrite_meta: impl Fn(IdxSidecarMeta) -> IdxSidecarMeta,
) -> (MemFs, std::path::PathBuf) {
    let fs = MemFs::new();
    let dir = Path::new("/ckpt");
    fs.create_dir_all(dir).unwrap();
    let mut w = SyncIckWriter::create_v2(
        fs.clone(),
        dir,
        &CkptConfig { section_bytes: 256, ..Default::default() },
        0,
        1,
        Lsn::new(SegmentId(1), 64),
        &[NS.0],
    )
    .expect("create v2");
    let candidates = ks.idx_sidecar_candidates(NS);
    for (id, generation, fixed8, _len) in candidates {
        let meta = rewrite_meta(IdxSidecarMeta {
            ns: NS.0,
            index_id: id.0,
            generation,
            key_encoding_version: INDEX_KEY_ENCODING_VERSION,
            fixed8,
            maint_rules: inf_store::IDX_MAINT_RULES,
        });
        let mut cursor = OrderedCursor::from_start();
        let mut ordinal = 0u64;
        loop {
            let mut staged: Vec<(Vec<u8>, u64)> = Vec::new();
            let pulled = ks.idx_sidecar_emit(NS, id, &mut cursor, chunk, |key, entry_ref| {
                staged.push((key.to_vec(), entry_ref));
            });
            for (key, entry_ref) in &staged {
                w.append_idx_entry(&meta, ordinal, key, *entry_ref).expect("entry");
                ordinal += 1;
            }
            if pulled < chunk {
                break;
            }
            mutate(ks);
        }
        w.append_idx_final(&meta, ordinal).expect("final");
    }
    w.finish().expect("finish");
    (fs, dir.join(ick_file_name(1)))
}

/// Feeds every sidecar section of the file to `loader` against `ks`.
fn load_sections(loader: &mut SidecarLoader, ks: &mut Keyspace, fs: &MemFs, path: &Path) {
    let ks = std::cell::RefCell::new(ks);
    read_ick_hybrid(
        fs,
        path,
        IckReaderConfig::default(),
        |_| Ok::<(), ()>(()),
        |_| Ok(()),
        |_| Ok(()),
        |_| Ok(()),
        |step| {
            match step {
                IckIdxSidecarStep::Section(section) => {
                    loader.apply_section(&mut ks.borrow_mut(), &section);
                }
                IckIdxSidecarStep::Damaged { .. } => loader.note_damaged(),
            }
            Ok(())
        },
    )
    .expect("sidecar-bearing file loads");
}

/// A fresh "rebooted" node: same catalog, phase-A corpus replayed with
/// maintenance unarmed (the boot default — ADR-0139 D7).
fn rebooted(source: &Keyspace, corpus: &[(Vec<u8>, Vec<u8>)], now: Nanos) -> Keyspace {
    rebooted_with(StoreConfig::default(), source, corpus, now)
}

fn rebooted_with(
    cfg: StoreConfig,
    source: &Keyspace,
    corpus: &[(Vec<u8>, Vec<u8>)],
    now: Nanos,
) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks =
        Keyspace::new(cfg, &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0);
    let entries = source.idx_registry().iter().cloned().collect();
    let index = inf_store::IndexCatalog { next_id: 100, next_generation: 100, entries };
    ks.seed_catalog(&source.export_catalog(100).with_index(index), &census).expect("seed");
    for (key, idoc) in corpus {
        let full =
            RecordView::DocFull { ns: NS, key, lineage: DocLineage::FIRST, version: 1, idoc };
        inf_store::drive_record(&mut ks, &full, now, ANCHOR, &mut NoSpill, u64::MAX)
            .expect("phase-A replay");
    }
    ks
}

/// The reconciliation to its end, then the commit it proves.
fn commit(mut loader: SidecarLoader, ks: &mut Keyspace) -> Vec<inf_store::SidecarBootRow> {
    loop {
        if let inf_store::ReconcileStep::Done(reconciled) = loader.reconcile(ks) {
            return loader.commit_ready(ks, reconciled);
        }
    }
}

fn replay_tail(ks: &mut Keyspace, tail: &[TailOp], now: Nanos) {
    for op in tail {
        let record = match op {
            TailOp::Doc(key, idoc) => {
                RecordView::DocFull { ns: NS, key, lineage: DocLineage::FIRST, version: 2, idoc }
            }
            TailOp::Del(key) => RecordView::Delete { ns: NS, key },
            TailOp::Str(key, value) => RecordView::StringPostImage { ns: NS, key, value },
        };
        inf_store::drive_record(ks, &record, now, ANCHOR, &mut NoSpill, u64::MAX)
            .expect("tail replay");
    }
}

/// A recorded phase-A write: `(key, idoc bytes)` — what the checkpoint
/// images replay as on the fresh node.
type Corpus = Vec<(Vec<u8>, Vec<u8>)>;

/// Builds the converged pre-crash node: phase-A corpus, declarations,
/// backfill to convergence, catalog flipped `ready` (the fleet-flip
/// model — sets the `was_ready` hint on the reboot).
fn converged_fixture(count: u64, seed: u64) -> (Keyspace, Corpus, Rng, Nanos) {
    converged_fixture_with(StoreConfig::default(), count, seed)
}

fn converged_fixture_with(
    cfg: StoreConfig,
    count: u64,
    seed: u64,
) -> (Keyspace, Corpus, Rng, Nanos) {
    converged_fixture_over(key_of, cfg, count, seed)
}

fn converged_fixture_over(
    key_of: fn(u64) -> Vec<u8>,
    cfg: StoreConfig,
    count: u64,
    seed: u64,
) -> (Keyspace, Corpus, Rng, Nanos) {
    let mut ks = durable_keyspace_with(cfg);
    let mut rng = Rng(seed);
    let now = Nanos(1_000_000_000);
    let mut corpus = Vec::new();
    for i in 0..count {
        let key = key_of(i);
        let doc = parse(&random_doc(&mut rng));
        ks.ns_store_mut(NS)
            .unwrap()
            .json_set(
                &key,
                &CanonicalDoc::validate(&doc).expect("canonical fixture"),
                Default::default(),
                now,
            )
            .expect("set");
        corpus.push((key, doc));
    }
    declare_indexes(&mut ks);
    backfill_to_convergence(&mut ks, now);
    for &(id, ..) in INDEXES {
        ks.idx_set_catalog_state(IndexId(id), IndexState::Ready).expect("fleet flip model");
    }
    (ks, corpus, rng, now)
}

// ---- leg 1 + 10 + 11: the happy path ---------------------------------------

#[test]
fn sidecar_load_and_catchup_converge_to_oracle() {
    let (mut ks1, corpus, mut rng, mut now) = converged_fixture(200, 0x5106);
    // Fuzzy emission: live mutations race the cursor between chunks;
    // each is recorded as the tail the fresh node replays.
    let mut tail: Vec<TailOp> = Vec::new();
    let (fs, path) = emit_sidecars(
        &mut ks1,
        7,
        |ks| {
            let mut inner_now = now;
            for _ in 0..2 {
                live_op(ks, &mut rng, inner_now, &mut tail);
                inner_now.0 += 1_000_000;
            }
        },
        |meta| meta,
    );
    now.0 += 1_000_000_000;

    // The fresh boot: seed, phase-A replay (maintenance unarmed), the
    // sidecar load, the tail's replay, commit.
    let mut ks2 = rebooted(&ks1, &corpus, now);
    for &(id, ..) in INDEXES {
        assert_eq!(
            ks2.idx_registry().was_ready(IndexId(id)),
            Some(true),
            "the ADR-0075 D4 hint survives the reboot"
        );
    }
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    replay_tail(&mut ks2, &tail, now);
    let rows = commit(loader, &mut ks2);

    assert_eq!(rows.len(), INDEXES.len());
    for row in &rows {
        assert!(
            matches!(row.decision, SidecarBootDecision::Loaded { .. }),
            "index {} must load, got {:?}",
            row.id.0,
            row.decision
        );
    }
    let info = ks2.idx_sidecar_info();
    assert_eq!((info.loaded, info.rebuilt, info.damaged_sections), (4, 0, 0));
    // Loaded trees equal the from-scratch derivation over the replayed
    // corpus — the L2 compass property, through a crash.
    for &(id, path_expr, key_type) in INDEXES {
        assert_eq!(
            tree_entries(&ks2, IndexId(id)),
            oracle_entries(&mut ks2, path_expr, key_type, now),
            "index {id} diverged from the oracle after load + catch-up"
        );
        assert_eq!(ks2.idx_registry().cell_state(IndexId(id)), Some(IndexState::Ready));
    }
    // No walk happens: the S05 machine sees cell-Ready and creates no
    // jobs (the <15 s gate's whole mechanism).
    let stats = ks2.idx_backfill_tick(now, BackfillBudget::default());
    assert_eq!((stats.active, stats.docs_scanned), (0, 0), "a loaded index never re-walks");
    // Post-commit live mutations run Strict over converged trees — any
    // load divergence fires the found/fresh debug asserts here.
    let mut tail2 = Vec::new();
    for _ in 0..64 {
        live_op(&mut ks2, &mut rng, now, &mut tail2);
        now.0 += 1_000_000;
    }
    for &(id, path_expr, key_type) in INDEXES {
        assert_eq!(
            tree_entries(&ks2, IndexId(id)),
            oracle_entries(&mut ks2, path_expr, key_type, now),
            "index {id} diverged under post-commit live load"
        );
    }
}

/// ARCH-W0.2 §6, the lifecycle row: one **collision history** through
/// every way a tree is built or emptied — backfill over alias groups,
/// sidecar save → load under fuzzy emission, the replay arm
/// over the same tail the live node applied, `Strict` live load after
/// the commit, and `FLUSH` with groups present. Every tree equals the
/// from-scratch oracle at each stage, rebuild ≡ live, and the alias
/// counters prove each stage met a group (a run over distinct refs
/// would pass the equalities vacuously).
#[test]
fn a_collision_history_survives_backfill_sidecar_replay_and_flush() {
    let assert_oracle = |ks: &mut Keyspace, now: Nanos, stage: &str| {
        for &(id, path_expr, key_type) in INDEXES {
            assert_eq!(
                tree_entries(ks, IndexId(id)),
                oracle_entries(ks, path_expr, key_type, now),
                "index {id} diverged from the oracle: {stage}"
            );
        }
    };
    assert_eq!(
        KeyHasher::default().hash(&alias_key_of(0)),
        KeyHasher::default().hash(&alias_key_of(3)),
        "the oracle collides a group"
    );
    // Backfill over groups: inserts never enumerate — the tree is a set.
    let (mut ks1, corpus, mut rng, mut now) =
        converged_fixture_over(alias_key_of, StoreConfig::default(), 160, 0xA11A5);
    assert_oracle(&mut ks1, now, "backfill over alias groups");
    let documents: usize = corpus.len();
    let qty_entries = tree_entries(&ks1, IndexId(2)).len();
    assert!(
        qty_entries < documents,
        "aliases share `$.name` entries: {qty_entries} of {documents}"
    );

    let mut tail: Vec<TailOp> = Vec::new();
    let (fs, path) = emit_sidecars(
        &mut ks1,
        7,
        |ks| {
            let mut inner_now = now;
            for _ in 0..2 {
                live_op_over(alias_key_of, ks, &mut rng, inner_now, &mut tail);
                inner_now.0 += 1_000_000;
            }
        },
        |meta| meta,
    );
    now.0 += 1_000_000_000;
    assert_oracle(&mut ks1, now, "live, under the fuzzy emission");
    let live = ks1.idx_counters_total();
    assert!(live.alias_groups > 0 && live.alias_kept > 0, "the live leg met a group: {live:?}");

    // Save → load → the replay arm over the same history.
    let mut ks2 = rebooted(&ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    replay_tail(&mut ks2, &tail, now);
    let rows = commit(loader, &mut ks2);
    for row in &rows {
        assert!(matches!(row.decision, SidecarBootDecision::Loaded { .. }), "{:?}", row.decision);
    }
    assert_oracle(&mut ks2, now, "sidecar load + tail replay");
    for &(id, ..) in INDEXES {
        assert_eq!(
            tree_entries(&ks2, IndexId(id)),
            tree_entries(&ks1, IndexId(id)),
            "index {id}: rebuild ≡ live"
        );
    }
    let replayed = ks2.idx_counters_total();
    assert!(
        replayed.alias_groups > 0 && replayed.alias_kept > 0,
        "the replay arm met a group: {replayed:?}"
    );

    // `Strict` live load over the loaded trees, then `FLUSH` with groups
    // present: every tree empties, and the next history starts clean.
    let mut tail2 = Vec::new();
    for _ in 0..128 {
        live_op_over(alias_key_of, &mut ks2, &mut rng, now, &mut tail2);
        now.0 += 1_000_000;
    }
    assert_oracle(&mut ks2, now, "post-commit live load");
    ks2.flush_ns(NS, now);
    for &(id, ..) in INDEXES {
        assert!(tree_entries(&ks2, IndexId(id)).is_empty(), "index {id} after FLUSH");
    }
    for _ in 0..128 {
        live_op_over(alias_key_of, &mut ks2, &mut rng, now, &mut tail2);
        now.0 += 1_000_000;
    }
    assert_oracle(&mut ks2, now, "live load after FLUSH");
}

#[test]
fn empty_converged_tree_loads_from_its_final_section() {
    // An index on an unwritten namespace converges instantly (S05) and
    // emits exactly one zero-entry FINAL section (ADR-0250 D2).
    let mut ks1 = durable_keyspace();
    declare_indexes(&mut ks1);
    let now = Nanos(1_000_000_000);
    backfill_to_convergence(&mut ks1, now);
    let (fs, path) = emit_sidecars(&mut ks1, 7, |_| {}, |meta| meta);
    let mut ks2 = rebooted(&ks1, &[], now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    let rows = commit(loader, &mut ks2);
    for row in rows {
        assert_eq!(row.decision, SidecarBootDecision::Loaded { entries: 0 });
    }
    assert_eq!(ks2.idx_sidecar_info().loaded, 4);
}

/// A copy seeded from a sidecar converges at `commit_ready`, its cell
/// machine `Ready`, while its replica reads `Backfilling` until the fleet's
/// flip (ADR-0216 D8): a loss there restarts this cell's walk, at the same
/// generation, and asks no node-wide rebuild (ADR-0216 D5). Planted, the
/// settle reads the cell machine (`inf_canary_ddl_loss_reads_cell_scope`).
#[test]
fn a_loss_on_a_sidecar_seeded_copy_before_the_flip_restarts_its_walk() {
    let mut ks1 = durable_keyspace();
    declare_indexes(&mut ks1);
    let now = Nanos(1_000_000_000);
    backfill_to_convergence(&mut ks1, now);
    let (fs, path) = emit_sidecars(&mut ks1, 7, |_| {}, |meta| meta);
    let mut ks2 = rebooted(&ks1, &[], now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    let rows = commit(loader, &mut ks2);
    assert_eq!(rows.len(), INDEXES.len(), "VACUOUS: a copy was not seeded");
    for &(id, ..) in INDEXES {
        let id = IndexId(id);
        let registry = ks2.idx_registry();
        assert_eq!(registry.cell_state(id), Some(IndexState::Ready), "VACUOUS: seeded {id:?}");
        let catalog = registry.get_by_id(id).expect("live").state;
        assert_eq!(catalog, IndexState::Backfilling, "VACUOUS: unflipped {id:?}");
    }
    let doc = parse(r#"{"price":1.5,"name":"a","qty":1,"tags":["x"]}"#);
    ks2.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks2.idx_bracket_begin(NS, &[b"k"], None).expect("the pre-half admits");
    let mut store = ks2.ns_store_mut(NS).expect("registered");
    let canonical = CanonicalDoc::validate(&doc).expect("canonical fixture");
    store.json_set(b"k", &canonical, Default::default(), now).expect("set");
    std::mem::forget(bracket);
    ks2.idx_bracket_exit(NS);
    for &(id, ..) in INDEXES {
        let request = ks2.idx_rebuild_request(NS, IndexId(id));
        assert_eq!(request, Some(inf_store::RebuildRequest::Restart), "{id}: a restart, no ask");
    }
    let born: Vec<u64> = INDEXES
        .iter()
        .map(|&(id, ..)| ks2.idx_registry().get_by_id(IndexId(id)).expect("live").generation)
        .collect();
    backfill_to_convergence(&mut ks2, now);
    for (&(id, ..), born) in INDEXES.iter().zip(born) {
        let registry = ks2.idx_registry();
        assert_eq!(registry.get_by_id(IndexId(id)).expect("live").generation, born, "{id}");
        assert_eq!(registry.cell_state(IndexId(id)), Some(IndexState::Ready), "{id} walked");
    }
    assert_eq!(ks2.idx_counters_total().cell_restarts, 4, "one restart a copy");
}

// ---- legs 2–8: the discard vocabulary --------------------------------------

/// Runs a full crash cycle with `rewrite` corrupting index 1's stream
/// identity (or `sabotage` reshaping the file's emission), asserts the
/// expected per-index outcome, then proves the S05 rebuild converges
/// over the discarded tree — the discard → rebuild composition.
fn discard_leg(rewrite: impl Fn(IdxSidecarMeta) -> IdxSidecarMeta, expect: SidecarRebuildReason) {
    let (mut ks1, corpus, _rng, now) = converged_fixture(60, 42);
    let (fs, path) = emit_sidecars(
        &mut ks1,
        7,
        |_| {},
        |meta| if meta.index_id == 1 { rewrite(meta) } else { meta },
    );
    let mut ks2 = rebooted(&ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    let rows = commit(loader, &mut ks2);
    let row = rows.iter().find(|r| r.id == IndexId(1)).expect("row");
    assert_eq!(row.decision, SidecarBootDecision::Rebuilt { reason: expect });
    assert!(row.was_ready, "the downgrade case: was serving before the crash");
    assert_eq!(ks2.idx_tree(NS, IndexId(1)).map(|t| t.len()), Some(0), "discard empties the tree");
    for row in rows.iter().filter(|r| r.id != IndexId(1)) {
        assert!(
            matches!(row.decision, SidecarBootDecision::Loaded { .. }),
            "one index's discard never spreads"
        );
    }
    assert_eq!(ks2.idx_sidecar_info().rebuilt, 1);
    // The discarded index rebuilds through the ordinary S05 machine.
    backfill_to_convergence(&mut ks2, now);
    let (_, path_expr, key_type) = INDEXES[0];
    assert_eq!(
        tree_entries(&ks2, IndexId(1)),
        oracle_entries(&mut ks2, path_expr, key_type, now),
        "the rebuild converges over the discarded tree"
    );
}

#[test]
fn generation_mismatch_discards_and_rebuilds() {
    discard_leg(
        |meta| IdxSidecarMeta { generation: meta.generation + 1, ..meta },
        SidecarRebuildReason::GenerationMismatch,
    );
}

#[test]
fn encoding_version_mismatch_discards_and_rebuilds() {
    discard_leg(
        |meta| IdxSidecarMeta { key_encoding_version: 2, ..meta },
        SidecarRebuildReason::EncodingVersion,
    );
}

#[test]
fn key_scheme_mismatch_discards_and_rebuilds() {
    // Index 1 is F64 (Fixed8); stamping VarKey flips the declared
    // scheme. The keys themselves are 8 bytes either way — only the
    // meta lies, which is exactly what the check exists for. The
    // entries re-encode as var (2-byte length prefixes), so the file
    // stays canonical and only the loader's scheme check can object.
    discard_leg(
        |meta| IdxSidecarMeta { fixed8: false, ..meta },
        SidecarRebuildReason::SchemeMismatch,
    );
}

/// `file` as the writers that stated no cut framed it: each index section
/// without its last meta field and the bit that says it is there, and a
/// footer that sums those sections.
fn framed_before_the_cut(file: &[u8]) -> Vec<u8> {
    const SECTION: usize = 9;
    const META: usize = 36;
    let crc = |old: &mut Vec<u8>, from: usize| {
        let crc = inf_simd::crc32c(&old[from..]);
        old.extend_from_slice(&crc.to_le_bytes());
        crc
    };
    let namespaces = u32::from_le_bytes(file[28..32].try_into().expect("four bytes")) as usize;
    let mut at = 32 + 4 * namespaces + 4;
    let mut old = file[..at].to_vec();
    let header_crc: [u8; 4] = file[at - 4..at].try_into().expect("four bytes");
    let mut digest = inf_foundation::hash64(&header_crc, 0x1CB0_0C4A_11D0_0D1E);
    while file[at] == 6 {
        let len = u32::from_le_bytes(file[at + 1..at + 5].try_into().expect("four")) as usize;
        let (from, body) = (old.len(), &file[at + SECTION..at + SECTION + len]);
        old.push(6);
        old.extend_from_slice(&(len as u32 - 8).to_le_bytes());
        old.extend_from_slice(&file[at + 5..at + SECTION]);
        old.extend_from_slice(&body[..META]);
        old[from + SECTION + 19] &= !0x10;
        old.extend_from_slice(&body[META + 8..]);
        digest = inf_foundation::hash64(&crc(&mut old, from).to_le_bytes(), digest);
        at += SECTION + len + 4;
    }
    // The footer: its digest is its last field, its own sum behind it.
    let from = old.len();
    old.extend_from_slice(&file[at..file.len() - 12]);
    old.extend_from_slice(&digest.to_le_bytes());
    crc(&mut old, from);
    old
}

/// ADR-0250 D2 — the old-version fixture, built in source (entry refs are
/// bound to the data directory's hash key, so checked-in bytes could not
/// boot): byte for byte what the writers of rules 0 and of rules 1 emitted.
/// It carries the two defect states those rules could leave behind: one
/// **stale** pair (no document holds it) and one **missing** pair. A
/// new-format round trip cannot show this. The loader must refuse the
/// stream for its rules, never trust its pairs.
#[test]
fn a_sidecar_written_under_older_maintenance_rules_is_discarded_and_rebuilt() {
    use SidecarRebuildReason::{ClockBehind, MaintenanceRules};
    // Under this binary's rules no writer leaves the cut out: a section that
    // states none is refused for it.
    for (rules, reason) in [(0, MaintenanceRules), (1, MaintenanceRules), (2, ClockBehind)] {
        an_older_sidecar_is_rebuilt(IdxSidecarRules::new(rules).expect("three bits"), reason);
    }
}

fn an_older_sidecar_is_rebuilt(rules: IdxSidecarRules, reason: SidecarRebuildReason) {
    let (ks1, corpus, _rng, now) = converged_fixture(60, 44);
    let (_, path_expr, key_type) = INDEXES[0];
    let mut pairs: Vec<(Vec<u8>, u64)> = tree_entries(&ks1, IndexId(1)).into_iter().collect();
    let missing = pairs.remove(pairs.len() / 2);
    let mut buf = IndexKeyBuf::new();
    index_key_encode(key_type, IndexScalar::F64(987_654.5), &mut buf).expect("encodes");
    let stale = (buf.as_bytes().to_vec(), KeyHasher::default().hash(b"doc:never-existed"));
    pairs.push(stale.clone());
    pairs.sort();

    let fs = MemFs::new();
    let dir = Path::new("/ckpt");
    fs.create_dir_all(dir).unwrap();
    let cfg = CkptConfig { section_bytes: 256, ..Default::default() };
    let at = Lsn::new(SegmentId(1), 64);
    let mut w = SyncIckWriter::create_v2(fs.clone(), dir, &cfg, 0, 1, at, &[NS.0]).expect("v2");
    let meta = IdxSidecarMeta {
        ns: NS.0,
        index_id: 1,
        generation: 1,
        key_encoding_version: INDEX_KEY_ENCODING_VERSION,
        fixed8: true,
        maint_rules: rules,
    };
    for (ordinal, (key, entry_ref)) in pairs.iter().enumerate() {
        w.append_idx_entry(&meta, ordinal as u64, key, *entry_ref).expect("entry");
    }
    w.append_idx_final(&meta, pairs.len() as u64).expect("final");
    w.finish().expect("finish");
    let path = dir.join(ick_file_name(1));
    let old = framed_before_the_cut(&fs.contents(&path).expect("the file"));
    let (fs, path) = (MemFs::new(), dir.join(ick_file_name(2)));
    fs.create_dir_all(dir).unwrap();
    fs.create_segment(&path, 0).expect("create").write_at(0, &old).expect("write");

    let mut ks2 = rebooted(&ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    let rows = commit(loader, &mut ks2);
    let row = rows.iter().find(|r| r.id == IndexId(1)).expect("row");
    assert_eq!(
        row.decision,
        SidecarBootDecision::Rebuilt { reason },
        "pairs maintained under older rules are never trusted"
    );
    backfill_to_convergence(&mut ks2, now);
    let rebuilt = tree_entries(&ks2, IndexId(1));
    assert_eq!(rebuilt, oracle_entries(&mut ks2, path_expr, key_type, now), "tree ≡ the model");
    assert!(rebuilt.contains(&missing), "the pair the old rules lost is back");
    assert!(!rebuilt.contains(&stale), "the pair the old rules leaked is gone");
}

#[test]
fn ordinal_gap_discards_and_rebuilds() {
    // A hole in the ordinal chain across sections — the shape an
    // unattributed damaged middle section leaves behind (ADR-0250 D4).
    let (ks1, corpus, _rng, now) = converged_fixture(60, 43);
    let fs = MemFs::new();
    let dir = Path::new("/ckpt");
    fs.create_dir_all(dir).unwrap();
    let mut w = SyncIckWriter::create_v2(
        fs.clone(),
        dir,
        &CkptConfig { section_bytes: 64, ..Default::default() },
        0,
        1,
        Lsn::new(SegmentId(1), 64),
        &[NS.0],
    )
    .expect("create v2");
    let meta = IdxSidecarMeta {
        ns: NS.0,
        index_id: 3, // $.qty — I64, Fixed8: 16-byte entries, 64-byte sections
        generation: 3,
        key_encoding_version: INDEX_KEY_ENCODING_VERSION,
        fixed8: true,
        maint_rules: inf_store::IDX_MAINT_RULES,
    };
    let mut pairs: Vec<(Vec<u8>, u64)> = Vec::new();
    let mut cursor = OrderedCursor::from_start();
    ks1.idx_sidecar_emit(NS, IndexId(3), &mut cursor, u32::MAX, |k, r| {
        pairs.push((k.to_vec(), r));
    });
    assert!(pairs.len() >= 12, "fixture large enough to span sections");
    // Emit 0..8 (two full 4-entry sections), then skip two ordinals.
    for (ordinal, (key, entry_ref)) in pairs.iter().take(8).enumerate() {
        w.append_idx_entry(&meta, ordinal as u64, key, *entry_ref).expect("entry");
    }
    for (at, (key, entry_ref)) in pairs.iter().enumerate().skip(10) {
        w.append_idx_entry(&meta, at as u64, key, *entry_ref).expect("entry");
    }
    w.append_idx_final(&meta, pairs.len() as u64).expect("final");
    w.finish().expect("finish");
    let path = dir.join(ick_file_name(1));

    let mut ks2 = rebooted(&ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    let rows = commit(loader, &mut ks2);
    let row = rows.iter().find(|r| r.id == IndexId(3)).expect("row");
    assert_eq!(
        row.decision,
        SidecarBootDecision::Rebuilt { reason: SidecarRebuildReason::NonContiguous }
    );
    backfill_to_convergence(&mut ks2, now);
    let (_, path_expr, key_type) = INDEXES[2];
    assert_eq!(tree_entries(&ks2, IndexId(3)), oracle_entries(&mut ks2, path_expr, key_type, now));
}

#[test]
fn cross_section_regression_discards_as_out_of_order() {
    // Sections individually canonical but mutually regressed — only the
    // loader's tree-maximum check (the append refusal) can see it.
    let (ks1, corpus, _rng, now) = converged_fixture(60, 44);
    let fs = MemFs::new();
    let dir = Path::new("/ckpt");
    fs.create_dir_all(dir).unwrap();
    let mut w = SyncIckWriter::create_v2(
        fs.clone(),
        dir,
        &CkptConfig { section_bytes: 64, ..Default::default() },
        0,
        1,
        Lsn::new(SegmentId(1), 64),
        &[NS.0],
    )
    .expect("create v2");
    let meta = IdxSidecarMeta {
        ns: NS.0,
        index_id: 3,
        generation: 3,
        key_encoding_version: INDEX_KEY_ENCODING_VERSION,
        fixed8: true,
        maint_rules: inf_store::IDX_MAINT_RULES,
    };
    let mut pairs: Vec<(Vec<u8>, u64)> = Vec::new();
    let mut cursor = OrderedCursor::from_start();
    ks1.idx_sidecar_emit(NS, IndexId(3), &mut cursor, u32::MAX, |k, r| {
        pairs.push((k.to_vec(), r));
    });
    // Sections of 4; swap the second section's pairs with the first —
    // ordinals stay contiguous, keys regress at the boundary.
    let mut reordered = pairs.clone();
    reordered.swap(0, 4);
    reordered.swap(1, 5);
    reordered.swap(2, 6);
    reordered.swap(3, 7);
    for (ordinal, (key, entry_ref)) in reordered.iter().enumerate() {
        // In-section ascension must hold for the writer; sections are 4
        // entries, and each swapped block is internally ascending.
        w.append_idx_entry(&meta, ordinal as u64, key, *entry_ref).expect("entry");
    }
    w.append_idx_final(&meta, reordered.len() as u64).expect("final");
    w.finish().expect("finish");
    let path = dir.join(ick_file_name(1));

    let mut ks2 = rebooted(&ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    let rows = commit(loader, &mut ks2);
    let row = rows.iter().find(|r| r.id == IndexId(3)).expect("row");
    assert_eq!(
        row.decision,
        SidecarBootDecision::Rebuilt { reason: SidecarRebuildReason::OutOfOrder }
    );
}

#[test]
fn missing_final_discards_as_incomplete() {
    // The abandoned-mid-emission shape (a drop/rebuild/degrade racing
    // the walk — ADR-0250 D1): entries, no FINAL.
    let (ks1, corpus, _rng, now) = converged_fixture(60, 45);
    let fs = MemFs::new();
    let dir = Path::new("/ckpt");
    fs.create_dir_all(dir).unwrap();
    let mut w = SyncIckWriter::create_v2(
        fs.clone(),
        dir,
        &CkptConfig { section_bytes: 256, ..Default::default() },
        0,
        1,
        Lsn::new(SegmentId(1), 64),
        &[NS.0],
    )
    .expect("create v2");
    let meta = IdxSidecarMeta {
        ns: NS.0,
        index_id: 3,
        generation: 3,
        key_encoding_version: INDEX_KEY_ENCODING_VERSION,
        fixed8: true,
        maint_rules: inf_store::IDX_MAINT_RULES,
    };
    let mut cursor = OrderedCursor::from_start();
    let mut pairs = Vec::new();
    ks1.idx_sidecar_emit(NS, IndexId(3), &mut cursor, 8, |k, r| pairs.push((k.to_vec(), r)));
    for (ordinal, (key, entry_ref)) in pairs.iter().enumerate() {
        w.append_idx_entry(&meta, ordinal as u64, key, *entry_ref).expect("entry");
    }
    w.finish().expect("finish — seals the FINAL-less tail section");
    let path = dir.join(ick_file_name(1));

    let mut ks2 = rebooted(&ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    let rows = commit(loader, &mut ks2);
    let row = rows.iter().find(|r| r.id == IndexId(3)).expect("row");
    assert_eq!(
        row.decision,
        SidecarBootDecision::Rebuilt { reason: SidecarRebuildReason::Incomplete }
    );
    assert_eq!(ks2.idx_tree(NS, IndexId(3)).map(|t| t.len()), Some(0));
}

#[test]
fn sections_after_final_discard_as_after_final() {
    let (ks1, corpus, _rng, now) = converged_fixture(60, 46);
    let fs = MemFs::new();
    let dir = Path::new("/ckpt");
    fs.create_dir_all(dir).unwrap();
    let mut w = SyncIckWriter::create_v2(
        fs.clone(),
        dir,
        &CkptConfig::default(),
        0,
        1,
        Lsn::new(SegmentId(1), 64),
        &[NS.0],
    )
    .expect("create v2");
    let meta = IdxSidecarMeta {
        ns: NS.0,
        index_id: 3,
        generation: 3,
        key_encoding_version: INDEX_KEY_ENCODING_VERSION,
        fixed8: true,
        maint_rules: inf_store::IDX_MAINT_RULES,
    };
    let mut cursor = OrderedCursor::from_start();
    let mut pairs = Vec::new();
    ks1.idx_sidecar_emit(NS, IndexId(3), &mut cursor, 8, |k, r| pairs.push((k.to_vec(), r)));
    for (ordinal, (key, entry_ref)) in pairs.iter().take(4).enumerate() {
        w.append_idx_entry(&meta, ordinal as u64, key, *entry_ref).expect("entry");
    }
    w.append_idx_final(&meta, 4).expect("final — seals");
    // A fresh section for the same index after its FINAL.
    for (ordinal, (key, entry_ref)) in pairs.iter().enumerate().skip(4) {
        w.append_idx_entry(&meta, ordinal as u64, key, *entry_ref).expect("entry");
    }
    w.append_idx_final(&meta, pairs.len() as u64).expect("second final");
    w.finish().expect("finish");
    let path = dir.join(ick_file_name(1));

    let mut ks2 = rebooted(&ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    let rows = commit(loader, &mut ks2);
    let row = rows.iter().find(|r| r.id == IndexId(3)).expect("row");
    assert_eq!(
        row.decision,
        SidecarBootDecision::Rebuilt { reason: SidecarRebuildReason::AfterFinal }
    );
}

// ---- legs 9 + 12: stale declarations and damage accounting ------------------

#[test]
fn stale_declaration_sections_are_swallowed() {
    let (mut ks1, corpus, _rng, now) = converged_fixture(60, 47);
    // Emit with index 1's id rewritten to one the catalog never held.
    let (fs, path) = emit_sidecars(
        &mut ks1,
        7,
        |_| {},
        |meta| {
            if meta.index_id == 1 { IdxSidecarMeta { index_id: 63, ..meta } } else { meta }
        },
    );
    let mut ks2 = rebooted(&ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    let rows = commit(loader, &mut ks2);
    // Index 1 has no stream (its sections went to the unknown id) —
    // honest NoSidecar; everything else loads; nothing crashes.
    let row = rows.iter().find(|r| r.id == IndexId(1)).expect("row");
    assert_eq!(
        row.decision,
        SidecarBootDecision::Rebuilt { reason: SidecarRebuildReason::NoSidecar }
    );
    assert_eq!(ks2.idx_sidecar_info().loaded, 3);
}

#[test]
fn damaged_sections_count_into_the_info_fold() {
    let (mut ks1, corpus, _rng, now) = converged_fixture(30, 48);
    let (fs, path) = emit_sidecars(&mut ks1, 7, |_| {}, |meta| meta);
    let mut ks2 = rebooted(&ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    loader.note_damaged();
    loader.note_damaged();
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    let _ = commit(loader, &mut ks2);
    assert_eq!(ks2.idx_sidecar_info().damaged_sections, 2);
}

// ---- leg 13: a veto raised by the tail outranks the load -----------------

/// F-L07-04 (full-codebase review, lane L07; ADR-0250 D6): a loaded
/// index whose tail replay raises the degraded veto commits
/// as a rebuild, never as converged + cell-`Ready`. The trip here is
/// replay's: a `JSON.SET` after the checkpoint written under the default
/// `doc_max_path_matches` and replayed by a node booted with a smaller
/// one. Live, a write over the node's own cap is refused at its admit
/// (ADR-0223 D5); a replayed record cannot be, so every live index
/// degrades behind the veto, which the commit must not launder into
/// `Ready`.
#[test]
fn a_tail_trip_after_the_load_commits_as_a_rebuild_not_ready() {
    let cfg = StoreConfig { doc_max_path_matches: 4, ..StoreConfig::default() };
    let (mut ks1, corpus, mut rng, mut now) =
        converged_fixture_with(StoreConfig::default(), 120, 0x5107);
    let (fs, path) = emit_sidecars(&mut ks1, 16, |_| {}, |meta| meta);
    now.0 += 1_000_000_000;

    // The tail, recorded exactly as the log holds it: a document of five
    // tags, within the live node's cap and over the rebooted node's four,
    // an overwrite that shrinks it back, ordinary traffic.
    let mut tail: Vec<TailOp> = Vec::new();
    let key = key_of(3);
    let flood = parse(r#"{"price":1,"name":"flood","qty":1,"tags":["a","b","c","d","e"]}"#);
    bracketed(&mut ks1, &[&key], |s| {
        let doc = CanonicalDoc::validate(&flood).expect("canonical fixture");
        s.json_set(&key, &doc, Default::default(), now).expect("within the live cap")
    });
    tail.push(TailOp::Doc(key.clone(), flood));
    for &(id, ..) in INDEXES {
        assert_eq!(ks1.idx_degraded(NS, IndexId(id)), Some(false), "live: within the cap {id}");
    }
    let small = parse(r#"{"price":2,"name":"small","qty":2,"tags":["a"]}"#);
    bracketed(&mut ks1, &[&key], |s| {
        let _ = s.json_set(
            &key,
            &CanonicalDoc::validate(&small).expect("canonical fixture"),
            Default::default(),
            now,
        );
    });
    tail.push(TailOp::Doc(key, small));
    for _ in 0..40 {
        live_op(&mut ks1, &mut rng, now, &mut tail);
        now.0 += 1_000_000;
    }

    // The fresh boot under the smaller cap: load, replay the
    // tail (the five tags trip the veto), commit.
    let mut ks2 = rebooted_with(cfg, &ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    replay_tail(&mut ks2, &tail, now);
    for &(id, ..) in INDEXES {
        assert_eq!(ks2.idx_degraded(NS, IndexId(id)), Some(true), "replay: the flood vetoed {id}");
    }
    // A replay's discard is no live refusal (ADR-0223 D19).
    let counters = ks2.idx_counters_total();
    let meters = (counters.meter_refused, counters.meter_removal_degraded);
    assert_eq!(meters, (0, 0), "an idx_meter counter moved in a replay");
    let rows = commit(loader, &mut ks2);

    // The commit gate: no index reports Ready over a vetoed tree — the
    // pre-fix shape is Loaded + Ready + veto set + a tree that stopped
    // tracking the tail at the trip (the wrong-answer class).
    for &(id, path_expr, key_type) in INDEXES {
        let state = ks2.idx_registry().cell_state(IndexId(id));
        let veto = ks2.idx_degraded(NS, IndexId(id));
        let tree = tree_entries(&ks2, IndexId(id)).len();
        let truth = oracle_entries(&mut ks2, path_expr, key_type, now).len();
        assert_ne!(
            state,
            Some(IndexState::Ready),
            "F-L07-04: index {id} committed cell-Ready with the veto {veto:?} \
             ({tree} tree entries vs {truth} derived)"
        );
    }
    for row in &rows {
        assert_eq!(
            row.decision,
            SidecarBootDecision::Rebuilt { reason: SidecarRebuildReason::Degraded },
            "index {} records the veto as its rebuild reason (L10)",
            row.id.0
        );
        assert!(row.was_ready, "the downgrade is the loud case");
    }
    for &(id, ..) in INDEXES {
        assert_eq!(ks2.idx_registry().cell_state(IndexId(id)), Some(IndexState::Backfilling));
        assert_eq!(ks2.idx_degraded(NS, IndexId(id)), Some(false), "discharged: boot-fresh");
        assert!(tree_entries(&ks2, IndexId(id)).is_empty(), "the suspect tree is gone");
    }
    let info = ks2.idx_sidecar_info();
    assert_eq!((info.loaded, info.rebuilt, info.damaged_sections), (0, 4, 0));
    // Discharged, each is queued and kept as the boot seeded it (ADR-0223
    // D18): step 4 counts it, so a state index 4 cannot hold is refused.
    let lowered = MaintLimits { insert_entries_max: 1_024, ..MaintLimits::SHIPPED };
    ks2.ns_store_mut(NS).expect("registered").maint_limits_for_test(lowered);
    let wide = wide_doc();
    let key = key_of(7);
    let answer = bracketed(&mut ks2, &[&key], |s| {
        let doc = CanonicalDoc::validate(&wide).expect("canonical fixture");
        s.json_set(&key, &doc, Default::default(), now)
    });
    let red = "a served index parked by an accepted write, after a tail's discard";
    assert!(answer.is_err(), "{red}");
    ks2.ns_store_mut(NS).expect("registered").maint_limits_for_test(MaintLimits::SHIPPED);

    // The S05 machine rebuilds from zero and converges to the oracle —
    // the trees serve the post-tail store, the flood long overwritten.
    backfill_to_convergence(&mut ks2, now);
    for &(id, path_expr, key_type) in INDEXES {
        assert_eq!(ks2.idx_registry().cell_state(IndexId(id)), Some(IndexState::Ready));
        assert_eq!(ks2.idx_degraded(NS, IndexId(id)), Some(false));
        assert_eq!(
            tree_entries(&ks2, IndexId(id)),
            oracle_entries(&mut ks2, path_expr, key_type, now),
            "index {id} diverged from the oracle after the degraded-tail rebuild"
        );
    }
}

// ---- a replay's loaded trees: holders of the tail, unarmed (ADR-0223 D19) ----

/// A sidecar's tree is cut after the images, so its tail may remove an entry
/// the tree no longer holds: the loaded tree is the tail's holder with no
/// strict assert armed, and commits converged and exact. The document `gone`
/// is in the images and not in the trees (written and deleted between the
/// two cuts); the tail's `ExpireAt` reaps it.
#[test]
fn a_loaded_tree_takes_a_tail_it_already_holds() {
    let (mut ks1, mut corpus, _rng, mut now) = converged_fixture(40, 0x5108);
    let gone = b"doc:gone".to_vec();
    corpus.push((gone.clone(), parse(r#"{"price":1.5,"name":"gone","qty":1,"tags":["g"]}"#)));
    let (fs, path) = emit_sidecars(&mut ks1, 16, |_| {}, |meta| meta);
    now.0 += 1_000_000_000;

    let mut ks2 = rebooted(&ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    for &(id, ..) in INDEXES {
        let phase = ks2.idx_phase(NS, IndexId(id));
        assert_eq!(phase, Some(AttachState::Loaded), "index {id} loaded before the tail");
    }
    let reap = RecordView::ExpireAt { ns: NS, at_unix_ms: 1, key: &gone };
    inf_store::drive_record(&mut ks2, &reap, now, ANCHOR, &mut NoSpill, u64::MAX)
        .expect("tail replay");
    let mut store = ks2.ns_store_mut(NS).expect("registered");
    assert!(store.json_get(&gone, now).expect("read").is_none(), "VACUOUS: the tail reaped it");
    let rows = commit(loader, &mut ks2);
    for row in &rows {
        let loaded = matches!(row.decision, SidecarBootDecision::Loaded { .. });
        assert!(loaded, "index {} loads: {:?}", row.id.0, row.decision);
    }
    for &(id, path_expr, key_type) in INDEXES {
        assert_eq!(ks2.idx_phase(NS, IndexId(id)), Some(AttachState::Converged));
        assert_eq!(
            tree_entries(&ks2, IndexId(id)),
            oracle_entries(&mut ks2, path_expr, key_type, now),
            "index {id} diverged from the oracle after its tail"
        );
    }
}

// ---- a document whose deadline passes between its writes and the boot ----

/// Where the boot meets the dated document's records.
#[derive(Copy, Clone, Debug)]
enum Dated {
    /// Its image, and nothing of it in the tail.
    Imaged,
    /// Its image, and in the tail a full image with no deadline.
    Replaced,
    /// Its image, and in the tail a delta the sidecars were cut after.
    Patched,
    /// The same delta, the document's first image and deadline in the tail too.
    PatchedInTheTail,
    /// The same tail over an image with no deadline, so the document is live
    /// when its rows load.
    StampedInTheTail,
}

impl Dated {
    const ALL: [Dated; 5] = [
        Dated::Imaged,
        Dated::Replaced,
        Dated::Patched,
        Dated::PatchedInTheTail,
        Dated::StampedInTheTail,
    ];
}

/// A document takes a deadline live, and its later write, before or after the
/// sidecars are cut; the node boots `past` the deadline. The keyspace right
/// after the trees commit, their decisions, and the boot's clock.
fn booted_past_a_deadline(
    dated: Dated,
    anchor: WallAnchor,
) -> (Keyspace, Vec<inf_store::SidecarBootRow>, Nanos) {
    let (mut ks1, mut corpus, _rng, now) = converged_fixture(40, 0x5110);
    let key = key_of(3);
    let doc = |qty| parse(&format!(r#"{{"price":1.5,"name":"dated","qty":{qty},"tags":["d"]}}"#));
    let deadline = inf_store::InternalDeadline::At(Nanos(now.0 + 100_000_000));
    let set = |ks: &mut Keyspace, idoc: &[u8]| {
        let idoc = CanonicalDoc::validate(idoc).expect("canonical fixture");
        bracketed(ks, &[&key], |s| s.json_set(&key, &idoc, Default::default(), now)).expect("set");
    };
    set(&mut ks1, &doc(7));
    let mut live = ks1.ns_store_mut(NS).expect("registered");
    assert!(live.expire(&key, Some(deadline), inf_store::ExpireCond::Always, now));

    let program = compile(b"$.qty").expect("valid path");
    let op = inf_doc::ApplyOp::NumIncrBy(inf_doc::Number::I64(5));
    let mut operand = Vec::new();
    let opcode = inf_doc::encode_apply_op(&op, &mut operand) as u8;
    if matches!(dated, Dated::Patched | Dated::PatchedInTheTail | Dated::StampedInTheTail) {
        bracketed(&mut ks1, &[&key], |s| s.json_patch_scalar(&key, &program, &op, now))
            .expect("patched");
    }
    let (fs, path) = emit_sidecars(&mut ks1, 16, |_| {}, |meta| meta);

    let (first, replaced) = (doc(7), doc(1_001));
    let next = DocLineage::new(2).expect("not zero");
    let image = RecordView::DocFull {
        ns: NS,
        key: &key,
        lineage: DocLineage::FIRST,
        version: 1,
        idoc: &first,
    };
    // The boot's anchor says where the deadline of 1,100 ms falls.
    let expire = RecordView::ExpireAt { ns: NS, at_unix_ms: 1_100, key: &key };
    let full =
        RecordView::DocFull { ns: NS, key: &key, lineage: next, version: 1, idoc: &replaced };
    let delta = RecordView::DocDelta {
        ns: NS,
        key: &key,
        lineage: DocLineage::FIRST,
        base_version: 1,
        match_count: 1,
        post_len: first.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    let (images, tail): (&[RecordView<'_>], &[RecordView<'_>]) = match dated {
        Dated::Imaged => (&[image, expire], &[]),
        Dated::Replaced => (&[image, expire], &[full]),
        Dated::Patched => (&[image, expire], &[delta]),
        Dated::PatchedInTheTail => (&[], &[image, expire, delta]),
        Dated::StampedInTheTail => (&[image], &[image, expire, delta]),
    };
    corpus.remove(3);
    let boot = Nanos(now.0 + 1_000_000_000);
    let mut ks2 = rebooted(&ks1, &corpus, boot);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    let replay = |ks: &mut Keyspace, records: &[RecordView<'_>]| {
        for record in records {
            inf_store::drive_record(ks, record, boot, anchor, &mut NoSpill, u64::MAX)
                .expect("replay");
        }
    };
    replay(&mut ks2, images);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    replay(&mut ks2, tail);
    let rows = commit(loader, &mut ks2);
    (ks2, rows, boot)
}

/// The sidecars of a checkpoint hold the rows of a document its image dates,
/// and the boot that loads both reads the deadline as past: the document is
/// gone, and each of its rows with it, whatever the tail holds of it.
#[test]
fn a_deadline_past_at_the_boot_takes_the_documents_rows() {
    // On the boot's clock, and before its origin.
    let anchors = [ANCHOR, WallAnchor { internal_ms: 0, unix_ms: 2_000 }];
    let mut faults = Vec::new();
    for (dated, anchor) in
        Dated::ALL.into_iter().flat_map(|dated| anchors.map(|anchor| (dated, anchor)))
    {
        let (mut ks2, rows, boot) = booted_past_a_deadline(dated, anchor);
        for row in &rows {
            let loaded = matches!(row.decision, SidecarBootDecision::Loaded { .. });
            assert!(loaded, "{dated:?}: index {} loads: {:?}", row.id.0, row.decision);
        }
        for &(id, path_expr, key_type) in INDEXES {
            let tree = tree_entries(&ks2, IndexId(id));
            let truth = oracle_entries(&mut ks2, path_expr, key_type, boot);
            let (stale, missing) = (&tree - &truth, &truth - &tree);
            if !(stale.is_empty() && missing.is_empty()) {
                let (stale, missing) = (stale.len(), missing.len());
                faults.push(format!(
                    "{dated:?}, origin {}: index {id}: {stale} stale, {missing} missing",
                    anchor.unix_ms
                ));
            }
        }
        let mut store = ks2.ns_store_mut(NS).expect("registered");
        let held = store.json_get(&key_of(3), boot).expect("read").is_some();
        assert_eq!(held, matches!(dated, Dated::Replaced), "{dated:?}: the document itself");
    }
    assert!(faults.is_empty(), "{faults:#?}");
}

/// The same boots, and the key written again after each: no row of the values
/// it held before the boot denotes it, so a range over them passes it by. A
/// read takes a row's lone member to hold the row's value.
#[test]
fn a_key_written_again_is_not_read_under_a_value_it_held_before_the_boot() {
    let key = key_of(3);
    let qty = IndexId(3);
    let mut faults = Vec::new();
    for dated in Dated::ALL {
        let (mut ks2, _, boot) = booted_past_a_deadline(dated, ANCHOR);
        ks2.idx_set_catalog_state(qty, IndexState::Ready).expect("every cell committed");
        let again = parse(r#"{"price":2,"name":"again","qty":555,"tags":[]}"#);
        let again = CanonicalDoc::validate(&again).expect("canonical fixture");
        bracketed(&mut ks2, &[&key], |s| s.json_set(&key, &again, Default::default(), boot))
            .expect("set");
        let hash = KeyHasher::default().hash(&key);
        let rows = tree_entries(&ks2, qty);
        let mut buf = IndexKeyBuf::new();
        index_key_encode(IndexKeyType::I64, IndexScalar::I64(555), &mut buf).expect("encodes");
        let binding = inf_store::IndexBinding { id: qty, generation: 3 };
        for (value, _) in rows.iter().filter(|row| row.1 == hash && row.0 != buf.as_bytes()) {
            let read = ks2.with_index(NS, binding, boot, |view| {
                let mut meter = EntryMeter::new();
                match view.resolve(value, inf_store::PkRef::from_raw(hash), &mut meter) {
                    Ok(inf_store::Resolved::Members(members)) => members.len(),
                    _ => 0,
                }
            });
            faults.push(format!("{dated:?}: the row {value:02x?} serves {read:?} document"));
        }
    }
    assert!(faults.is_empty(), "{faults:#?}");
}

/// A document whose 1,100 tags pass a B of 1,024 for `$.tags[*]` alone.
fn wide_doc() -> Vec<u8> {
    let tags = (0..1_100).map(|n| format!(r#""t{n}""#)).collect::<Vec<_>>().join(",");
    parse(&format!(r#"{{"price":1,"name":"wide","qty":1,"tags":[{tags}]}}"#))
}

/// A converged node's sidecars, a reboot that loads them, and its loader.
fn booted(seed: u64) -> (Keyspace, Keyspace, SidecarLoader, Nanos) {
    booted_with(StoreConfig::default(), seed)
}

/// `booted`, the reboot under `cfg`.
fn booted_with(cfg: StoreConfig, seed: u64) -> (Keyspace, Keyspace, SidecarLoader, Nanos) {
    let (mut ks1, corpus, _rng, mut now) = converged_fixture(40, seed);
    let (fs, path) = emit_sidecars(&mut ks1, 16, |_| {}, |meta| meta);
    now.0 += 1_000_000_000;
    let mut ks2 = rebooted_with(cfg, &ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    (ks1, ks2, loader, now)
}

/// Row 18 (ADR-0223 D19): a tail's state meets the ceiling, never the
/// namespace's B: a document admitted under a higher B, replayed under a
/// lowered one, keeps every loaded tree, which commits exact.
#[test]
fn a_tail_state_past_a_lowered_b_keeps_the_loaded_trees() {
    let (_, mut ks2, loader, now) = booted(0x5109);
    let lowered = MaintLimits { insert_entries_max: 1_024, ..MaintLimits::SHIPPED };
    ks2.ns_store_mut(NS).expect("registered").maint_limits_for_test(lowered);
    replay_tail(&mut ks2, &[TailOp::Doc(key_of(3), wide_doc())], now);
    let rows = commit(loader, &mut ks2);
    for row in &rows {
        let loaded = matches!(row.decision, SidecarBootDecision::Loaded { .. });
        assert!(loaded, "a loaded tree discarded by a lowered B: {} {:?}", row.id.0, row.decision);
    }
    for &(id, path_expr, key_type) in INDEXES {
        assert_eq!(ks2.idx_phase(NS, IndexId(id)), Some(AttachState::Converged));
        let tree = tree_entries(&ks2, IndexId(id));
        assert_eq!(tree, oracle_entries(&mut ks2, path_expr, key_type, now), "index {id}");
    }
}

/// Row 23 (ADR-0223 D19): a replay cannot refuse a record. One tail record,
/// and no other, whose post-image passes the rebooted node's match cap of four
/// stops every loaded tree: each is vetoed and rebuilt, and the record applies.
#[test]
fn one_refused_tail_record_discards_every_loaded_tree() {
    let cfg = StoreConfig { doc_max_path_matches: 4, ..StoreConfig::default() };
    let (_, mut ks2, loader, now) = booted_with(cfg, 0x510B);
    let key = key_of(1_000);
    let flood = parse(r#"{"price":1,"name":"flood","qty":1,"tags":["a","b","c","d","e"]}"#);
    replay_tail(&mut ks2, &[TailOp::Doc(key.clone(), flood)], now);
    let mut store = ks2.ns_store_mut(NS).expect("registered");
    assert!(store.json_get(&key, now).expect("read").is_some(), "the refused record applied");
    for &(id, ..) in INDEXES {
        let vetoed = ks2.idx_degraded(NS, IndexId(id)) == Some(true);
        assert!(vetoed, "a loaded tree kept after a refused record: index {id}");
    }
    let rows = commit(loader, &mut ks2);
    let degraded = SidecarBootDecision::Rebuilt { reason: SidecarRebuildReason::Degraded };
    assert!(rows.iter().all(|row| row.decision == degraded), "each rebuilt: {rows:?}");
}

/// Row 8 (ADR-0223 D19): a replay's hook moves no `idx_meter_*` counter. A
/// tail's `ExpireAt` reaps a document whose entries pass a lowered removal
/// start: the hook's meter is spent, so every loaded tree is discarded, and
/// `idx_meter_removal_degraded` stays 0.
#[test]
fn a_replay_s_spent_hook_counts_no_meter() {
    let (_, mut ks2, loader, now) = booted(0x510C);
    let lowered = MaintLimits { removal_entries_max: 1, ..MaintLimits::SHIPPED };
    ks2.ns_store_mut(NS).expect("registered").maint_limits_for_test(lowered);
    let key = key_of(3);
    let reap = RecordView::ExpireAt { ns: NS, at_unix_ms: 1, key: &key };
    inf_store::drive_record(&mut ks2, &reap, now, ANCHOR, &mut NoSpill, u64::MAX)
        .expect("tail replay");
    let counters = ks2.idx_counters_total();
    let meters = (counters.meter_refused, counters.meter_removal_degraded);
    assert_eq!(meters, (0, 0), "an idx_meter counter moved in a replay's hook");
    let mut store = ks2.ns_store_mut(NS).expect("registered");
    assert!(store.json_get(&key, now).expect("read").is_none(), "VACUOUS: the tail reaped it");
    for &(id, ..) in INDEXES {
        let stopped = ks2.idx_degraded(NS, IndexId(id)) == Some(true);
        assert!(stopped, "VACUOUS: the spent hook stopped index {id}");
    }
    let rows = commit(loader, &mut ks2);
    let degraded = SidecarBootDecision::Rebuilt { reason: SidecarRebuildReason::Degraded };
    assert!(rows.iter().all(|row| row.decision == degraded), "each rebuilt: {rows:?}");
}

/// A document of `count` zeros in `$.a`: `$.a[*].z` and `$.a[*].w` charge
/// each element and yield no entry.
fn zeros_doc(count: u64) -> Vec<u8> {
    let mut json = String::from(r#"{"a":[0"#);
    for _ in 1..count {
        json.push_str(",0");
    }
    json.push_str("]}");
    parse(&json)
}

/// What `path` charges on the removal meter for `zeros_doc(count)`.
fn zeros_charge(ks: &mut Keyspace, path: &str, count: u64, now: Nanos) -> u64 {
    let mut store = ks.ns_store_mut(NS).expect("registered");
    let idoc = zeros_doc(count);
    let doc = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    store.json_set(b"probe", &doc, Default::default(), now).expect("set");
    let read = store.json_get(b"probe", now).expect("read").expect("stored");
    let program = compile(path.as_bytes()).expect("valid path");
    let mut meter = EntryMeter::new();
    eval(&program, read.root, &EvalLimits::default(), &mut meter).expect("under the ceiling");
    let charged = EntryMeter::new().left() - meter.left();
    assert!(store.del(b"probe", now), "the probe deleted");
    charged
}

/// ADR-0223 D15, D19: at shipped limits a tail passes the ceiling. Index 1
/// alone charges a stored document under 2²², so it is admitted; the images
/// are cut, index 2 is created, the document deleted before index 2's walk,
/// and index 2 converges; sidecars, a crash. At boot the tail's `DEL`
/// charges both loaded trees past 2²² on one removal meter: the replay
/// sweeps, and every loaded tree is discarded and rebuilt.
#[test]
fn a_tail_pre_image_past_the_ceiling_sweeps_the_loaded_trees() {
    let mut ks1 = durable_keyspace();
    let now = Nanos(1_000_000_000);
    // The smallest document that one index charges under the ceiling and
    // two past it: a charge of `per` an element and `base` a document.
    let (one, two) =
        (zeros_charge(&mut ks1, "$.a[*].z", 1, now), zeros_charge(&mut ks1, "$.a[*].z", 2, now));
    let (per, base) = (two - one, 2 * one - two);
    let ceiling = EntryMeter::new().left();
    let count = (ceiling - 2 * base) / (2 * per) + 1;
    assert!(2 * (per * count + base) > ceiling && per * count + base <= ceiling, "the arithmetic");
    let declare = |ks: &mut Keyspace, id: u32, path: &str| {
        let program = compile(path.as_bytes()).expect("valid path").as_bytes().to_vec();
        let spec = IndexSpec {
            id: IndexId(id),
            generation: u64::from(id),
            ns: NS,
            name: format!("idx-{id}").into_bytes(),
            program,
            key_type: IndexKeyType::F64,
            state: IndexState::Declared,
        };
        ks.idx_create(spec).expect("declare");
    };
    let small = parse(r#"{"a":[{"z":1,"w":2}]}"#);
    let doc = CanonicalDoc::validate(&small).expect("canonical fixture");
    let (key, wide) = (key_of(0), key_of(1));
    bracketed(&mut ks1, &[&key], |store| store.json_set(&key, &doc, Default::default(), now))
        .expect("set");
    declare(&mut ks1, 1, "$.a[*].z");
    backfill_to_convergence(&mut ks1, now);
    let idoc = zeros_doc(count);
    let doc = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    let answer =
        bracketed(&mut ks1, &[&wide], |store| store.json_set(&wide, &doc, Default::default(), now));
    assert!(answer.is_ok(), "index 1 alone admits the wide document: {answer:?}");
    // The images' cut: both documents stored, index 2 not yet declared.
    let corpus = vec![(key.clone(), small), (wide.clone(), idoc)];
    declare(&mut ks1, 2, "$.a[*].w");
    assert!(bracketed(&mut ks1, &[&wide], |store| store.del(&wide, now)), "the `DEL`");
    backfill_to_convergence(&mut ks1, now);
    for id in [1, 2] {
        ks1.idx_set_catalog_state(IndexId(id), IndexState::Ready).expect("flip");
    }
    let (fs, path) = emit_sidecars(&mut ks1, 16, |_| {}, |meta| meta);
    let mut ks2 = rebooted(&ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    replay_tail(&mut ks2, &[TailOp::Del(wide.clone())], now);
    let mut store = ks2.ns_store_mut(NS).expect("registered");
    assert!(store.json_get(&wide, now).expect("read").is_none(), "the tail's `DEL` applied");
    for id in [1, 2] {
        let stopped = ks2.idx_degraded(NS, IndexId(id)) == Some(true);
        assert!(stopped, "VACUOUS: the replay did not sweep loaded index {id}");
    }
    let rows = commit(loader, &mut ks2);
    let degraded = SidecarBootDecision::Rebuilt { reason: SidecarRebuildReason::Degraded };
    assert_eq!(rows.len(), 2, "VACUOUS: both trees loaded: {rows:?}");
    assert!(rows.iter().all(|row| row.decision == degraded), "each rebuilt: {rows:?}");
}

/// Twelve keys of one forced 64-bit alias (`collision-oracle`, ADR-0232 D3):
/// one group, past the eight members an enumeration confirms.
fn family_key_of(i: u64) -> Vec<u8> {
    let group: u64 = 0x5107;
    let member = u8::try_from(i).expect("a dozen members");
    let mut key = inf_store::COLLISION_KEY_PREFIX.to_vec();
    key.extend_from_slice(&group.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes());
    key.extend_from_slice(&group.to_le_bytes());
    key.extend_from_slice(&[b'a' + member; 16]);
    key
}

/// Row 37 (ADR-0223 D19): a replay's commit half whose diff enumerates an
/// alias group past its bound, `Over`, stops every loaded tree: each is
/// discarded and rebuilt, none served.
#[test]
fn a_tail_over_in_the_commit_half_discards_every_loaded_tree() {
    let (mut ks1, corpus, _rng, mut now) =
        converged_fixture_over(family_key_of, StoreConfig::default(), 12, 0x510D);
    let (fs, path) = emit_sidecars(&mut ks1, 16, |_| {}, |meta| meta);
    now.0 += 1_000_000_000;
    let mut ks2 = rebooted(&ks1, &corpus, now);
    let mut loader = SidecarLoader::open(&mut ks2, now, ANCHOR);
    load_sections(&mut loader, &mut ks2, &fs, &path);
    loader.finish_load(&mut ks2);
    let doc = parse(r#"{"price":3.5,"name":"over","qty":3,"tags":["o"]}"#);
    replay_tail(&mut ks2, &[TailOp::Doc(family_key_of(0), doc)], now);
    let over = ks2.idx_counters_total().alias_walk_over;
    assert_eq!(over, 1, "VACUOUS: the commit half's walk is Over");
    let rows = commit(loader, &mut ks2);
    for &(id, ..) in INDEXES {
        let served = ks2.idx_phase(NS, IndexId(id)) == Some(AttachState::Converged);
        assert!(!served, "a loaded tree served after a stop in its tail: index {id}");
    }
    let degraded = SidecarBootDecision::Rebuilt { reason: SidecarRebuildReason::Degraded };
    assert!(rows.iter().all(|row| row.decision == degraded), "each rebuilt: {rows:?}");
}

/// Row 37 (ADR-0223 D19): a stop in a replay's commit half, the trip, is
/// every loaded tree's: each is discarded and rebuilt, none served.
#[test]
fn a_tail_trip_in_the_commit_half_discards_every_loaded_tree() {
    use inf_foundation::fault::{self, FaultSpec};
    use inf_store::fault::IDX_APPLY_TRIP;
    let (_, mut ks2, loader, now) = booted(0x510A);
    let doc = parse(r#"{"price":3.5,"name":"tripped","qty":3,"tags":["t"]}"#);
    fault::arm(IDX_APPLY_TRIP, FaultSpec::Always);
    replay_tail(&mut ks2, &[TailOp::Doc(key_of(5), doc)], now);
    let fired = fault::fired(IDX_APPLY_TRIP);
    fault::disarm(IDX_APPLY_TRIP);
    assert!(fired > 0, "VACUOUS: the replay's commit half tripped");
    let rows = commit(loader, &mut ks2);
    for &(id, ..) in INDEXES {
        let served = ks2.idx_phase(NS, IndexId(id)) == Some(AttachState::Converged);
        assert!(!served, "a loaded tree served after a stop in its tail: index {id}");
    }
    let degraded = SidecarBootDecision::Rebuilt { reason: SidecarRebuildReason::Degraded };
    assert!(rows.iter().all(|row| row.decision == degraded), "each rebuilt: {rows:?}");
}
