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
//!
//! What fired between two legs is read off the table, not off the churn's
//! branch (ADR-0117): a doubling moves its capacity, a same-size rebuild
//! its epoch alone, a replacement its instance. A same-size rebuild needs
//! tombstones at least the live entries when an insert crosses the load
//! rule, which put-and-remove churn rarely leaves, so one arm builds it.

#![cfg(feature = "doc")]
#![allow(
    clippy::disallowed_types,
    reason = "test target: std containers in test code, outside cell code (ADR-0163 D2)"
)]

use std::collections::HashMap;

use core::num::NonZeroU32;

use inf_foundation::time::Nanos;
use inf_store::limits::INDEX_GROUP_SLOTS;
use inf_store::{
    Keyspace, LegStart, LegWork, NsId, ScanBudget, ScanPos, ScanRecord, ScanRestart, ScanStep,
    ScanStop, ScanVisitor, ScanWithin, ScanWork, SetOptions, SoftMark, StoreConfig,
};

const NS: NsId = NsId(0);
const NOW: Nanos = Nanos(1_000_000_000);
/// Quarters: the leg's soft mark is drawn from them, a walk's parameter.
const QUARTERS: NonZeroU32 = NonZeroU32::new(4).unwrap();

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
    fn record(&mut self, record: ScanRecord<'a>, _: &mut LegWork, _: LegStart) -> ScanStep {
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

fn leg(ks: &mut Keyspace, at: Option<Raw>, items: u32, budget: ScanBudget) -> LegOut {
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
        let next = match view.walk(from, budget, &mut emit).0 {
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
    restarts_instance: u64,
    restarts_epoch: u64,
    completed: u64,
}

fn put(ks: &mut Keyspace, key: &[u8]) {
    ks.db_mut(0).set(key, b"v", SetOptions::default(), NOW).expect("a small value");
}

/// The table's `(instance, epoch, capacity)`, read outside any leg.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shape {
    instance: u64,
    epoch: u64,
    capacity: usize,
}

fn shape(ks: &mut Keyspace) -> Shape {
    let live = ks.with_scan(NS, NOW, |view| (view.live_instance().get(), view.live_epoch()));
    let (instance, epoch) = live.expect("the store exists");
    Shape { instance, epoch, capacity: ks.db(0).expect("db 0").index_capacity() }
}

/// What moved between two shapes of one instance: each grow moves the
/// epoch by one, and a doubling the capacity too, so the epoch's rise less
/// the doublings is the same-size rebuilds.
fn observe(before: Shape, after: Shape, engaged: &mut Engaged) {
    if after.instance != before.instance {
        return;
    }
    assert!(after.capacity >= before.capacity, "a table never shrinks within its instance");
    let doublings = u64::from((after.capacity / before.capacity).trailing_zeros());
    let rebuilds = after.epoch - before.epoch;
    assert!(rebuilds >= doublings, "each doubling is a rebuild");
    engaged.doublings_between += doublings;
    engaged.same_size_between += rebuilds - doublings;
}

/// The churn's own state across a statement: its next fresh key, the
/// churn keys it keeps live, whether the table was replaced, and whether a
/// same-size rebuild was built.
struct Churn {
    seed: u64,
    next: u64,
    kept: Vec<Vec<u8>>,
    replaced: bool,
    rebuilt: bool,
}

impl Churn {
    fn fresh(&mut self, kind: &str) -> Vec<u8> {
        self.next += 1;
        format!("{kind}:{}:{}", self.seed, self.next).into_bytes()
    }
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
    let mut churn = Churn { seed, next: 0, kept: Vec::new(), replaced: false, rebuilt: false };
    let mut seen: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut at: Option<Raw> = None;
    // The ghost: the table's `(instance, epoch)` when `at` was issued.
    let mut issued: Option<(u64, u64)> = None;
    for step in 0..10_000 {
        let items = 1 + rng.below(12) as u32;
        // From the least work a leg is built with, `ScanWork::MIN`, up.
        let work = ScanWork::MIN.get().get() + rng.below(160) as u32;
        let work = ScanWork::new(work).expect("at or past the least");
        let soft = SoftMark::new(1 + rng.below(4) as u32, QUARTERS);
        let out =
            leg(&mut ks, at, items, ScanBudget { work, reading: LegWork::READING_UNCHARGED, soft });
        let expect_restart = match (at, issued) {
            (Some(raw), Some((instance, epoch))) => {
                instance != out.live.0 || (raw.within.is_some() && epoch != out.live.1)
            }
            _ => false,
        };
        let (keys, next) = match out.answer {
            Err(restart) => {
                assert!(expect_restart, "seed {seed} step {step}: a restart the table issued");
                match restart {
                    ScanRestart::Instance => engaged.restarts_instance += 1,
                    ScanRestart::Epoch => engaged.restarts_epoch += 1,
                    ScanRestart::Stride | ScanRestart::Slot => {
                        panic!("seed {seed} step {step}: a place the table issued, {restart:?}")
                    }
                }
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
            assert!(!churn.replaced, "seed {seed}: a statement across a replacement ended");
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
        churn_between(&mut ks, &mut rng, &mut churn, &untouched, engaged);
    }
    panic!("seed {seed}: a statement of 10,000 legs");
}

/// Writes between two legs: new keys kept (which double the table), new
/// keys removed (tombstones), a same-size rebuild built once a statement,
/// or a flush that replaces the table, every untouched key written again
/// with its old hash. What fired is read off the table's shape.
fn churn_between(
    ks: &mut Keyspace,
    rng: &mut Rng,
    churn: &mut Churn,
    untouched: &[Vec<u8>],
    engaged: &mut Engaged,
) {
    let before = shape(ks);
    match rng.below(16) {
        0..=2 => {
            for _ in 0..1 + rng.below(300) {
                let key = churn.fresh("c");
                put(ks, &key);
                churn.kept.push(key);
            }
        }
        3..=4 => {
            for _ in 0..200 + rng.below(800) {
                let key = churn.fresh("t");
                put(ks, &key);
                ks.db_mut(0).del(&key, NOW);
            }
        }
        5 => {
            ks.flush_ns(NS, NOW);
            churn.kept.clear();
            for key in untouched {
                put(ks, key);
            }
            churn.replaced = true;
            engaged.replacements_between += 1;
        }
        6 if !churn.rebuilt => {
            rebuild_in_place(ks, churn);
            churn.rebuilt = true;
        }
        _ => {}
    }
    observe(before, shape(ks), engaged);
}

/// A same-size rebuild, built: the kept churn keys removed, the table
/// doubled until its live entries and one group's fresh keys are at most a
/// quarter of it, then each home group filled with sixteen fresh keys homed
/// there and emptied again, which leaves it tombstones and no `EMPTY`. An
/// insert then crosses the load rule with tombstones past the live
/// entries, and the table rebuilds at its size (`Index::grow`'s recycle).
fn rebuild_in_place(ks: &mut Keyspace, churn: &mut Churn) {
    for key in churn.kept.drain(..) {
        ks.db_mut(0).del(&key, NOW);
    }
    let group = INDEX_GROUP_SLOTS;
    while (ks.db(0).expect("db 0").len() + group) * 4 > shape(ks).capacity {
        let from = shape(ks).capacity;
        let mut fresh = Vec::new();
        while shape(ks).capacity == from {
            assert!(fresh.len() < 1 << 20, "a seed's table never doubled");
            let key = churn.fresh("d");
            put(ks, &key);
            fresh.push(key);
        }
        for key in fresh {
            ks.db_mut(0).del(&key, NOW);
        }
    }
    let start = shape(ks);
    let groups = start.capacity / group;
    let mask = groups as u64 - 1;
    let hasher = StoreConfig::default().hasher;
    let mut homed: Vec<Vec<Vec<u8>>> = vec![Vec::new(); groups];
    let mut full = 0;
    while full < groups {
        let key = churn.fresh("s");
        let home = &mut homed[(hasher.hash(&key) & mask) as usize];
        if home.len() < group {
            home.push(key);
            full += usize::from(home.len() == group);
        }
    }
    for keys in homed {
        for key in &keys {
            put(ks, key);
        }
        for key in &keys {
            ks.db_mut(0).del(key, NOW);
        }
        if shape(ks) != start {
            return;
        }
    }
    panic!("seed {}: every group filled and emptied, and the table never rebuilt", churn.seed);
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
    // Engagement (ADR-0117), each read off what fired: every path this test
    // judges was reached, two doublings and one same-size rebuild at least.
    assert!(engaged.in_group_ends > 0, "VACUOUS: no leg ended inside a group: {engaged:?}");
    assert!(engaged.boundary_ends > 0, "VACUOUS: no leg ended at a boundary: {engaged:?}");
    assert!(engaged.doublings_between >= 2, "VACUOUS: under two doublings: {engaged:?}");
    assert!(engaged.same_size_between > 0, "VACUOUS: no same-size rebuild: {engaged:?}");
    assert!(engaged.replacements_between > 0, "VACUOUS: no replacement: {engaged:?}");
    assert!(engaged.restarts_instance > 0, "VACUOUS: no instance restart: {engaged:?}");
    assert!(engaged.restarts_epoch > 0, "VACUOUS: no epoch restart: {engaged:?}");
    assert!(engaged.completed > 0, "VACUOUS: no statement completed: {engaged:?}");
}

/// A leg's work is a `ScanWork`: one group's load and its slots at least,
/// so a budget under it is no leg's (ADR-0237 A2.2).
#[test]
fn a_scan_work_under_a_group_is_refused() {
    let least = (INDEX_GROUP_SLOTS + 1) as u32;
    assert_eq!(ScanWork::MIN.get().get(), least);
    for under in [0, 1, 2, least - 1] {
        assert_eq!(ScanWork::new(under), None, "{under} is under one group");
    }
    assert_eq!(ScanWork::new(least), Some(ScanWork::MIN));
    assert!(ScanWork::new(u32::MAX).is_some(), "no ceiling of its own");
}
