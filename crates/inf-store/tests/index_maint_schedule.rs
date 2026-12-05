//! The engine's property of an index's states (ADR-0223 table 2, D16; A2
//! rules 1, 8, 9): a generated schedule of writes, declarations, drops,
//! rebuilds, lost brackets, stop marks, restarts, flushes and ticks over two
//! stores, judged after every move.
//!
//! The judge reads the states as the engine shows them (`idx_phase`) and
//! keeps its own records: each store's documents and so each tree's entries,
//! by its own arithmetic; which index is *kept* and which *closed*; what
//! parked each and at which generation each stands. It holds:
//!
//! - `queued_empty`: a queued index holds nothing.
//! - `one_walk`: at most one index of a store is building.
//! - `served_exact`: a converged index holds exactly its documents' entries.
//! - `turn`: a walk begins only where its store builds nothing, and at the
//!   least (not closed, not kept, id) of the store's queued indexes.
//! - `cause`: a parked index carries what parked it, kept until it leaves; a
//!   mark replaces a loss's alone, and its own measure parks it only for a
//!   document its store holds that it cannot.
//! - `mark_stops`: a mark empties its copy's tree, and no walk fills it.
//! - `generation`: only a `REBUILD` moves an index's generation.
//! - `loss_vetoes`: a lost bracket leaves each index it measured vetoed or
//!   parked.
//! - `progress`: ticked to rest, no index is queued or building.
//! - `no_defect`: at rest, no call was on a state its edge does not leave.
//!
//! A refused write is accepted only where a converged index cannot hold the
//! key's old or new state, the building one its old state, or a closed index
//! stands in the store. A document's new state the building index alone
//! cannot hold is admitted, and parks it by its own measure (ADR-0223 D17).
#![cfg(feature = "doc")]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use inf_doc::path::compile;
use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::CellId;
use inf_foundation::time::Nanos;
use inf_store::{
    AttachState, BackfillBudget, IndexId, IndexKeyBuf, IndexKeyType, IndexScalar, IndexSpec,
    IndexState, KeyHasher, Keyspace, NsId, OrderedCursor, ParkedBy, PkRef, SetOptions, StopCause,
    StoreConfig, index_key_encode,
};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestCaseResult, TestRng, TestRunner};

const NOW: Nanos = Nanos(1_000_000_000);
/// Two stores, databases 0 and 1: the turn is a store's, the pick the cell's.
const STORES: usize = 2;
const KEYS: u8 = 6;
/// The match cap: a document of more `a` elements than this, one index on
/// `$.a[*]` cannot hold.
const MATCHES_MAX: usize = 4;
const LIVE_MAX: usize = 3;
const MOVES_MAX: usize = 200;
/// The CI count: every index state judged over 20,000 schedules, ≈ 94 s in a
/// debug build beside the other tests.
const CASES: u32 = 20_000;
/// One group a tick: a tick slices once, so at most one walk begins in it.
const SLICE: BackfillBudget = BackfillBudget { max_docs: 1, max_steps: 1 };
const REST_TICKS: usize = 64;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Path {
    A,
    B,
}

impl Path {
    fn source(self) -> &'static str {
        match self {
            Path::A => "$.a[*]",
            Path::B => "$.b",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    Doc { a: Vec<i64>, b: Option<i64> },
    Str,
}

impl Value {
    /// The values `path` matches, or `None` where they pass the match cap.
    fn matches(&self, path: Path) -> Option<BTreeSet<i64>> {
        match (self, path) {
            (Value::Str, _) => Some(BTreeSet::new()),
            (Value::Doc { a, .. }, Path::A) if a.len() > MATCHES_MAX => None,
            (Value::Doc { a, .. }, Path::A) => Some(a.iter().copied().collect()),
            (Value::Doc { b, .. }, Path::B) => Some(b.iter().copied().collect()),
        }
    }

