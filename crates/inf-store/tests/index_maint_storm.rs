//! M4.5-S04 — the maintenance hook's correctness suite (plan S04 ACs;
//! contract ADR-0072 D3/D5/D6/D7, mechanics ADR-0139).
//!
//! The compass property is **local equivalence**: after any interleaving
//! of mutations, expiry, and eviction, every attached tree's contents
//! equal the entries derived from scratch off the live documents — the
//! same derivation the DST oracle (S15) uses, implemented here
//! independently of the hook (a second implementation on purpose: the
//! oracle side re-derives evaluation + coercion + encoding from public
//! APIs, so a hook bug cannot hide in shared code).
//!
//! The big storm follows the `ordered_storm` precedent: deterministic
//! seeds, 10⁶ ops in the release lane with the full from-scratch oracle
//! every 4 Ki ops and at the end; the always-check lane (every op) runs
//! a smaller storm in every profile. Churn legs drive the TTL wheel and
//! both eviction shapes — removal sites are mutation sources, proven,
//! not assumed (plan §3.3).

#![allow(
    clippy::disallowed_methods,
    reason = "test target: each call starts its own entry meter, not cell code"
)]
#![cfg(feature = "doc")]

#[path = "../../../tests/crash-matrix/receipt.rs"]
mod receipt;

use std::collections::BTreeSet;

use inf_doc::path::{EntryMeter, EvalLimits, compile, eval};
use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::time::Nanos;
use inf_store::KeyHasher;
use inf_store::NoSpill;
use inf_store::{
    AttachState, BackfillBudget, EvictBudget, EvictionPolicy, ExpiryBudget, IndexId, IndexKeyBuf,
    IndexKeyType, IndexScalar, IndexSpec, IndexState, Keyspace, NsId, OrderedCursor,
    OrderedMapMemory, PathMutation, PressureConfig, SetOptions, StoreConfig, TrimAllowance,
    WriteClass, index_key_encode,
};

// ---- deterministic driver ---------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // SplitMix64 — the house L7 posture: seeds in the test, never
        // ambient randomness.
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

/// One indexed namespace under test: id, path text, declared type.
const INDEXES: &[(u32, &str, IndexKeyType)] = &[
    (1, "$.price", IndexKeyType::F64),
    (2, "$.name", IndexKeyType::Utf8),
    (3, "$.qty", IndexKeyType::I64),
    (4, "$.tags[*]", IndexKeyType::Utf8),
];

fn fixture(ns: NsId) -> Keyspace {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for &(id, path, key_type) in INDEXES {
        let program = compile(path.as_bytes()).expect("valid path").as_bytes().to_vec();
        ks.idx_create(IndexSpec {
            id: IndexId(id),
            generation: u64::from(id),
            ns,
            name: format!("idx-{id}").into_bytes(),
            program,
            key_type,
            state: IndexState::Declared,
        })
        .expect("declare");
    }
    walk_empty(&mut ks, ns, INDEXES.iter().map(|&(id, ..)| id));
    ks
}

/// One tick walks every index of `ids` over `ns`'s store, empty, before any
/// write: a queued index measures no write, so each must be converged.
fn walk_empty(ks: &mut Keyspace, ns: NsId, ids: impl IntoIterator<Item = u32>) {
    ks.idx_backfill_tick(Nanos(1_000_000_000), BackfillBudget::default());
    for id in ids {
        let phase = ks.idx_phase(ns, IndexId(id));
        assert_eq!(phase, Some(AttachState::Converged), "index {id} walked the empty store");
    }
}

/// A durable named namespace carrying the same index set (the replay
/// arm's host — defaults never log, L2).
fn durable_fixture(ns: NsId) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    ks.ns_create(
        inf_store::NsSpec {
            id: ns,
            name: b"ledger".to_vec(),
            mode: inf_store::NsMode::Durable,
            fsync: Some(inf_store::FsyncClass::Always),
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: None,
        },
        &census,
    )
    .expect("create durable ns");
    for &(id, path, key_type) in INDEXES {
        let program = compile(path.as_bytes()).expect("valid path").as_bytes().to_vec();
        ks.idx_create(IndexSpec {
            id: IndexId(id),
            generation: u64::from(id),
            ns,
            name: format!("idx-{id}").into_bytes(),
            program,
            key_type,
            state: IndexState::Declared,
        })
        .expect("declare");
    }
    walk_empty(&mut ks, ns, INDEXES.iter().map(|&(id, ..)| id));
    ks
}

/// Drive one mutation through the bracket exactly as the plane does
/// (ADR-0072 D3): pre-half → mutate → commit-half. The mutation runs
/// even when the pre-half refuses — tests that want refusal semantics
/// call the halves directly instead.
fn bracketed<R>(
    ks: &mut Keyspace,
    ns: NsId,
    keys: &[&[u8]],
    path: Option<&str>,
    mutate: impl FnOnce(&mut inf_store::StoreMut<'_>) -> R,
) -> R {
    // Every path these rows write changes what it names in place.
    let program = path.map(|p| PathMutation {
        program: compile(p.as_bytes()).expect("valid path"),
        class: WriteClass::Keeps,
    });
    ks.idx_bracket_enter(ns).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(ns, keys, program.as_ref()).expect("reservation headroom");
    let mut store = if ns.0 < inf_store::FIRST_NAMED_NS_ID {
        ks.db_mut(ns.0 as usize)
    } else {
        ks.ns_store_mut(ns).expect("named store exists")
    };
    let result = mutate(&mut store);
    ks.idx_bracket_commit(ns, bracket);
    ks.idx_bracket_exit(ns);
    result
}

// ---- the from-scratch oracle ------------------------------------------------

/// Entries one live document contributes to one index — derived from
/// public APIs only (independent of the hook's implementation).
fn doc_entries(
    store: &mut inf_store::StoreMut<'_>,
    key: &[u8],
    path: &str,
    key_type: IndexKeyType,
    now: Nanos,
    out: &mut BTreeSet<(Vec<u8>, u64)>,
) {
    let Ok(Some(read)) = store.json_get(key, now) else { return };
    let program = compile(path.as_bytes()).expect("valid path");
    let mut meter = EntryMeter::new();
    let evaluation =
        eval(&program, read.root, &EvalLimits::default(), &mut meter).expect("test docs are small");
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
            out.insert((buf.as_bytes().to_vec(), hash));
        }
    }
}

