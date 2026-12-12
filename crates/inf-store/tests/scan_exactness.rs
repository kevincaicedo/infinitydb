//! A `.SCAN` statement's exactness under writes, rebuilds and replacements
//! (ADR-0141 D5 and its appendix, A1.2): a statement drains one cell's
//! record table a leg at a time, each leg resumed from the position the
//! last one issued, carried between legs as a cursor carries it (its raw
//! fields), while the table doubles, rebuilds in place over tombstones and
//! is replaced by a flush.
//!
//! The oracle is the statement's, and no walk reads it: the keys present
//! before the statement that no write touches during it (`untouched`), a
//! count of every emission, and a ghost of the table's instance and epoch
//! when each position was issued. A leg answers `ScanRestart` exactly when
//! its position is another instance's, or is inside a group under another
//! epoch; a statement that ends with no restart emits each untouched key
//! once and no key twice; and every leg's next position differs from its
//! start (a leg moves).

#![cfg(feature = "doc")]
#![allow(
    clippy::disallowed_types,
    reason = "test target: std containers in test code, outside cell code (ADR-0163 D2)"
)]

use std::collections::HashMap;

use core::num::NonZeroU32;

use inf_foundation::time::Nanos;
use inf_store::{
    Keyspace, NsId, ScanBudget, ScanPos, ScanRecord, ScanRestart, ScanStep, ScanStop, ScanVisitor,
    ScanWithin, SetOptions, SoftMark, StoreConfig,
};

const NS: NsId = NsId(0);
const NOW: Nanos = Nanos(1_000_000_000);
const SOFT: SoftMark = SoftMark::new(3, NonZeroU32::new(4).unwrap());

/// A position between two legs: the cursor's raw fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Raw {
    instance: u64,
    home: u64,
    within: Option<ScanWithin>,
}

/// The leg's visitor: every live record emitted, up to `items`.
struct Emit {
    keys: Vec<Vec<u8>>,
    items: u32,
}

impl<'a> ScanVisitor<'a> for Emit {
    fn record(&mut self, record: ScanRecord<'a>) -> ScanStep {
        let key = match record {
            ScanRecord::Document(doc) => doc.member().key(),
            ScanRecord::NotDocument { key } => key,
        };
        self.keys.push(key.to_vec());
        if self.keys.len() as u32 >= self.items {
            ScanStep::ConsumedLast
        } else {
            ScanStep::Consumed
        }
    }

    fn soft_reached(&self, soft: SoftMark) -> bool {
        soft.reached(self.keys.len() as u64, u64::from(self.items))
    }
}

/// What one leg answered, and the live table's `(instance, epoch)` it read.
struct LegOut {
    answer: Result<(Vec<Vec<u8>>, Option<Raw>), ScanRestart>,
    live: (u64, u64),
}

fn leg(ks: &mut Keyspace, at: Option<Raw>, items: u32, work: u32) -> LegOut {
    let budget = ScanBudget { work: inf_store::ScanWork::new(work).expect("work"), soft: SOFT };
    ks.with_scan(NS, NOW, |view| {
        let live = (view.live_instance().get(), view.live_epoch());
        let from = match at {
            None => None,
            Some(Raw { instance, home, within: None }) => {
                match ScanPos::boundary(view, instance, home) {
                    Ok(pos) => Some(pos),
                    Err(restart) => return LegOut { answer: Err(restart), live },
                }
            }
            Some(Raw { instance, home, within: Some(within) }) => {
                match ScanPos::in_group(view, instance, home, within) {
                    Ok(pos) => Some(pos),
                    Err(restart) => return LegOut { answer: Err(restart), live },
                }
            }
        };
        let mut emit = Emit { keys: Vec::new(), items };
        let next = match view.walk(from, budget, &mut emit) {
            ScanStop::Exhausted => None,
            ScanStop::At(pos) => {
                Some(Raw { instance: pos.instance().get(), home: pos.home(), within: pos.within() })
            }
        };
        LegOut { answer: Ok((emit.keys, next)), live }
    })
    .expect("the store exists")
}

/// A seeded xorshift: the trial's every choice.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Default, Debug)]
struct Engaged {
    in_group_ends: u64,
    boundary_ends: u64,
    doublings_between: u64,
    same_size_between: u64,
    replacements_between: u64,
    restarts: u64,
    completed: u64,
}

fn put(ks: &mut Keyspace, key: &[u8]) {
    ks.db_mut(0).set(key, b"v", SetOptions::default(), NOW).expect("a small value");
}