    fn fits(&self, path: Path) -> bool {
        self.matches(path).is_some()
    }
}

#[derive(Clone, Debug)]
enum Move {
    Set { store: usize, key: u8, a: Vec<i64>, b: Option<i64> },
    Del { store: usize, key: u8 },
    Str { store: usize, key: u8 },
    Create { store: usize, path: Path },
    Drop { pick: usize },
    Rebuild { pick: usize },
    Lose { store: usize, key: u8 },
    Mark { pick: usize, cell: u16, stale: bool },
    Restart { pick: usize },
    Tick,
    Flush,
}

fn arb_move() -> impl Strategy<Value = Move> {
    let store = 0..STORES;
    let key = 0..KEYS;
    let values = prop::collection::vec(0i64..6, 0..=MATCHES_MAX + 1);
    let b = prop::option::of(0i64..6);
    prop_oneof![
        8 => (store.clone(), key.clone(), values, b)
            .prop_map(|(store, key, a, b)| Move::Set { store, key, a, b }),
        2 => (store.clone(), key.clone()).prop_map(|(store, key)| Move::Del { store, key }),
        1 => (store.clone(), key.clone()).prop_map(|(store, key)| Move::Str { store, key }),
        3 => (store.clone(), prop_oneof![Just(Path::A), Just(Path::B)])
            .prop_map(|(store, path)| Move::Create { store, path }),
        1 => any::<usize>().prop_map(|pick| Move::Drop { pick }),
        3 => any::<usize>().prop_map(|pick| Move::Rebuild { pick }),
        2 => (store, key).prop_map(|(store, key)| Move::Lose { store, key }),
        2 => (any::<usize>(), 1u16..4, prop::bool::weighted(0.2))
            .prop_map(|(pick, cell, stale)| Move::Mark { pick, cell, stale }),
        2 => any::<usize>().prop_map(|pick| Move::Restart { pick }),
        14 => Just(Move::Tick),
        1 => Just(Move::Flush),
    ]
}

/// The judge's record of one live index.
#[derive(Clone, Debug)]
struct Index {
    id: u32,
    store: usize,
    path: Path,
    generation: u64,
    /// Converged here since its last mark or own stop (ADR-0223 D18).
    kept: bool,
    /// A lost bracket measured it, and no walk begun since has ended.
    closed: bool,
    /// What the judge saw stop it, while it stays stopped.
    stopped: Option<Stopped>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Stopped {
    Parked(ParkedBy),
    Vetoed,
}

/// Cases in which each edge the properties read was reached.
#[derive(Default, Debug)]
struct Engaged {
    turn_contested: u64,
    turn_not_by_id: u64,
    queued_unmeasured: u64,
    mark_walking: u64,
    mark_over_loss: u64,
    mark_keeps_cause: u64,
    loss_walking: u64,
    restart: u64,
    restart_converged: u64,
    rebuild_walking: u64,
    own_measure: u64,
    /// Writes that parked the building index at their admit.
    noted_parks: u64,
    served_entries: u64,
}

struct Judge {
    docs: [BTreeMap<u8, Value>; STORES],
    indexes: Vec<Index>,
    next_id: u32,
    next_generation: u64,
}

type Phases = BTreeMap<u32, Option<AttachState>>;

fn ns(store: usize) -> NsId {
    NsId(u32::try_from(store).expect("two stores"))
}

fn key_bytes(key: u8) -> Vec<u8> {
    format!("k{key}").into_bytes()
}

fn json(a: &[i64], b: Option<i64>) -> String {
    let a: Vec<String> = a.iter().map(i64::to_string).collect();
    match b {
        Some(b) => format!(r#"{{"a":[{}],"b":{b}}}"#, a.join(",")),
        None => format!(r#"{{"a":[{}]}}"#, a.join(",")),
    }
}

fn entries(ks: &Keyspace, store: usize, id: u32) -> BTreeSet<(Vec<u8>, u64)> {
    let mut out = BTreeSet::new();
    let Some(tree) = ks.idx_tree(ns(store), IndexId(id)) else { return out };
    let mut cursor = OrderedCursor::from_start();
    while let Some((key, entry)) = tree.cursor_next(&mut cursor) {
        out.insert((key.to_vec(), entry.to_raw()));
    }
    out
}

/// The `JSON.SET`, `DEL` or `SET` of `key` in its bracket, as the plane runs
/// it: `false` where the bracket or the write refused it.
fn bracketed(ks: &mut Keyspace, store: usize, key: &[u8], value: Option<&Value>) -> bool {
    ks.idx_bracket_enter(ns(store)).expect("the guard is free");
    let Ok(bracket) = ks.idx_bracket_begin(ns(store), &[key], None) else {
        ks.idx_bracket_exit(ns(store));
        return false;
    };
    let target = ks.db_mut(store);
    let applied = match value {
        Some(Value::Doc { a, b }) => {
            let idoc = JsonParser::new().parse(json(a, *b).as_bytes()).expect("a document");
            let doc = CanonicalDoc::validate(&idoc).expect("canonical");
            target.json_set(key, &doc, Default::default(), NOW).is_ok()
        }
        Some(Value::Str) => target.set(key, b"plain", SetOptions::default(), NOW).is_ok(),
        None => {
            target.del(key, NOW);
            true
        }
    };
    ks.idx_bracket_commit(ns(store), bracket);
    ks.idx_bracket_exit(ns(store));
    applied
}

impl Judge {
    fn new() -> Judge {
        Judge { docs: Default::default(), indexes: Vec::new(), next_id: 1, next_generation: 1 }
    }

    fn phases(&self, ks: &Keyspace) -> Phases {
        let phase = |ix: &Index| (ix.id, ks.idx_phase(ns(ix.store), IndexId(ix.id)));
        self.indexes.iter().map(phase).collect()
    }

    fn pick(&self, pick: usize) -> Option<usize> {
        (!self.indexes.is_empty()).then(|| pick % self.indexes.len())
    }

    /// What an index on `path` of `store` holds converged; `None` where a
    /// document of the store passes its match cap.
    fn expected(&self, store: usize, path: Path) -> Option<BTreeSet<(Vec<u8>, u64)>> {
        let hasher = KeyHasher::default();
        let mut buf = IndexKeyBuf::new();
        let mut out = BTreeSet::new();
        for (&key, value) in &self.docs[store] {
            let pk = PkRef::from_key_hash(hasher.hash(&key_bytes(key))).to_raw();
            for n in value.matches(path)? {
                index_key_encode(IndexKeyType::I64, IndexScalar::I64(n), &mut buf).expect("i64");
                out.insert((buf.as_bytes().to_vec(), pk));
            }
        }
        Some(out)
    }

    /// Whether a refused write of `key` in `store` is one the judge accepts.
    fn refusal_owed(&self, before: &Phases, store: usize, key: u8, new: Option<&Value>) -> bool {
        let old = self.docs[store].get(&key);
        let unfit = |value: Option<&Value>, path| value.is_some_and(|v| !v.fits(path));
        self.indexes.iter().filter(|ix| ix.store == store).any(|ix| {
            let holder = before[&ix.id] == Some(AttachState::Converged);
            let building = matches!(before[&ix.id], Some(AttachState::Building(_)));
            let state_unfit = unfit(old, ix.path) || holder && unfit(new, ix.path);
            ix.closed || (holder || building) && state_unfit
        })
    }

    /// The building index of `store` that a document's new state passes:
    /// noted at its admit and parked by the write (ADR-0223 D17).
    fn noted(&self, before: &Phases, store: usize, new: Option<&Value>) -> Option<u32> {
        let new = new.filter(|value| matches!(value, Value::Doc { .. }))?;
        let ix = self.indexes.iter().find(|ix| {
            ix.store == store && matches!(before[&ix.id], Some(AttachState::Building(_)))
        })?;
        (!new.fits(ix.path)).then_some(ix.id)
    }

    fn step(&mut self, ks: &mut Keyspace, mv: &Move, engaged: &mut Engaged) -> TestCaseResult {
        let before = self.phases(ks);
        match *mv {
            Move::Set { store, key, ref a, b } => {
                let value = Value::Doc { a: a.clone(), b };
                self.write(ks, &before, store, key, Some(value), engaged)?;
            }
            Move::Str { store, key } => {
                self.write(ks, &before, store, key, Some(Value::Str), engaged)?
            }
            Move::Del { store, key } => self.write(ks, &before, store, key, None, engaged)?,
            Move::Create { store, path } => self.create(ks, store, path),
            Move::Drop { pick } => {
                if let Some(at) = self.pick(pick) {
                    let ix = self.indexes.remove(at);
                    ks.idx_drop_finish(IndexId(ix.id)).expect("a live index drops");
                }
            }
            Move::Rebuild { pick } => self.rebuild(ks, &before, pick, engaged),
            Move::Lose { store, key } => self.lose(ks, &before, store, key, engaged),
            Move::Mark { pick, cell, stale } => {
                self.mark(ks, &before, pick, cell, stale, engaged)?
            }
            Move::Restart { pick } => self.restart(ks, &before, pick, engaged),
            Move::Tick => self.tick(ks, &before, SLICE, engaged)?,
            Move::Flush => {
                ks.flush_all(NOW);
                for docs in &mut self.docs {
                    docs.clear();
                }
            }
        }
        self.judge(ks, engaged)
    }

    fn write(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        store: usize,
        key: u8,
        value: Option<Value>,
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let owed = self.refusal_owed(before, store, key, value.as_ref());
        // `JSON.SET` over a string is `WRONGTYPE`: nothing changes.
        let wrongtype = matches!(value, Some(Value::Doc { .. }))
            && self.docs[store].get(&key) == Some(&Value::Str);
        if !bracketed(ks, store, &key_bytes(key), value.as_ref()) {
            prop_assert!(owed || wrongtype, "a write refused that every measured index holds");
            return Ok(());
        }
        prop_assert!(!wrongtype, "`JSON.SET` over a string applied");
        let queued = self
            .indexes
            .iter()
            .any(|ix| ix.store == store && matches!(before[&ix.id], Some(AttachState::Queued)));
        engaged.queued_unmeasured += u64::from(queued);
        let noted = self.noted(before, store, value.as_ref());
        match value {
            Some(value) => self.docs[store].insert(key, value),
            None => self.docs[store].remove(&key),
        };
        let mut after = self.phases(ks);
        if let Some(id) = noted {
            let parked = Some(AttachState::Parked(ParkedBy::Stop(StopCause::OwnMeasure)));
            prop_assert_eq!(after[&id], parked, "index {} noted at the admit", id);
            engaged.noted_parks += 1;
            let ix = self.indexes.iter_mut().find(|ix| ix.id == id).expect("live");
            (ix.stopped, ix.kept) =
                (Some(Stopped::Parked(ParkedBy::Stop(StopCause::OwnMeasure))), false);
            after.insert(id, before[&id]);
        }
        prop_assert!(unmoved(before, &after), "a write moved an index's state: {:?}", after);
        Ok(())
    }

    fn create(&mut self, ks: &mut Keyspace, store: usize, path: Path) {
        if self.indexes.iter().filter(|ix| ix.store == store).count() >= LIVE_MAX {
            return;
        }
        let (id, generation) = (self.next_id, self.next_generation);
        (self.next_id, self.next_generation) = (id + 1, generation + 1);
        ks.idx_create(IndexSpec {
            id: IndexId(id),
            generation,
            ns: ns(store),
            name: format!("idx-{id}").into_bytes(),
            program: compile(path.source().as_bytes()).expect("a path").as_bytes().to_vec(),
            key_type: IndexKeyType::I64,
            state: IndexState::Declared,
        })
        .expect("declare");
        let ix = Index { id, store, path, generation, kept: false, closed: false, stopped: None };
        self.indexes.push(ix);
    }

    fn rebuild(&mut self, ks: &mut Keyspace, before: &Phases, pick: usize, engaged: &mut Engaged) {
        let Some(at) = self.pick(pick) else { return };
        let id = self.indexes[at].id;
        let catalog = ks.idx_registry().get_by_id(IndexId(id)).expect("live").state;
        if catalog != IndexState::Ready {
            return;
        }
        let generation = self.next_generation;
        self.next_generation += 1;
        ks.idx_rebuild(IndexId(id), generation).expect("a ready index rebuilds");
        engaged.rebuild_walking += u64::from(matches!(before[&id], Some(AttachState::Building(_))));
        let ix = &mut self.indexes[at];
        (ix.generation, ix.stopped) = (generation, None);
    }

    fn lose(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        store: usize,
        key: u8,
        engaged: &mut Engaged,
    ) {
        let key = key_bytes(key);
        ks.idx_bracket_enter(ns(store)).expect("the guard is free");
        let refused = match ks.idx_bracket_begin(ns(store), &[key.as_slice()], None) {
            Ok(bracket) => {
                // The command's span ends without its commit: the exit loses it.
                std::mem::forget(bracket);
                false
            }
            Err(_) => true,
        };
        ks.idx_bracket_exit(ns(store));
        if refused {
            return;
        }
        for ix in self.indexes.iter_mut().filter(|ix| ix.store == store) {
            match before[&ix.id] {
                Some(AttachState::Building(_)) => {
                    engaged.loss_walking += 1;
                    ix.stopped = Some(Stopped::Parked(ParkedBy::Stop(StopCause::Loss)));
                    ix.closed = true;
                }
                Some(AttachState::Converged) => {
                    ix.stopped = Some(Stopped::Vetoed);
                    ix.closed = true;
                }
                _ => {}
            }
        }
    }

    fn mark(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        pick: usize,
        cell: u16,
        stale: bool,
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let Some(at) = self.pick(pick) else { return Ok(()) };
        let ix = &mut self.indexes[at];
        let generation = if stale { ix.generation - 1 } else { ix.generation };
        let marked = ks.idx_park_by_mark((ns(ix.store), IndexId(ix.id), generation), CellId(cell));
        let Some(phase) = before[&ix.id] else { return Ok(()) };
        prop_assert_eq!(marked, !stale, "a mark parks the copy of its generation alone");
        if stale {
            return Ok(());
        }
        let by = match phase {
            AttachState::Parked(ParkedBy::Stop(StopCause::Loss)) => {
                engaged.mark_over_loss += 1;
                ParkedBy::Mark(CellId(cell))
            }
            AttachState::Parked(first) => {
                engaged.mark_keeps_cause += 1;
                first
            }
            AttachState::Building(_) => {
                engaged.mark_walking += 1;
                ParkedBy::Mark(CellId(cell))
            }
            _ => ParkedBy::Mark(CellId(cell)),
        };
        (ix.stopped, ix.kept) = (Some(Stopped::Parked(by)), false);
        Ok(())
    }

    fn restart(&mut self, ks: &mut Keyspace, before: &Phases, pick: usize, engaged: &mut Engaged) {
        let Some(at) = self.pick(pick) else { return };
        let ix = &mut self.indexes[at];
        let owed = matches!(
            before[&ix.id],
            Some(AttachState::Parked(ParkedBy::Stop(StopCause::Loss)) | AttachState::Vetoed)
        );
        if !owed {
            return;
        }
        engaged.restart += 1;
        engaged.restart_converged += u64::from(before[&ix.id] == Some(AttachState::Vetoed));
        ks.idx_restart(ns(ix.store), IndexId(ix.id));
        ix.stopped = None;
    }

    fn tick(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        budget: BackfillBudget,
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        ks.idx_backfill_tick(NOW, budget);
        let after = self.phases(ks);
        let queued = |phase: Option<AttachState>| matches!(phase, None | Some(AttachState::Queued));
        for at in 0..self.indexes.len() {
            let (id, store) = (self.indexes[at].id, self.indexes[at].store);
            let (was, now) = (before[&id], after[&id]);
            if queued(was) && !queued(now) {
                self.began(before, at, budget, engaged)?;
            }
            match now {
                Some(AttachState::Converged) if was != Some(AttachState::Converged) => {
                    let ix = &mut self.indexes[at];
                    (ix.kept, ix.closed) = (true, false);
                }
                Some(AttachState::Parked(ParkedBy::Stop(cause)))
                    if self.indexes[at].stopped.is_none() =>
                {
                    let path = self.indexes[at].path;
                    prop_assert_eq!(cause, StopCause::OwnMeasure, "index {} parked by a tick", id);
                    let unfit = self.docs[store].values().any(|value| !value.fits(path));
                    prop_assert!(unfit, "index {} parked with every document fitting", id);
                    engaged.own_measure += 1;
                    let ix = &mut self.indexes[at];
                    (ix.stopped, ix.kept) = (Some(Stopped::Parked(ParkedBy::Stop(cause))), false);
                }
                _ => {}
            }
        }
        // The fleet's flip on a one-cell node: the catalog follows the cell.
        for ix in &self.indexes {
            let registry = ks.idx_registry();
            let ready = registry.cell_state(IndexId(ix.id)) == Some(IndexState::Ready);
            let catalog = registry.get_by_id(IndexId(ix.id)).expect("live").state;
            if ready && catalog == IndexState::Backfilling {
                let flip =
                    ks.idx_registry_mut().set_catalog_state(IndexId(ix.id), IndexState::Ready);
                flip.expect("Backfilling → Ready");
            }
        }
        Ok(())
    }

    /// The index at `at` began its walk in this tick: its store built
    /// nothing, and it was first in the store's turn among the queued.
    fn began(
        &self,
        before: &Phases,
        at: usize,
        budget: BackfillBudget,
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        // A tick of more than one slice may end a walk and begin the next.
        if budget.max_steps > 1 {
            return Ok(());
        }
        let ix = &self.indexes[at];
        let store = || self.indexes.iter().filter(|other| other.store == ix.store);
        let building =
            store().any(|other| matches!(before[&other.id], Some(AttachState::Building(_))));
        prop_assert!(!building, "two indexes of one store building");
        let turn = |other: &Index| (!other.closed, !other.kept, other.id);
        let waiting: Vec<&Index> = store()
            .filter(|other| matches!(before[&other.id], None | Some(AttachState::Queued)))
            .collect();
        let first = waiting.iter().map(|other| turn(other)).min().expect("it waited");
        prop_assert_eq!(turn(ix), first, "a kept or closed one waited behind a lower id");
        engaged.turn_contested += u64::from(waiting.len() > 1);
        let lowest = waiting.iter().map(|other| other.id).min().expect("it waited");
        engaged.turn_not_by_id += u64::from(lowest != ix.id);
        Ok(())
    }

    /// The properties every move leaves holding.
    fn judge(&self, ks: &Keyspace, engaged: &mut Engaged) -> TestCaseResult {
        let mut walks = [0usize; STORES];
        for ix in &self.indexes {
            let Some(phase) = ks.idx_phase(ns(ix.store), IndexId(ix.id)) else {
                prop_assert!(ix.stopped.is_none(), "index {} stopped with no store", ix.id);
                continue;
            };
            let tree = entries(ks, ix.store, ix.id);
            let spec = ks.idx_registry().get_by_id(IndexId(ix.id)).expect("live");
            prop_assert_eq!(spec.generation, ix.generation, "the catalog's generation moved");
            match (ix.stopped, phase) {
                (Some(Stopped::Parked(by)), AttachState::Parked(cause)) => {
                    prop_assert_eq!(cause, by, "index {}'s cause", ix.id);
                    if matches!(by, ParkedBy::Mark(_)) {
                        prop_assert!(tree.is_empty(), "a slice walked after its copy's park");
                    }
                }
                (Some(Stopped::Vetoed), AttachState::Vetoed) => {}
                (None, AttachState::Queued) => {
                    prop_assert!(tree.is_empty(), "queued index {} holds entries", ix.id);
                }
                (None, AttachState::Building(_)) => walks[ix.store] += 1,
                (None, AttachState::Converged) => {
                    let expected = self.expected(ix.store, ix.path);
                    let Some(expected) = expected else {
                        return Err(TestCaseError::fail(format!("{} converged unfit", ix.id)));
                    };
                    engaged.served_entries += u64::from(!expected.is_empty());
                    prop_assert_eq!(
                        &tree,
                        &expected,
                        "converged index {} differs from its documents",
                        ix.id
                    );
                    let rows = ks.idx_sidecar_candidates(ns(ix.store));
                    let row = rows.iter().find(|row| row.0 == IndexId(ix.id));
                    prop_assert_eq!(row.map(|row| row.1), Some(ix.generation), "the generation");
                }
                (stopped, phase) => {
                    prop_assert!(
                        false,
                        "index {}: judged {:?}, engine {:?}",
                        ix.id,
                        stopped,
                        phase
                    );
                }
            }
        }
        prop_assert!(walks.iter().all(|&n| n <= 1), "two indexes of one store building");
        Ok(())
    }

    /// Ticked to rest, no index waits or walks: each converged or stopped.
    fn rest(&mut self, ks: &mut Keyspace, engaged: &mut Engaged) -> TestCaseResult {
        let moving = |phase: &Option<AttachState>| {
            matches!(phase, None | Some(AttachState::Queued | AttachState::Building(_)))
        };
        for _ in 0..REST_TICKS {
            let before = self.phases(ks);
            if !before.values().any(moving) {
                break;
            }
            self.tick(ks, &before, BackfillBudget::default(), engaged)?;
            self.judge(ks, engaged)?;
        }
        for (id, phase) in self.phases(ks) {
            prop_assert!(!moving(&phase), "index {} never converged at rest: {:?}", id, phase);
        }
        // A release build counts what a debug build asserts.
        let defects = ks.idx_counters_total().attach_defects;
        prop_assert_eq!(defects, 0, "a state's call its edge does not leave");
        Ok(())
    }
}

/// No state moved, but a store's materialization installing its indexes.
fn unmoved(before: &Phases, after: &Phases) -> bool {
    before.iter().all(|(id, &was)| match was {
        None => matches!(after[id], None | Some(AttachState::Queued)),
        Some(_) => after[id] == was,
    })
}

#[test]
fn a_schedule_keeps_every_index_state_judged() {
    let config = Config { cases: CASES, failure_persistence: None, ..Config::default() };
    let rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
    let mut runner = TestRunner::new_with_rng(config, rng);
    let engaged = RefCell::new(Engaged::default());
    let schedule = prop::collection::vec(arb_move(), 1..=MOVES_MAX);
    runner
        .run(&schedule, |moves| {
            let cfg = StoreConfig {
                doc_max_path_matches: u32::try_from(MATCHES_MAX).expect("small"),
                ..StoreConfig::default()
            };
            let mut ks = Keyspace::new(cfg);
            let mut judge = Judge::new();
            let mut engaged = engaged.borrow_mut();
            for mv in &moves {
                judge.step(&mut ks, mv, &mut engaged)?;
            }
            judge.rest(&mut ks, &mut engaged)
        })
        .expect("every move judged");
    let engaged = engaged.into_inner();
    let floors = [
        ("turn_contested", engaged.turn_contested),
        ("turn_not_by_id", engaged.turn_not_by_id),
        ("queued_unmeasured", engaged.queued_unmeasured),
        ("mark_walking", engaged.mark_walking),
        ("mark_over_loss", engaged.mark_over_loss),
        ("mark_keeps_cause", engaged.mark_keeps_cause),
        ("loss_walking", engaged.loss_walking),
        ("restart", engaged.restart),
        ("restart_converged", engaged.restart_converged),
        ("rebuild_walking", engaged.rebuild_walking),
        ("own_measure", engaged.own_measure),
        ("noted_parks", engaged.noted_parks),
        ("served_entries", engaged.served_entries),
    ];
    for (name, count) in floors {
        assert!(count > 0, "VACUOUS: {name} never reached ({engaged:?})");
    }
}