/// The scan-derived truth for one index (plan §3.3: an index is over
/// *live* documents).
fn oracle_entries(
    ks: &mut Keyspace,
    ns: NsId,
    path: &str,
    key_type: IndexKeyType,
    now: Nanos,
) -> BTreeSet<(Vec<u8>, u64)> {
    let mut store = ks.db_mut(ns.0 as usize);
    let mut keys: Vec<Vec<u8>> = Vec::new();
    let mut cursor = 0u64;
    loop {
        cursor = store.scan(cursor, 512, now, |k| keys.push(k.to_vec()));
        if cursor == 0 {
            break;
        }
    }
    let mut expected = BTreeSet::new();
    for key in &keys {
        doc_entries(&mut store, key, path, key_type, now, &mut expected);
    }
    expected
}

fn tree_entries(ks: &Keyspace, ns: NsId, id: IndexId) -> BTreeSet<(Vec<u8>, u64)> {
    let mut out = BTreeSet::new();
    let Some(tree) = ks.idx_tree(ns, id) else { return out };
    let mut cursor = OrderedCursor::from_start();
    while let Some((key, entry_ref)) = tree.cursor_next(&mut cursor) {
        out.insert((key.to_vec(), entry_ref.to_raw()));
    }
    out
}

/// The local equivalence property (the S04 compass): every tree ≡ its
/// from-scratch derivation, and tree cardinality ≡ attribution.
fn assert_equivalence(ks: &mut Keyspace, ns: NsId, now: Nanos, context: &str) {
    for &(id, path, key_type) in INDEXES {
        let expected = oracle_entries(ks, ns, path, key_type, now);
        let actual = tree_entries(ks, ns, IndexId(id));
        assert_eq!(
            actual, expected,
            "{context}: index {id} ({path}) diverged from scan-derived truth"
        );
    }
}

// ---- corpus -----------------------------------------------------------------