/// One statement over a fresh table: `base` untouched keys, then legs with
/// churn between them.
fn statement(seed: u64, engaged: &mut Engaged) {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks = Keyspace::new(StoreConfig::default(), &census);
    let mut rng = Rng(seed | 1);
    let base = 40 + rng.below(400);
    let untouched: Vec<Vec<u8>> = (0..base).map(|i| format!("u:{seed}:{i}").into_bytes()).collect();
    for key in &untouched {
        put(&mut ks, key);
    }
    let mut churn = 0u64;
    let mut seen: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut at: Option<Raw> = None;
    // The ghost: the table's `(instance, epoch)` when `at` was issued.
    let mut issued: Option<(u64, u64)> = None;
    let mut replaced = false;
    for step in 0..10_000 {
        let items = 1 + rng.below(12) as u32;
        let work = 17 + rng.below(160) as u32;
        let out = leg(&mut ks, at, items, work);
        let expect_restart = match (at, issued) {
            (Some(raw), Some((instance, epoch))) => {
                instance != out.live.0 || (raw.within.is_some() && epoch != out.live.1)
            }
            _ => false,
        };
        let (keys, next) = match out.answer {
            Err(_restart) => {
                assert!(expect_restart, "seed {seed} step {step}: a restart the table issued");
                engaged.restarts += 1;
                return;
            }
            Ok(answer) => {
                assert!(
                    !expect_restart,
                    "seed {seed} step {step}: a position honoured by a table that did not issue it"
                );
                answer
            }
        };
        assert!(keys.len() as u32 <= items, "seed {seed}: a leg past its items");
        if at.is_some() && next.is_some() {
            assert_ne!(next, at, "seed {seed} step {step}: the leg did not move");
        }
        for key in keys {
            let count = seen.entry(key).or_insert(0);
            *count += 1;
            assert_eq!(*count, 1, "seed {seed} step {step}: a key emitted twice");
        }
        let Some(raw) = next else {
            assert!(!replaced, "seed {seed}: a statement across a replacement ended");
            for key in &untouched {
                assert_eq!(seen.get(key), Some(&1), "seed {seed}: an untouched key exactly once");
            }
            engaged.completed += 1;
            return;
        };
        match raw.within {
            Some(_) => engaged.in_group_ends += 1,
            None => engaged.boundary_ends += 1,
        }
        at = Some(raw);
        issued = Some(out.live);
        churn_between(&mut ks, &mut rng, seed, &mut churn, &untouched, &mut replaced, engaged);
    }
    panic!("seed {seed}: a statement of 10,000 legs");
}

/// Writes between two legs: new keys (which double the table), new keys
/// removed (tombstones, which rebuild it in place), or a flush that
/// replaces it, every untouched key written again with its old hash.
fn churn_between(
    ks: &mut Keyspace,
    rng: &mut Rng,
    seed: u64,
    churn: &mut u64,
    untouched: &[Vec<u8>],
    replaced: &mut bool,
    engaged: &mut Engaged,
) {
    let grows = ks.db(0).expect("db 0").stats().index_grows;
    match rng.below(16) {
        0..=2 => {
            for _ in 0..1 + rng.below(300) {
                put(ks, format!("c:{seed}:{churn}").as_bytes());
                *churn += 1;
            }
        }
        3..=4 => {
            for _ in 0..200 + rng.below(800) {
                let key = format!("t:{seed}:{churn}");
                *churn += 1;
                put(ks, key.as_bytes());
                ks.db_mut(0).del(key.as_bytes(), NOW);
            }
            engaged.same_size_between += 1;
        }
        5 => {
            ks.flush_ns(NS, NOW);
            for key in untouched {
                put(ks, key);
            }
            *replaced = true;
            engaged.replacements_between += 1;
        }
        _ => {}
    }
    if ks.db(0).expect("db 0").stats().index_grows > grows {
        engaged.doublings_between += 1;
    }
}

/// ADR-0141's appendix, its claim tested: a boundary position is exact
/// across any doubling and same-size rebuild of its instance, an in-group
/// one exact at its epoch, and anything else a restart, never a key twice
/// or an untouched key lost. Planted, each red on its own property:
/// `scan_forward_cursor` (homes in forward order: a doubling between
/// boundary pages loses or repeats keys), `scan_in_group_restarts_at_head`
/// and `scan_epoch_ignored` (an in-group position honoured across a
/// rebuild), `scan_instance_ignored` and `scan_boundary_instance_ignored`
/// (a position honoured across a replacement).
#[test]
fn a_scan_statement_is_exact_or_restarts() {
    let mut engaged = Engaged::default();
    for seed in 0..400u64 {
        statement(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(seed), &mut engaged);
    }
    // Engagement (ADR-0117): every path this test judges was reached.
    assert!(engaged.in_group_ends > 0, "VACUOUS: no leg ended inside a group: {engaged:?}");
    assert!(engaged.boundary_ends > 0, "VACUOUS: no leg ended at a boundary: {engaged:?}");
    assert!(engaged.doublings_between > 0, "VACUOUS: no doubling between legs: {engaged:?}");
    assert!(engaged.same_size_between > 0, "VACUOUS: no in-place churn: {engaged:?}");
    assert!(engaged.replacements_between > 0, "VACUOUS: no replacement: {engaged:?}");
    assert!(engaged.restarts > 0, "VACUOUS: no restart: {engaged:?}");
    assert!(engaged.completed > 0, "VACUOUS: no statement completed: {engaged:?}");
}