/// A doc whose fields exercise every index: numeric coercion pairs on
/// `price`, strings on `name`, integers on `qty`, and a multi-match
/// array with deliberate duplicates on `tags` (the classic dedup case).
fn random_doc(rng: &mut Rng) -> String {
    let price = match rng.below(5) {
        0 => format!("{}", rng.below(100)),   // i64 into an f64 index
        1 => format!("{}.5", rng.below(100)), // fractional
        2 => "\"not-a-number\"".to_string(),  // sparse (type mismatch)
        3 => format!("{}", (1u64 << 60) + 1), // inexact in f64 (counted)
        _ => format!("-{}.25", rng.below(50)),
    };
    let name = match rng.below(4) {
        0 => "\"alpha\"",
        1 => "\"beta\"",
        2 => "null", // sparse (null-absent)
        _ => "\"gamma\"",
    };
    let qty = match rng.below(4) {
        0 => format!("{}", rng.below(1000)),
        1 => format!("{}.0", rng.below(1000)), // integral f64 into i64 index
        2 => "3.5".to_string(),                // inexact in i64 (counted)
        _ => format!("-{}", rng.below(10)),
    };
    let tags = match rng.below(4) {
        0 => r#"["a","a","b"]"#, // duplicates — the dedup AC case
        1 => r#"["x"]"#,
        2 => "[]",
        _ => r#"["a","b","a","b"]"#,
    };
    format!(r#"{{"price":{price},"name":{name},"qty":{qty},"tags":{tags},"other":1}}"#)
}

fn key_of(i: u64) -> Vec<u8> {
    format!("doc:{i:04}").into_bytes()
}

// ---- the storms -------------------------------------------------------------

/// One storm step: a random mutation through the bracket, exactly as
/// the plane drives it, plus clock advance and MAINTAIN slices.
fn storm_step(ks: &mut Keyspace, ns: NsId, rng: &mut Rng, now: &mut Nanos) {
    let key = key_of(rng.below(256));
    let db = ns.0 as usize;
    match rng.below(10) {
        // Full-document set (creation or overwrite).
        0..=3 => {
            let doc = parse(&random_doc(rng));
            bracketed(ks, ns, &[&key], None, |s| {
                // WrongType over a string-typed key is the ADR-0037 D6
                // contract — a refused mutation leaves post ≡ pre.
                let _ = s.json_set(
                    &key,
                    &CanonicalDoc::validate(&doc).expect("canonical fixture"),
                    Default::default(),
                    *now,
                );
            });
        }
        // Delete inside the bracket (the D6 write-set responsibility).
        4 => {
            bracketed(ks, ns, &[&key], None, |s| s.del(&key, *now));
        }
        // String overwrite of a document key — the overwrite death.
        5 => {
            bracketed(ks, ns, &[&key], None, |s| {
                let _ = s.set(&key, b"plain", SetOptions::default(), *now);
            });
        }
        // Set with a TTL that will fire inside the storm window.
        6 => {
            let doc = parse(&random_doc(rng));
            let at = Nanos(now.0 + 1_000_000 * u64::from(1 + rng.below(20) as u32));
            let opts = inf_store::JsonSetOptions {
                cond: inf_store::SetCond::Always,
                expire: inf_store::SetExpire::At(at),
            };
            bracketed(ks, ns, &[&key], None, |s| {
                let _ = s.json_set(
                    &key,
                    &CanonicalDoc::validate(&doc).expect("canonical fixture"),
                    opts,
                    *now,
                );
            });
        }
        // Lazy-expiry probe: a plain read reaps dead records (the death
        // hook outside any bracket).
        7 => {
            let _ = ks.db_mut(db).get(&key, *now);
        }
        // Active expiry MAINTAIN slice.
        8 => {
            ks.expire_tick(*now, ExpiryBudget::default(), &mut inf_store::DeathRun::new());
        }
        // RENAME under the bracket (both keys in the write set — the
        // deliberate free_record bypass, ADR-0072 D6).
        _ => {
            let target = key_of(rng.below(256));
            if target != key {
                bracketed(ks, ns, &[&key, &target], None, |s| {
                    let _ = s.rename(&key, &target, *now);
                });
            }
        }
    }
    // Advance ~1 ms per step so TTL classes fire throughout.
    now.0 += 1_000_000;
}

/// The always-check lane: every step verifies the full equivalence
/// property (small storm, every profile).
#[test]
fn local_equivalence_every_step() {
    let ns = NsId(0);
    let mut ks = fixture(ns);
    let mut rng = Rng(0x5EED_0401);
    let mut now = Nanos(1_000_000_000);
    for step in 0..600u32 {
        storm_step(&mut ks, ns, &mut rng, &mut now);
        assert_equivalence(&mut ks, ns, now, &format!("step {step}"));
    }
}

/// The 10⁶-op AC storm (release lane — the `ordered_storm` precedent):
/// full from-scratch oracle every 4 Ki ops and at the end, two seeds.
#[test]
fn local_equivalence_million_op_storm() {
    if cfg!(debug_assertions) {
        // The debug lane runs the every-step storm above; the million-op
        // count is the release storm's job (`--release`, CI storm lane).
        return;
    }
    for seed in [0x5EED_0402u64, 0xD15C_0403] {
        let ns = NsId(0);
        let mut ks = fixture(ns);
        let mut rng = Rng(seed);
        let mut now = Nanos(1_000_000_000);
        for step in 0..1_000_000u32 {
            storm_step(&mut ks, ns, &mut rng, &mut now);
            if step % 4096 == 0 {
                assert_equivalence(&mut ks, ns, now, &format!("seed {seed:#x} step {step}"));
            }
        }
        assert_equivalence(&mut ks, ns, now, &format!("seed {seed:#x} end"));
    }
}

/// Eviction churn (both shapes — plan S04 AC 2): the global rotation
/// under node pressure, then a per-namespace budget pass; the removal
/// sites are mutation sources and the equivalence property holds.
#[test]
fn eviction_churn_holds_equivalence() {
    let ns = NsId(0);
    let mut ks = fixture(ns);
    let mut rng = Rng(0x0E1C_0404);
    let mut now = Nanos(1_000_000_000);
    for _ in 0..300 {
        storm_step(&mut ks, ns, &mut rng, &mut now);
    }
    // Squeeze: a limit below current usage forces the global hand to
    // evict documents; every victim must run the death hook.
    let used = ks.used_bytes();
    ks.set_pressure(PressureConfig {
        limit_bytes: used / 2,
        policy: EvictionPolicy::AllKeysRandom,
        samples: 5,
    });
    for round in 0..40 {
        ks.evict_tick(
            now,
            EvictBudget { max_evictions: 32 },
            &mut TrimAllowance::tick(),
            &mut inf_store::DeathRun::new(),
        );
        now.0 += 1_000_000;
        assert_equivalence(&mut ks, ns, now, &format!("evict round {round}"));
    }
    assert!(ks.used_bytes() < used, "pressure evicted something");
    // The inline (write-blocking) escalation path too. An OOM verdict
    // here is legal and honest: tree pool reservations do not shrink
    // when their entries evict (ADR-0216 D12 — index capacity tightens
    // the document budget), so the verdict depends on the corpus.
    let _ = ks.free_for_write(now);
    assert_equivalence(&mut ks, ns, now, "after inline eviction");
}

/// TTL wheel churn: arm deadlines across the horizon, advance, and
/// drive MAINTAIN slices until the wheel drains — equivalence at every
/// slice boundary (active expiry is the D6 structural exception site).
#[test]
fn expiry_wheel_churn_holds_equivalence() {
    let ns = NsId(0);
    let mut ks = fixture(ns);
    let mut rng = Rng(0x77EE_0405);
    let mut now = Nanos(1_000_000_000);
    for i in 0..200u64 {
        let key = key_of(i);
        let doc = parse(&random_doc(&mut rng));
        let at = Nanos(now.0 + 1_000_000 * (1 + rng.below(50)));
        let opts = inf_store::JsonSetOptions {
            cond: inf_store::SetCond::Always,
            expire: inf_store::SetExpire::At(at),
        };
        bracketed(&mut ks, ns, &[&key], None, |s| {
            s.json_set(&key, &CanonicalDoc::validate(&doc).expect("canonical fixture"), opts, now)
                .expect("set")
        });
    }
    for round in 0..60 {
        now.0 += 1_000_000;
        ks.expire_tick(now, ExpiryBudget::default(), &mut inf_store::DeathRun::new());
        assert_equivalence(&mut ks, ns, now, &format!("expiry round {round}"));
    }
    // Everything armed has fired; all trees must be empty.
    now.0 += 60_000_000;
    for _ in 0..20 {
        ks.expire_tick(now, ExpiryBudget::default(), &mut inf_store::DeathRun::new());
    }
    for &(id, ..) in INDEXES {
        assert!(
            tree_entries(&ks, ns, IndexId(id)).is_empty(),
            "index {id} drained with its documents"
        );
    }
}

/// FLUSH* is the whole-namespace truncate (ADR-0072 D6): trees empty,
/// declarations survive, maintenance resumes.
#[test]
fn flush_truncates_trees_but_keeps_declarations() {
    let ns = NsId(0);
    let mut ks = fixture(ns);
    let mut rng = Rng(0xF105_0406);
    let mut now = Nanos(1_000_000_000);
    for _ in 0..100 {
        storm_step(&mut ks, ns, &mut rng, &mut now);
    }
    ks.flush_ns(ns, now);
    for &(id, ..) in INDEXES {
        assert!(tree_entries(&ks, ns, IndexId(id)).is_empty(), "index {id} truncated");
    }
    assert!(ks.ns_has_indexes(ns), "declarations survive FLUSH");
    let key = b"doc:after-flush";
    let doc = parse(r#"{"price":9.5,"name":"post","qty":1,"tags":["z"]}"#);
    bracketed(&mut ks, ns, &[key.as_slice()], None, |s| {
        s.json_set(
            key,
            &CanonicalDoc::validate(&doc).expect("canonical fixture"),
            Default::default(),
            now,
        )
        .expect("set")
    });
    assert_equivalence(&mut ks, ns, now, "after flush + reinsert");
}

/// COPY maintains the destination's entries under new pk refs — the
/// same-db mini-bracket and the cross-db `copy_between` leg (ADR-0139
/// D3's named exception).
#[test]
fn copy_maintains_destination_entries() {
    let ns = NsId(0);
    let mut ks = fixture(ns);
    let now = Nanos(1_000_000_000);
    let doc = parse(r#"{"price":4.5,"name":"src","qty":7,"tags":["a","a"]}"#);
    bracketed(&mut ks, ns, &[b"src".as_slice()], None, |s| {
        s.json_set(
            b"src",
            &CanonicalDoc::validate(&doc).expect("canonical fixture"),
            Default::default(),
            now,
        )
        .expect("set")
    });
    // Same-db COPY: no plane bracket — the store's own mini-bracket.
    ks.db_mut(0).copy(b"src", b"target", false, now).expect("copy");
    assert_equivalence(&mut ks, ns, now, "same-db copy");
    // Cross-db COPY onto an indexed destination db.
    let ns2 = NsId(1);
    for &(id, path, key_type) in INDEXES {
        let program = compile(path.as_bytes()).expect("valid path").as_bytes().to_vec();
        ks.idx_create(IndexSpec {
            id: IndexId(id + 10),
            generation: u64::from(id + 10),
            ns: ns2,
            name: format!("idx2-{id}").into_bytes(),
            program,
            key_type,
            state: IndexState::Declared,
        })
        .expect("declare");
    }
    walk_empty(&mut ks, ns2, INDEXES.iter().map(|&(id, ..)| id + 10));
    ks.copy_between(0, b"src", 1, b"far", false, now).expect("cross-db copy");
    for &(id, path, key_type) in INDEXES {
        let expected = oracle_entries(&mut ks, ns2, path, key_type, now);
        let actual = tree_entries(&ks, ns2, IndexId(id + 10));
        assert_eq!(actual, expected, "cross-db index {id} diverged");
    }
}

/// The dedup AC case verbatim: `$.tags[*]` with repeated values yields
/// one `(typed key, pk)` pair; the overwrite diff's remove side stays
/// exact (skipping dedup corrupts it — plan S04 pitfalls).
#[test]
fn multi_match_duplicates_dedupe_per_document() {
    let ns = NsId(0);
    let mut ks = fixture(ns);
    let now = Nanos(1_000_000_000);
    let key = b"doc:dup";
    let doc = parse(r#"{"price":1,"name":"d","qty":1,"tags":["a","a","b","a"]}"#);
    bracketed(&mut ks, ns, &[key.as_slice()], None, |s| {
        s.json_set(
            key,
            &CanonicalDoc::validate(&doc).expect("canonical fixture"),
            Default::default(),
            now,
        )
        .expect("set")
    });
    let tags = tree_entries(&ks, ns, IndexId(4));
    assert_eq!(tags.len(), 2, "duplicates collapse to one pair per value");
    // Shrink to a subset — the remove side must remove exactly "b".
    let doc2 = parse(r#"{"price":1,"name":"d","qty":1,"tags":["a","a"]}"#);
    bracketed(&mut ks, ns, &[key.as_slice()], None, |s| {
        s.json_set(
            key,
            &CanonicalDoc::validate(&doc2).expect("canonical fixture"),
            Default::default(),
            now,
        )
        .expect("set")
    });
    assert_equivalence(&mut ks, ns, now, "after duplicate shrink");
    assert_eq!(tree_entries(&ks, ns, IndexId(4)).len(), 1);
    bracketed(&mut ks, ns, &[key.as_slice()], None, |s| s.del(key, now));
    assert!(tree_entries(&ks, ns, IndexId(4)).is_empty());
}

/// Sparse/skip taxonomy is counted, never silent (ADR-0074 D6 wired):
/// the corpus above plants sparse, inexact-in-f64, and inexact-in-i64
/// values; the counters must move.
#[test]
fn skip_taxonomy_is_counted() {
    let ns = NsId(0);
    let mut ks = fixture(ns);
    let now = Nanos(1_000_000_000);
    let normal = parse(r#"{"price":1.5,"name":"n","qty":2,"tags":["t"]}"#);
    bracketed(&mut ks, ns, &[b"doc:normal".as_slice()], None, |s| {
        s.json_set(
            b"doc:normal",
            &CanonicalDoc::validate(&normal).expect("canonical fixture"),
            Default::default(),
            now,
        )
        .expect("set")
    });
    let doc =
        parse(&format!(r#"{{"price":{},"name":null,"qty":3.5,"tags":[]}}"#, (1u64 << 60) + 1));
    bracketed(&mut ks, ns, &[b"doc:skips".as_slice()], None, |s| {
        s.json_set(
            b"doc:skips",
            &CanonicalDoc::validate(&doc).expect("canonical fixture"),
            Default::default(),
            now,
        )
        .expect("set")
    });
    let price = ks.idx_counters(ns, IndexId(1)).expect("counters");
    assert_eq!(price.skipped_inexact, 1, "2^60+1 does not admit into f64");
    let name = ks.idx_counters(ns, IndexId(2)).expect("counters");
    assert_eq!(name.skipped_sparse, 1, "null is sparse-absent");
    let qty = ks.idx_counters(ns, IndexId(3)).expect("counters");
    assert_eq!(qty.skipped_inexact, 1, "3.5 does not admit into i64");
    let boxed = parse(r#"{"price":1.5,"name":{"n":1},"qty":[2],"tags":[["t"]]}"#);
    bracketed(&mut ks, ns, &[b"doc:boxed".as_slice()], None, |s| {
        let boxed = CanonicalDoc::validate(&boxed).expect("canonical fixture");
        s.json_set(b"doc:boxed", &boxed, Default::default(), now).expect("set")
    });
    for (id, skipped) in [(2, 2), (3, 1), (4, 1)] {
        let counters = ks.idx_counters(ns, IndexId(id)).expect("counters");
        assert_eq!(counters.skipped_sparse, skipped, "index {id}: a container is sparse");
    }
    let total = ks.idx_counters_total();
    assert_eq!(total.skipped_inexact, 2);
    assert!(total.maint_inserts > 0);
}

/// The prune AC (§4.1 arithmetic made real): a provably-disjoint path
/// mutation skips both evaluations for the index — observable through
/// `maint_prunes` — while overlapping mutations keep maintaining.
#[test]
fn static_prune_skips_disjoint_path_mutations() {
    let ns = NsId(0);
    let mut ks = fixture(ns);
    let now = Nanos(1_000_000_000);
    let key = b"doc:prune";
    let doc = parse(r#"{"price":10.5,"name":"p","qty":2,"tags":["a"],"other":1}"#);
    bracketed(&mut ks, ns, &[key.as_slice()], None, |s| {
        s.json_set(
            key,
            &CanonicalDoc::validate(&doc).expect("canonical fixture"),
            Default::default(),
            now,
        )
        .expect("set")
    });
    let before = ks.idx_counters(ns, IndexId(1)).expect("counters");
    // A mutation scoped to `$.other` is disjoint from every declared
    // index path except the wildcard (`$.tags[*]` prunes too — Child
    // "other" vs Child "tags" mismatch decides before the wildcard).
    bracketed(&mut ks, ns, &[key.as_slice()], Some("$.other"), |_| {});
    let after = ks.idx_counters(ns, IndexId(1)).expect("counters");
    assert_eq!(after.maint_prunes, before.maint_prunes + 1, "disjoint path pruned");
    // Equivalence still holds (the prune skipped work, not truth).
    assert_equivalence(&mut ks, ns, now, "after pruned no-op");
    // An overlapping path does not prune.
    let before = ks.idx_counters(ns, IndexId(1)).expect("counters");
    bracketed(&mut ks, ns, &[key.as_slice()], Some("$.price"), |_| {});
    let after = ks.idx_counters(ns, IndexId(1)).expect("counters");
    assert_eq!(after.maint_prunes, before.maint_prunes, "overlap keeps evaluating");
}

/// Declarations that predate materialization install their trees when
/// the store materializes; a re-seed resyncs stale attaches (the
/// ADR-0139 D1 sync points).
#[test]
fn attach_blocks_sync_at_materialization_and_seed() {
    let ns = NsId(5);
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let program = compile(b"$.price").expect("valid path").as_bytes().to_vec();
    ks.idx_create(IndexSpec {
        id: IndexId(1),
        generation: 1,
        ns,
        name: b"late".to_vec(),
        program,
        key_type: IndexKeyType::F64,
        state: IndexState::Declared,
    })
    .expect("declare before db 5 ever materializes");
    assert!(ks.idx_tree(ns, IndexId(1)).is_none(), "store not materialized yet");
    let now = Nanos(1_000_000_000);
    let doc = parse(r#"{"price":3.5}"#);
    bracketed(&mut ks, ns, &[b"k".as_slice()], None, |s| {
        s.json_set(
            b"k",
            &CanonicalDoc::validate(&doc).expect("canonical fixture"),
            Default::default(),
            now,
        )
        .expect("set")
    });
    // Installed queued at the store's materialization: its walk takes the
    // write the queued index did not measure.
    assert_eq!(ks.idx_phase(ns, IndexId(1)), Some(AttachState::Queued), "attach installed");
    assert!(tree_entries(&ks, ns, IndexId(1)).is_empty(), "a queued index measures no write");
    ks.idx_backfill_tick(now, BackfillBudget::default());
    assert_eq!(ks.idx_phase(ns, IndexId(1)), Some(AttachState::Converged));
    assert_eq!(tree_entries(&ks, ns, IndexId(1)).len(), 1, "the walk took the write");
    // Rebuild resets the attach tree with the bumped generation.
    ks.idx_set_catalog_state(IndexId(1), IndexState::Ready).expect("edge");
    ks.idx_rebuild(IndexId(1), 2).expect("rebuild");
    assert!(tree_entries(&ks, ns, IndexId(1)).is_empty(), "rebuild resets contents");
}

/// Replay maintenance (ADR-0072 D4 / ADR-0139 D7): with the dial armed,
/// applying the log records reproduces exactly the live-path trees —
/// rebuild ≡ live, one code path. With the dial off (the boot default),
/// replay maintains nothing.
#[test]
fn replay_maintenance_matches_live() {
    use inf_log::{DocLineage, RecordView};
    use inf_store::WallAnchor;
    // Defaults never log (L2) — replay targets a durable named ns.
    let ns = NsId(16);
    let now = Nanos(1_000_000_000);
    let anchor = WallAnchor { internal_ms: 0, unix_ms: 0 };
    // Live side: three docs, one overwrite, one delete, one string
    // overwrite — every record class the replay arm covers.
    let mut live = durable_fixture(ns);
    let docs = [
        (&b"k1"[..], r#"{"price":1.5,"name":"a","qty":1,"tags":["t","t"]}"#),
        (&b"k2"[..], r#"{"price":2.5,"name":"b","qty":2,"tags":["u"]}"#),
        (&b"k3"[..], r#"{"price":3.5,"name":"c","qty":3,"tags":[]}"#),
    ];
    for (key, json) in docs {
        let idoc = parse(json);
        bracketed(&mut live, ns, &[key], None, |s| {
            s.json_set(
                key,
                &CanonicalDoc::validate(&idoc).expect("canonical fixture"),
                Default::default(),
                now,
            )
            .expect("set")
        });
    }
    let overwrite = parse(r#"{"price":9.0,"name":"a2","qty":9,"tags":["v"]}"#);
    bracketed(&mut live, ns, &[b"k1".as_slice()], None, |s| {
        s.json_set(
            b"k1",
            &CanonicalDoc::validate(&overwrite).expect("canonical fixture"),
            Default::default(),
            now,
        )
        .expect("set")
    });
    bracketed(&mut live, ns, &[b"k2".as_slice()], None, |s| s.del(b"k2", now));
    // Replay side: the same history as DocFull/Delete records, dial
    // armed as a tail's, over trees converged here.
    let mut replayed = durable_fixture(ns);
    replayed.idx_set_replay_for_tests(ns, inf_store::IndexReplay::Tail);
    let mut version = 0u32;
    for (key, json) in docs {
        version += 1;
        let idoc = parse(json);
        let lineage = DocLineage::new(u64::from(version)).expect("nonzero");
        let rec = RecordView::DocFull { ns, key, lineage, version, idoc: &idoc };
        inf_store::drive_record(&mut replayed, &rec, now, anchor, &mut NoSpill, u64::MAX)
            .expect("replay");
    }
    let rec = RecordView::DocFull {
        ns,
        key: b"k1",
        lineage: DocLineage::FIRST,
        version: 9,
        idoc: &overwrite,
    };
    inf_store::drive_record(&mut replayed, &rec, now, anchor, &mut NoSpill, u64::MAX)
        .expect("replay");
    inf_store::drive_record(
        &mut replayed,
        &RecordView::Delete { ns, key: b"k2" },
        now,
        anchor,
        &mut NoSpill,
        u64::MAX,
    )
    .expect("replay");
    for &(id, ..) in INDEXES {
        assert_eq!(
            tree_entries(&live, ns, IndexId(id)),
            tree_entries(&replayed, ns, IndexId(id)),
            "rebuild ≡ live for index {id}"
        );
    }
    // Dial off (the boot default): replay maintains nothing.
    let mut cold = durable_fixture(ns);
    let idoc = parse(docs[0].1);
    let lineage = DocLineage::new(7).expect("nonzero");
    let rec = RecordView::DocFull { ns, key: b"k9", lineage, version: 1, idoc: &idoc };
    inf_store::drive_record(&mut cold, &rec, now, anchor, &mut NoSpill, u64::MAX).expect("replay");
    for &(id, ..) in INDEXES {
        assert!(
            tree_entries(&cold, ns, IndexId(id)).is_empty(),
            "unarmed replay leaves index {id} to the S05 rebuild"
        );
    }
}

/// Replay of a log an earlier build carried across a restart (ADR-0043 A1.3)
/// keeps every tree at what its document holds: the version moved on alone,
/// the patch applied beside the dropped one, and the one that changes nothing.
#[test]
fn replay_of_an_earlier_builds_log_keeps_every_entry() {
    use inf_doc::apply::{ApplyOp, Number};
    use inf_log::{DocLineage, RecordView};
    use inf_store::{IndexReplay, WallAnchor};

    let ns = NsId(16);
    let now = Nanos(1_000_000_000);
    let anchor = WallAnchor { internal_ms: 0, unix_ms: 0 };
    let before = parse(r#"{"price":1.5,"name":"a","qty":1,"tags":["t"]}"#);
    let named = parse(r#""b""#)[inf_doc::HEADER_LEN..].to_vec();
    let add = ApplyOp::NumIncrBy(Number::I64(1));
    let name = ApplyOp::SetReplace { fragment: &named };
    // Each patch: its life, the version it names, its path and operation; then
    // the document they leave, and what the boot met.
    type Patch<'a> = (u32, u32, &'a str, &'a ApplyOp<'a>);
    let rows: [(&[Patch<'_>], &str, [u64; 3]); 3] = [
        (&[(2, 6, "$.qty", &add)], r#"{"price":1.5,"name":"a","qty":2,"tags":["t"]}"#, [1, 0, 0]),
        (
            &[(1, 5, "$.name", &name), (2, 6, "$.qty", &add)],
            r#"{"price":1.5,"name":"b","qty":2,"tags":["t"]}"#,
            [0, 1, 0],
        ),
        (
            &[(1, 5, "$.qty", &ApplyOp::Del), (2, 6, "$.qty", &add), (2, 7, "$.name", &name)],
            r#"{"price":1.5,"name":"b","tags":["t"]}"#,
            [0, 1, 1],
        ),
    ];
    for (patches, after, met) in rows {
        let armed = || {
            let mut ks = durable_fixture(ns);
            ks.idx_set_replay_for_tests(ns, IndexReplay::Tail);
            ks
        };
        let drive = |ks: &mut Keyspace, record: &RecordView<'_>| {
            inf_store::drive_record(ks, record, now, anchor, &mut NoSpill, u64::MAX)
                .expect("replay");
        };
        let (key, lineage) = (&b"k1"[..], DocLineage::FIRST);
        let mut replayed = armed();
        replayed.replay_frame(1);
        drive(&mut replayed, &RecordView::DocFull { ns, key, lineage, version: 5, idoc: &before });
        drive(&mut replayed, &RecordView::ExpireAt { ns, at_unix_ms: 3_600_000, key });
        let mut post_len = before.len() as u32;
        for &(life, base_version, path, op) in patches {
            replayed.replay_frame(life);
            let mut operand = Vec::new();
            let opcode = inf_doc::encode_apply_op(op, &mut operand) as u8;
            // The one witness this build asks for here: the first patch's.
            if base_version == 5 {
                let mut meter = EntryMeter::new();
                let applied = inf_doc::apply::apply(
                    &inf_doc::TapeDoc::from_validated_bytes(&before),
                    &compile(path.as_bytes()).expect("path"),
                    op,
                    &EvalLimits { max_matches: 1 },
                    inf_doc::DocLimits::new(inf_doc::limits::DEPTH_MAX, 1 << 20),
                    &mut meter,
                );
                post_len =
                    applied.expect("fits").document.expect("changes").as_bytes().len() as u32;
            }
            drive(
                &mut replayed,
                &RecordView::DocDelta {
                    ns,
                    key,
                    lineage,
                    base_version,
                    match_count: 1,
                    post_len,
                    opcode,
                    program: compile(path.as_bytes()).expect("path").as_bytes(),
                    operand: &operand,
                },
            );
        }
        let said = replayed.replay_findings();
        assert_eq!([said.rebased_docs, said.merged_docs, said.unfit_deltas], met, "{after}");
        let mut wanted = armed();
        let idoc = parse(after);
        drive(&mut wanted, &RecordView::DocFull { ns, key, lineage, version: 9, idoc: &idoc });
        for &(id, ..) in INDEXES {
            assert_eq!(
                tree_entries(&replayed, ns, IndexId(id)),
                tree_entries(&wanted, ns, IndexId(id)),
                "index {id} of {after}"
            );
        }
    }
}

/// The reservation's refusal (ADR-0139 D5, I3): fault-injected via
/// `idx_reserve_refuse` once the fourth tree an insert reaches holds its
/// share, so every tree has reserved when the admit refuses: forty tags need
/// more leaves than `$.tags[*]`'s first chunk owns, and the chunk goes back.
/// The write fails typed at its admit; the document, every tree, its chunks
/// and the accounting are as before, but that a table of a pool's chunks which
/// the need made larger stays, once however often the write is refused; and
/// the bracket commits cleanly.
#[test]
fn reservation_refusal_is_typed_and_mutates_nothing() {
    use inf_foundation::fault::{self, FaultSpec};
    let ns = NsId(0);
    let mut ks = fixture(ns);
    let now = Nanos(1_000_000_000);
    let doc = parse(r#"{"price":5.5,"name":"pre","qty":1,"tags":["a"]}"#);
    bracketed(&mut ks, ns, &[b"doc:pre".as_slice()], None, |s| {
        s.json_set(
            b"doc:pre",
            &CanonicalDoc::validate(&doc).expect("canonical fixture"),
            Default::default(),
            now,
        )
        .expect("set")
    });
    let trees_before: Vec<_> =
        INDEXES.iter().map(|&(id, ..)| tree_entries(&ks, ns, IndexId(id))).collect();
    let memory = |ks: &Keyspace| -> Vec<(u64, OrderedMapMemory)> {
        let tree = |id| ks.idx_tree(ns, IndexId(id)).expect("attached");
        INDEXES.iter().map(|&(id, ..)| (tree(id).chunks(), tree(id).memory())).collect()
    };
    let memory_before = memory(&ks);
    let counters_before = ks.idx_counters_total();
    let used_before = ks.used_bytes();

    let tags: Vec<String> = (0..40).map(|t| format!(r#""tag{t}""#)).collect();
    let doc2 = format!(r#"{{"price":6.5,"name":"post","qty":2,"tags":[{}]}}"#, tags.join(","));
    let doc2 = parse(&doc2);
    let doc2 = CanonicalDoc::validate(&doc2).expect("canonical fixture");
    let refuse = |ks: &mut Keyspace| {
        fault::arm(inf_store::fault::IDX_RESERVE_REFUSE, FaultSpec::Nth(4));
        let refused = bracketed(ks, ns, &[b"doc:new".as_slice()], None, |s| {
            s.json_set(b"doc:new", &doc2, Default::default(), now)
        });
        let reached = fault::occurrences(inf_store::fault::IDX_RESERVE_REFUSE);
        fault::disarm(inf_store::fault::IDX_RESERVE_REFUSE);
        let refusal = inf_store::IdxMaintRefusal::ReserveMemory;
        assert_eq!(refused.map(drop), Err(inf_store::OpError::IndexMaintenance(refusal)));
        assert!(reached >= 4, "VACUOUS: the point was reached at {reached} tree(s), not four");
    };
    refuse(&mut ks);

    // Refused at the admit, before the record: document absent, trees, their
    // chunks and the accounting all unchanged.
    assert!(ks.db_mut(0).get(b"doc:new", now).is_none());
    for (i, &(id, ..)) in INDEXES.iter().enumerate() {
        assert_eq!(tree_entries(&ks, ns, IndexId(id)), trees_before[i], "tree {id} unchanged");
        let ((chunks, before), (left, after)) = (&memory_before[i], memory(&ks)[i]);
        let held = |of: &OrderedMapMemory| (of.slack_bytes, of.entries);
        assert_eq!(
            (left, held(&after)),
            (*chunks, held(before)),
            "tree {id}: what it took is back"
        );
        // Forty inserts ask for ten chunks of a pool at most: whole headers,
        // sixteen of them, so neither a chunk nor the heap's heads.
        for (was, is, header) in [
            (before.leaf_bytes, after.leaf_bytes, 24),
            (before.internal_bytes, after.internal_bytes, 24),
            (before.heap_bytes, after.heap_bytes, 40),
        ] {
            let kept = is - was;
            assert!(kept % header == 0 && kept <= 16 * header, "tree {id}: {kept} B kept");
        }
    }
    let counters = ks.idx_counters_total();
    let took = counters.reserve_chunks - counters_before.reserve_chunks;
    assert!(took > 0, "VACUOUS: no tree took a chunk for the refusal to give back");
    assert_eq!(counters.reserve_refused, counters_before.reserve_refused + 1, "counted");
    assert_eq!(counters.degraded_trips, counters_before.degraded_trips, "nothing degraded");
    assert_eq!(counters.maint_inserts, counters_before.maint_inserts, "nothing inserted");
    let memory_after = memory(&ks);
    let bytes =
        |of: &[(u64, OrderedMapMemory)]| of.iter().map(|(_, m)| m.total_bytes()).sum::<u64>();
    let kept = bytes(&memory_after) - bytes(&memory_before);
    assert_eq!(ks.used_bytes(), used_before + kept, "accounting: the tables kept and no more");
    refuse(&mut ks);
    assert_eq!(memory(&ks), memory_after, "a second refusal kept more than the first");

    // The bracket closed cleanly — the next mutation maintains normally.
    bracketed(&mut ks, ns, &[b"doc:new".as_slice()], None, |s| {
        s.json_set(b"doc:new", &doc2, Default::default(), now).expect("set")
    });
    assert_equivalence(&mut ks, ns, now, "after disarm");
    // The plant `inf_canary_sim_removal_lowered`: the store takes a removal
    // start of 0 and a held document is rewritten, so the read must see it.
    if cfg!(inf_canary_sim_removal_lowered) {
        let lowered =
            inf_store::MaintLimits { removal_entries_max: 0, ..inf_store::MaintLimits::SHIPPED };
        ks.db_mut(0).maint_limits_for_test(lowered);
        let pre = CanonicalDoc::validate(&doc).expect("canonical fixture");
        bracketed(&mut ks, ns, &[b"doc:new".as_slice()], None, |s| {
            s.json_set(b"doc:new", &pre, Default::default(), now).expect("set")
        });
    }
    ks.assert_no_removal_degraded();
    receipt::verified("idx_reserve_refuse", "refusal-leaves-no-trace");
}

/// A key set twice in one bracket, the second document without the first
/// index's field and refused at the last tree: the first tree's share relaxed
/// in that admit, and the refusal puts it back, so the first document, which
/// stands, is maintained whole from what the first admit owned (I3, I5, I6).
/// Once with every tree's share held; once with every one skipped, after a
/// published write, whose close leaves each tree its standing chunk (a refused
/// bracket's close leaves none).
#[test]
fn a_refused_second_write_leaves_the_first_ones_shares() {
    use inf_foundation::fault::{self, FaultSpec};
    let ns = NsId(0);
    let mut ks = fixture(ns);
    let now = Nanos(1_000_000_000);
    for (key, skips) in [(b"doc:held".as_slice(), 0u64), (b"doc:skip".as_slice(), 4)] {
        let first = parse(r#"{"price":5.5,"name":"a","qty":1,"tags":["t"]}"#);
        let first = CanonicalDoc::validate(&first).expect("canonical fixture");
        let second = parse(r#"{"name":"b","qty":2,"tags":["u"]}"#);
        let second = CanonicalDoc::validate(&second).expect("canonical fixture");
        if skips > 0 {
            bracketed(&mut ks, ns, &[b"doc:plain".as_slice()], None, |s| {
                s.json_set(b"doc:plain", &first, Default::default(), now).expect("set")
            });
        }
        let before = ks.idx_counters_total();
        // Four trees at the first admit, three at the second: the last refuses.
        fault::arm(inf_store::fault::IDX_RESERVE_REFUSE, FaultSpec::Nth(7));
        let refused = bracketed(&mut ks, ns, &[key], None, |s| {
            s.json_set(key, &first, Default::default(), now).expect("the first set");
            s.json_set(key, &second, Default::default(), now).map(drop)
        });
        let reached = fault::occurrences(inf_store::fault::IDX_RESERVE_REFUSE);
        fault::disarm(inf_store::fault::IDX_RESERVE_REFUSE);
        assert_eq!(reached, 7, "VACUOUS: the relaxed tree was asked, or the last was not");
        let refusal = inf_store::IdxMaintRefusal::ReserveMemory;
        assert_eq!(refused, Err(inf_store::OpError::IndexMaintenance(refusal)));
        let after = ks.idx_counters_total();
        assert_eq!(after.reserve_skipped - before.reserve_skipped, skips, "{skips} trees skip");
        assert_eq!(after.maint_inserts - before.maint_inserts, 4, "the first document's entries");
        assert_eq!(ks.idx_backing().reserve_short, 0, "a draw found nothing owned");
        for &(id, ..) in INDEXES {
            let tree = ks.idx_tree(ns, IndexId(id)).expect("attached");
            assert!(!tree.has_share(), "tree {id}: a share outlived its bracket");
        }
        assert_equivalence(&mut ks, ns, now, "the first document stands");
    }
    ks.assert_no_removal_degraded();
}

/// The heap's ceiling at an admit (ADR-0227 D5), by its fault point: a
/// write whose inserts draw a heap block is refused `ReserveIds`, a limit and
/// not memory, before its record. The point fires at a take, never at the
/// skip, so the refused write is the first into the string indexes: their
/// heaps own no block, and tier 1 does not fit. The document, every tree and
/// its chunks, the accounting and every counter but `reserve_refused` are as
/// before; a fixed-width tree reserved ahead of the refused one gives its
/// share back. The control: disarmed, the same write is admitted and the
/// trees equal their from-scratch derivation.
#[test]
fn a_full_heap_refuses_the_need_as_a_limit_and_mutates_nothing() {
    use inf_foundation::fault::{self, FaultSpec};
    let ns = NsId(0);
    let mut ks = fixture(ns);
    let now = Nanos(1_000_000_000);
    let doc = parse(r#"{"price":5.5,"qty":1}"#);
    let doc = CanonicalDoc::validate(&doc).expect("canonical fixture");
    bracketed(&mut ks, ns, &[b"doc:pre".as_slice()], None, |s| {
        s.json_set(b"doc:pre", &doc, Default::default(), now).expect("set")
    });
    for id in [2, 4] {
        let fit = ks.idx_tree(ns, IndexId(id)).expect("attached").fit_state();
        assert_eq!(fit.blocks, 0, "VACUOUS: string tree {id} owns a block, so the skip fits");
    }
    let trees_before: Vec<_> =
        INDEXES.iter().map(|&(id, ..)| tree_entries(&ks, ns, IndexId(id))).collect();
    let memory_before: Vec<_> = INDEXES
        .iter()
        .map(|&(id, ..)| ks.idx_tree(ns, IndexId(id)).expect("attached").memory())
        .collect();
    let counters_before = ks.idx_counters_total();
    let used_before = ks.used_bytes();

    let post = parse(r#"{"price":6.5,"name":"post","qty":2,"tags":["b","c"]}"#);
    let post = CanonicalDoc::validate(&post).expect("canonical fixture");
    fault::arm(inf_store::fault::IDX_HEAP_FULL, FaultSpec::Nth(1));
    let refused = bracketed(&mut ks, ns, &[b"doc:new".as_slice()], None, |s| {
        s.json_set(b"doc:new", &post, Default::default(), now)
    });
    let fired = fault::fired(inf_store::fault::IDX_HEAP_FULL);
    fault::disarm(inf_store::fault::IDX_HEAP_FULL);
    let refusal = inf_store::IdxMaintRefusal::ReserveIds;
    assert_eq!(refused.map(drop), Err(inf_store::OpError::IndexMaintenance(refusal)));
    assert_eq!(fired, 1, "VACUOUS: the ceiling stood in {fired} times, not once");

    assert!(ks.db_mut(0).get(b"doc:new", now).is_none(), "the refused write ran no body");
    for (i, &(id, ..)) in INDEXES.iter().enumerate() {
        assert_eq!(tree_entries(&ks, ns, IndexId(id)), trees_before[i], "tree {id} unchanged");
        let memory = ks.idx_tree(ns, IndexId(id)).expect("attached").memory();
        assert_eq!(memory, memory_before[i], "tree {id}: what the admit took is back");
    }
    let counters = ks.idx_counters_total();
    assert_eq!(counters.reserve_refused, counters_before.reserve_refused + 1, "counted");
    assert_eq!(counters.degraded_trips, counters_before.degraded_trips, "nothing degraded");
    assert_eq!(counters.maint_inserts, counters_before.maint_inserts, "nothing inserted");
    assert_eq!(ks.used_bytes(), used_before, "accounting unchanged");

    bracketed(&mut ks, ns, &[b"doc:new".as_slice()], None, |s| {
        s.json_set(b"doc:new", &post, Default::default(), now).expect("set")
    });
    assert_eq!(tree_entries(&ks, ns, IndexId(4)).len(), trees_before[3].len() + 2, "admitted");
    assert_equivalence(&mut ks, ns, now, "after disarm");
    ks.assert_no_removal_degraded();
    receipt::verified("idx_heap_full", "ids-refusal-leaves-no-trace");
}

/// The degraded-marking backstop proven by a planted trip (ADR-0072
/// D7.2, S04 AC 3): the document mutation stands, every participating
/// index flips its cell-local serving veto (queries refuse through
/// `idx_degraded` — wrong results are never served), maintenance stops
/// touching the degraded trees, and rebuild clears the veto.
#[test]
fn planted_apply_trip_degrades_and_never_lies() {
    use inf_foundation::fault::{self, FaultSpec};
    let ns = NsId(0);
    let mut ks = fixture(ns);
    let now = Nanos(1_000_000_000);
    fault::arm(inf_store::fault::IDX_APPLY_TRIP, FaultSpec::Nth(1));
    let doc = parse(r#"{"price":7.5,"name":"trip","qty":3,"tags":["c"]}"#);
    bracketed(&mut ks, ns, &[b"doc:trip".as_slice()], None, |s| {
        s.json_set(
            b"doc:trip",
            &CanonicalDoc::validate(&doc).expect("canonical fixture"),
            Default::default(),
            now,
        )
        .expect("set")
    });
    fault::disarm(inf_store::fault::IDX_APPLY_TRIP);

    // The mutation stands (the log is truth; the projection broke).
    assert!(ks.db_mut(0).json_get(b"doc:trip", now).expect("type").is_some());
    for &(id, ..) in INDEXES {
        assert_eq!(ks.idx_degraded(ns, IndexId(id)), Some(true), "index {id} vetoes serving");
        assert!(tree_entries(&ks, ns, IndexId(id)).is_empty(), "no partial entries served");
    }
    assert!(ks.idx_counters_total().degraded_trips >= 1);

    // Degraded indexes are skipped by later maintenance — no asserts
    // trip, no entries appear.
    let doc2 = parse(r#"{"price":8.5,"name":"after","qty":4,"tags":["d"]}"#);
    bracketed(&mut ks, ns, &[b"doc:after".as_slice()], None, |s| {
        s.json_set(
            b"doc:after",
            &CanonicalDoc::validate(&doc2).expect("canonical fixture"),
            Default::default(),
            now,
        )
        .expect("set")
    });
    for &(id, ..) in INDEXES {
        assert!(tree_entries(&ks, ns, IndexId(id)).is_empty(), "degraded {id} unmaintained");
    }

    // Rebuild is the named recovery path: the veto clears, the index walks
    // the store again from an empty tree, and maintenance resumes.
    ks.idx_set_catalog_state(IndexId(1), IndexState::Ready).expect("edge");
    ks.idx_rebuild(IndexId(1), 100).expect("rebuild");
    assert_eq!(ks.idx_degraded(ns, IndexId(1)), Some(false), "rebuild clears the veto");
    ks.idx_backfill_tick(now, BackfillBudget::default());
    assert_eq!(ks.idx_phase(ns, IndexId(1)), Some(AttachState::Converged), "the rebuild walked");
    assert_eq!(tree_entries(&ks, ns, IndexId(1)).len(), 2, "the walk took both documents");
    let doc3 = parse(r#"{"price":9.5,"name":"fresh","qty":5,"tags":["e"]}"#);
    bracketed(&mut ks, ns, &[b"doc:fresh".as_slice()], None, |s| {
        s.json_set(
            b"doc:fresh",
            &CanonicalDoc::validate(&doc3).expect("canonical fixture"),
            Default::default(),
            now,
        )
        .expect("set")
    });
    assert_eq!(tree_entries(&ks, ns, IndexId(1)).len(), 3, "maintenance resumed post-rebuild");
    ks.assert_no_removal_degraded();
    receipt::verified("idx_apply_trip", "degrades-never-lies");
}
