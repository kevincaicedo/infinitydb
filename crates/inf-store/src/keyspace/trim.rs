//! Keyspace × the index trees' spares: the MAINTAIN tick that frees them a
//! budget at a time, the eviction passes' spares before keys, and what
//! `INFO` reads of them.

use super::*;

/// Figures of a cell's index trees that `idx_tree_bytes` does not split.
/// Population: cell; the counters are of this boot.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct IdxBacking {
    /// Allocations trims freed, chunks and their tables: a counter.
    pub trim_allocations: u64,
    /// Chunks freed in the step that dropped their tree, and not a budget at
    /// a time: a counter.
    pub tree_unsliced_drops: u64,
    /// Owned-only draws that found nothing owned: a counter, and a defect.
    pub reserve_short: u64,
    /// Retired trees in the reclaim queue: a gauge (ADR-0216 D9).
    pub reclaim_entries: u64,
    /// Chunks the reclaim queue freed: a counter.
    pub reclaim_chunks_freed: u64,
    /// Bytes of the suffix heaps' free blocks and spare chunks.
    pub heap_free_bytes: u64,
    /// Bytes of the suffix heaps' spares under a live chunk, which no trim
    /// frees before that chunk drains.
    pub heap_pinned_bytes: u64,
}

/// Whose marked trees a trim may take.
#[cfg_attr(not(feature = "doc"), expect(dead_code, reason = "a slim build has no tree"))]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum TrimScope {
    /// Every store's.
    Cell,
    /// Those whose bytes the node hand's target counts (ADR-0068 A1): all
    /// but the stores with a budget of their own.
    Pool,
    /// One budgeted namespace's.
    Namespace(NsId),
}

/// What one MAINTAIN tick, or one write's gate, may still free of the trees'
/// spares. A trim step takes one and spends it, so the calls of a tick that
/// free spares share its row of `limits`: none can be made without it.
#[derive(Debug)]
pub struct TrimAllowance {
    #[cfg_attr(not(feature = "doc"), expect(dead_code, reason = "a slim build has no tree"))]
    left: u32,
}

impl TrimAllowance {
    /// A MAINTAIN tick's, for its trim and its eviction pass together.
    #[must_use]
    pub fn tick() -> TrimAllowance {
        TrimAllowance { left: crate::limits::IDX_TRIM_ALLOCATIONS_PER_TICK_MAX }
    }

    /// One blocked write's.
    pub(super) fn write() -> TrimAllowance {
        TrimAllowance { left: crate::limits::IDX_TRIM_ALLOCATIONS_PER_WRITE_MAX }
    }
}

/// What one trim step came to.
#[cfg_attr(not(feature = "doc"), expect(dead_code, reason = "a slim build has no tree"))]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum TrimStep {
    /// No tree of the scope is marked.
    Unmarked,
    /// One is, and the budget covers no step of it.
    Short,
    /// Allocations freed, above zero and within the budget.
    Freed(u32),
}

#[cfg(feature = "doc")]
impl Keyspace {
    /// One trim slice (MAINTAIN): frees spare chunks of marked trees, at most
    /// `budget` allocations and never above the tick's allowance; answers
    /// those freed, the units to charge. It resumes after the last tree it
    /// trimmed, so every marked tree has its turn before any has a second.
    pub fn idx_trim_tick(&mut self, budget: u32, spares: &mut TrimAllowance) -> u32 {
        let mut left = budget - self.reclaim_steps(budget, spares);
        while let TrimStep::Freed(freed) = self.trim_step(TrimScope::Cell, left, spares) {
            left = left.saturating_sub(freed);
        }
        if left < budget {
            self.refresh_pressure();
        }
        #[cfg(debug_assertions)]
        self.walk_next_tree();
        budget - left
    }

    /// The reclaim queue's head first (ADR-0216 D9): its retired trees share
    /// the tick's allocations with the marked ones, a step at a time while
    /// the budget and the allowance last. Answers the allocations freed.
    fn reclaim_steps(&mut self, budget: u32, spares: &mut TrimAllowance) -> u32 {
        let mut freed = 0;
        loop {
            let step = self.idx_reclaim.step(budget.saturating_sub(freed).min(spares.left));
            freed += step.freed;
            spares.left = spares.left.saturating_sub(step.freed);
            self.trim_allocations += u64::from(step.freed);
            self.trees.note_unsliced(step.unsliced);
            if !step.retired {
                return freed;
            }
        }
    }

    /// One step of the next marked tree of `scope`, after the last one a
    /// tick trimmed: at most `budget` allocations, and what `spares` has left,
    /// which it spends.
    pub(super) fn trim_step(
        &mut self,
        scope: TrimScope,
        budget: u32,
        spares: &mut TrimAllowance,
    ) -> TrimStep {
        let Some((ns, id)) = self.next_marked(scope) else { return TrimStep::Unmarked };
        let budget = budget.min(spares.left);
        let step = self
            .existing_store_mut(ns)
            .map_or(0, |mut store| store.idx_mut().trim_step(id, budget));
        if step == 0 {
            return TrimStep::Short;
        }
        #[cfg(not(inf_canary_trim_unbounded))]
        debug_assert!(step <= budget, "a step frees at most its budget");
        spares.left = spares.left.saturating_sub(step);
        // The turns are the tick's: a pass trims within its own scope, and a
        // hand it moved would pass the other scopes' trees over.
        if scope == TrimScope::Cell {
            self.trim_at = Some((ns, id));
        }
        self.trim_allocations += u64::from(step);
        TrimStep::Freed(step)
    }

    /// The marked tree of `scope` that follows the last one a tick trimmed, in
    /// namespace and index order, around. Zero marked stores is one load;
    /// else a load a store and a step a marked tree, at most
    /// `INDEXES_PER_NODE_MAX` of them.
    fn next_marked(&self, scope: TrimScope) -> Option<(NsId, IndexId)> {
        if self.trees.marked_stores() == 0 {
            return None;
        }
        let (mut first, mut after) = (None, None);
        let stores = self.stores_by_ns().filter(|(ns, _, pooled)| match scope {
            TrimScope::Cell => true,
            TrimScope::Pool => *pooled,
            TrimScope::Namespace(only) => *ns == only,
        });
        for (ns, store, _) in stores {
            for at in store.idx.marked().map(|id| (ns, id)) {
                if first.is_none_or(|least| at < least) {
                    first = Some(at);
                }
                let follows = self.trim_at.is_none_or(|last| at > last);
                if follows && after.is_none_or(|least| at < least) {
                    after = Some(at);
                }
            }
        }
        after.or(first)
    }

    /// Every materialized store, its namespace, and whether the node hand's
    /// target counts its bytes.
    fn stores_by_ns(&self) -> impl Iterator<Item = (NsId, &CellStore, bool)> {
        let dbs = self.stores.dbs().map(|(db, store)| (NsId(db as u32), store, true));
        dbs.chain(self.stores.named().iter().map(|e| (e.id, e.store(), e.budget_share == 0)))
    }

    /// `INFO`'s figures: at most 64 words of a spare map a string tree, and
    /// no read a chunk.
    #[must_use]
    pub fn idx_backing(&self) -> IdxBacking {
        let mut total = IdxBacking {
            trim_allocations: self.trim_allocations,
            tree_unsliced_drops: self.trees.unsliced_drops(),
            reserve_short: self.trees.reserve_shorts(),
            reclaim_entries: self.idx_reclaim.backlog().0,
            reclaim_chunks_freed: self.idx_reclaim.chunks_freed(),
            ..IdxBacking::default()
        };
        for (_, tree) in self.all_stores().flat_map(|store| store.idx.trees()) {
            let backing = tree.backing();
            total.reserve_short += backing.reserve_shorts;
            total.heap_free_bytes += backing.heap_free_bytes;
            total.heap_pinned_bytes += backing.heap_pinned_bytes;
        }
        total
    }

    /// The debug build's walk at MAINTAIN rate: the next tree's, once the
    /// ticks since the last one earned the entries it had when its turn
    /// came. A tree that grew past them is passed over: its growth holds no
    /// other tree's turn back.
    #[cfg(debug_assertions)]
    fn walk_next_tree(&mut self) {
        /// Entries a tick earns: what a debug walk may cost a tick, amortized.
        const WALK_ENTRIES_PER_TICK: u64 = 64;
        self.walk_earned += WALK_ENTRIES_PER_TICK;
        let trees = || {
            self.stores_by_ns().flat_map(|(ns, store, _)| {
                store.idx.trees().map(move |(id, tree)| ((ns, id), tree))
            })
        };
        let next = trees().filter(|(at, _)| self.walk_at.is_none_or(|last| *at > last));
        let Some((at, tree)) = next.min_by_key(|(at, _)| *at) else {
            self.walk_at = None;
            return;
        };
        let len = tree.len();
        if self.walk_earned < self.walk_price.unwrap_or(len) {
            self.walk_price = self.walk_price.or(Some(len));
            return;
        }
        if len <= self.walk_earned {
            let checked = tree.validate();
            debug_assert_eq!(checked, Ok(()), "index {} of namespace {}", at.1.0, at.0.0);
            self.walks += 1;
        }
        self.walk_at = Some(at);
        self.walk_earned = 0;
        self.walk_price = None;
    }

    /// A fault in an attached tree, for the suites of what walks it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn idx_plant_fault(&mut self, ns: NsId, id: IndexId) {
        if let Some(tree) = self.idx_sidecar_tree_mut(ns, id) {
            tree.plant_fault();
        }
    }

    /// Trees the debug build's MAINTAIN walk has read, all sound.
    #[cfg(debug_assertions)]
    #[must_use]
    pub fn idx_walks(&self) -> u64 {
        self.walks
    }
}

#[cfg(not(feature = "doc"))]
impl Keyspace {
    pub(super) fn trim_step(
        &mut self,
        _scope: TrimScope,
        _budget: u32,
        _spares: &mut TrimAllowance,
    ) -> TrimStep {
        TrimStep::Unmarked
    }

    #[must_use]
    pub fn idx_backing(&self) -> IdxBacking {
        IdxBacking::default()
    }
}

#[cfg(all(test, feature = "doc"))]
mod tests {
    use super::*;
    use crate::death::DeathRun;
    use crate::index_key::IndexKeyType;
    use crate::index_registry::INDEXES_PER_NODE_MAX;
    use crate::limits::{
        IDX_TRIM_ALLOCATIONS_PER_TICK_MAX, IDX_TRIM_ALLOCATIONS_PER_WRITE_MAX,
        IDX_TRIM_STEP_ALLOCATIONS, POOL_SPARE_CHUNKS_KEEP,
    };
    use crate::ordered::PkRef;
    use crate::ordered::tests::{ALLOC, view};
    use crate::store::SetOptions;

    const NOW: Nanos = Nanos(1_000_000_000);
    const CACHE: NsId = NsId(16);

    /// Indexes by id from 1 up: even ids fixed keys, odd ones 48-byte keys.
    fn key(id: IndexId, v: u64) -> Vec<u8> {
        let mut key = v.to_be_bytes().to_vec();
        if id.0 % 2 == 1 {
            key.resize(48, 0x61);
        }
        key
    }

    fn declare(ks: &mut Keyspace, ns: NsId, id: IndexId) {
        ks.idx_create(IndexSpec {
            id,
            generation: 1,
            ns,
            name: format!("by-{}", id.0).into_bytes(),
            program: inf_doc::path::compile(b"$.n").expect("a path").as_bytes().to_vec(),
            key_type: if id.0 % 2 == 1 { IndexKeyType::Utf8 } else { IndexKeyType::I64 },
            state: IndexState::Declared,
        })
        .expect("declare");
        for state in [IndexState::Backfilling, IndexState::Ready] {
            ks.indexes.set_catalog_state(id, state).expect("an admitted edge");
        }
    }

    fn fill(ks: &mut Keyspace, ns: NsId, id: IndexId, values: core::ops::Range<u64>) {
        for v in values {
            let at = PkRef::from_key_hash(v);
            assert_eq!(ks.idx_tree_insert(ns, id, &key(id, v), at), Some(Ok(true)));
        }
    }

    fn remove(ks: &mut Keyspace, ns: NsId, id: IndexId, v: u64) -> bool {
        let tree = ks.idx_sidecar_tree_mut(ns, id).expect("attached");
        tree.remove(&key(id, v), &view(v))
    }

    /// The keyspace with an index on db 0, `[1, 2]` of them.
    fn indexed(ids: &[u32]) -> Keyspace {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        for &id in ids {
            declare(&mut ks, NsId(0), IndexId(id));
        }
        ks
    }

    fn cache(ks: &mut Keyspace, policy: EvictionPolicy, maxmemory: Option<u64>) {
        named(ks, NsMode::Memory, Some(policy), maxmemory);
    }

    fn named(
        ks: &mut Keyspace,
        mode: NsMode,
        policy: Option<EvictionPolicy>,
        maxmemory: Option<u64>,
    ) {
        let census = CapCensus::new(inf_foundation::CellId(0)).0;
        let spec = NsSpec {
            id: CACHE,
            name: b"cache".to_vec(),
            mode,
            fsync: (mode == NsMode::Durable).then_some(FsyncClass::Always),
            policy,
            maxmemory,
            tier: None,
            path_entries_max: None,
        };
        ks.ns_create(spec, &census).expect("create");
        ks.ns_store_mut(CACHE).expect("materialized");
    }

    fn set_keys(ks: &mut Keyspace, ns: NsId, keys: u32) {
        for i in 0..keys {
            let mut store =
                if ns.0 < 16 { ks.db_mut(0) } else { ks.ns_store_mut(ns).expect("store") };
            let name = format!("k{i}");
            store.set(name.as_bytes(), &[0u8; 128], SetOptions::default(), NOW).expect("set");
        }
    }

    fn tree(ks: &Keyspace, ns: NsId, id: IndexId) -> &crate::IndexTree {
        ks.idx_tree(ns, id).expect("attached")
    }

    /// A tick's trim alone.
    fn tick(ks: &mut Keyspace, budget: u32) -> u32 {
        ks.idx_trim_tick(budget, &mut TrimAllowance::tick())
    }

    /// A tick's eviction pass alone.
    fn evict_tick(ks: &mut Keyspace, max_evictions: u32) -> EvictStats {
        ks.evict_tick(
            NOW,
            EvictBudget { max_evictions },
            &mut TrimAllowance::tick(),
            &mut DeathRun::new(),
        )
    }

    /// Ticks while a store is marked; each frees something.
    fn drain(ks: &mut Keyspace) -> u32 {
        let mut ticks = 0;
        while ks.trees.marked_stores() > 0 {
            assert!(tick(ks, u32::MAX) > 0, "a marked tree's tick frees something");
            ticks += 1;
        }
        ticks
    }

    /// Every store's mask is its trees' own answer, and the cell's count the
    /// stores whose mask is not zero.
    fn check_marks(ks: &Keyspace) {
        let mut stores = 0;
        for (ns, store, _) in ks.stores_by_ns() {
            let marked: Vec<_> = store.idx.marked().collect();
            let free =
                store.idx.trees().filter(|(_, tree)| tree.trim_marked(POOL_SPARE_CHUNKS_KEEP));
            assert_eq!(marked, free.map(|(id, _)| id).collect::<Vec<_>>(), "namespace {}", ns.0);
            stores += u32::from(!marked.is_empty());
        }
        assert_eq!(ks.trees.marked_stores(), stores, "the stores with a marked tree");
    }

    /// Each site that empties a tree makes no allocator call for it and drops
    /// nothing; the ticks then free its spares, 16 allocations a tick, down to
    /// one chunk a pool.
    #[test]
    fn a_site_that_empties_a_tree_frees_nothing_and_the_ticks_free_the_rest() {
        type Site = fn(&mut Keyspace);
        let sites: [(&str, Site); 5] = [
            ("FLUSHDB", |ks| ks.flush_ns(NsId(0), NOW)),
            ("FLUSHALL", |ks| ks.flush_all(NOW)),
            ("a rebuild", |ks| {
                for id in [1, 2] {
                    ks.idx_rebuild(IndexId(id), 2).expect("ready");
                }
            }),
            ("a sidecar's discard", |ks| {
                for id in [1, 2] {
                    ks.idx_sidecar_reset(NsId(0), IndexId(id));
                }
            }),
            ("a boot veto's discharge", |ks| {
                ks.db_mut(0).idx_mut().veto_all_for_test();
                for id in [1, 2] {
                    assert!(
                        ks.idx_sidecar_discharge_veto(NsId(0), IndexId(id)).is_some(),
                        "it was set"
                    );
                }
            }),
        ];
        for (site, empty) in sites {
            let run = |ids: &[u32], filled: u64| {
                let mut ks = indexed(&[1, 2]);
                for &id in ids {
                    fill(&mut ks, NsId(0), IndexId(id), 0..filled);
                }
                let was = ks.report().idx_tree_bytes;
                let before = (ALLOC.thread_allocations(), ALLOC.thread_freed_bytes());
                empty(&mut ks);
                let after = (ALLOC.thread_allocations(), ALLOC.thread_freed_bytes());
                (ks, was, (after.0 - before.0, after.1 - before.1))
            };
            let (_, _, bare) = run(&[], 0);
            let (mut ks, was, took) = run(&[1, 2], 20_000);
            let dropped = ks.idx_backing().tree_unsliced_drops;
            assert_eq!(dropped, 0, "{site}: chunks freed inside the step");
            assert_eq!(took, bare, "{site}: allocator calls and freed bytes of the trees");
            assert_eq!(ks.report().idx_tree_bytes, was, "{site}: spares count until freed");
            check_marks(&ks);
            let start = ks.idx_backing().trim_allocations;
            let ticks = drain(&mut ks);
            let trimmed = ks.idx_backing().trim_allocations - start;
            assert_eq!(
                u64::from(ticks),
                trimmed.div_ceil(u64::from(IDX_TRIM_ALLOCATIONS_PER_TICK_MAX)),
                "{site}: {trimmed} allocations"
            );
            let chunks = [1, 2].map(|id| tree(&ks, NsId(0), IndexId(id)).chunks());
            assert_eq!(chunks, [3, 2], "{site}: one chunk of each pool it used");
            let mut fresh = indexed(&[1, 2]);
            for id in [1, 2] {
                fill(&mut fresh, NsId(0), IndexId(id), 0..33);
            }
            assert_eq!(ks.report().idx_tree_bytes, fresh.report().idx_tree_bytes, "{site}");
            // What is left is a tree like any other.
            for id in [1, 2] {
                fill(&mut ks, NsId(0), IndexId(id), 0..5_000);
                assert_eq!(tree(&ks, NsId(0), IndexId(id)).validate(), Ok(()), "{site}");
            }
            check_marks(&ks);
        }
    }

    /// At every budget a tick frees at most it, and at most the cell's limit;
    /// from two up, a chunk and the table it leaves too large, it frees
    /// something while a tree is marked.
    #[test]
    fn a_tick_keeps_to_its_budget() {
        let mut ks = indexed(&[1, 2]);
        for round in 0..4 {
            for id in [1, 2] {
                fill(&mut ks, NsId(0), IndexId(id), 0..20_000);
            }
            ks.flush_ns(NsId(0), NOW);
            for budget in [0, 1, 2, 3, 4, 5, 15, 16, 17, u32::MAX] {
                let before = ks.idx_backing().trim_allocations;
                let marked = ks.trees.marked_stores() > 0;
                let answered = tick(&mut ks, budget);
                let freed = ks.idx_backing().trim_allocations - before;
                let most = u64::from(budget.min(IDX_TRIM_ALLOCATIONS_PER_TICK_MAX));
                assert!(freed <= most, "a tick of {budget} freed {freed}");
                assert_eq!(u64::from(answered), freed, "what it charges");
                if marked && budget >= 2 {
                    assert!(freed > 0, "round {round}: a tick of {budget} freed nothing");
                }
                check_marks(&ks);
            }
            drain(&mut ks);
        }
    }

    /// Every marked tree is trimmed once before any is twice, across stores,
    /// an index's drop and a store's.
    #[test]
    fn every_marked_tree_has_its_turn() {
        let mut ks = indexed(&[2, 4, 6]);
        cache(&mut ks, EvictionPolicy::AllKeysRandom, None);
        declare(&mut ks, CACHE, IndexId(8));
        let all = [(0, 2), (0, 4), (0, 6), (16, 8)].map(|(ns, id)| (NsId(ns), IndexId(id)));
        for (ns, id) in all {
            fill(&mut ks, ns, id, 0..20_000);
        }
        ks.flush_all(NOW);
        let turn = |ks: &mut Keyspace| {
            assert!(matches!(
                ks.trim_step(TrimScope::Cell, 1, &mut TrimAllowance::tick()),
                TrimStep::Freed(1)
            ));
            ks.trim_at.expect("a tree was trimmed")
        };
        for _ in 0..3 {
            assert_eq!(all.map(|_| turn(&mut ks)), all);
        }
        assert_eq!(turn(&mut ks), all[0]);
        let chunks = tree(&ks, NsId(0), IndexId(4)).chunks();
        ks.idx_drop_finish(IndexId(4)).expect("declared");
        assert_eq!(ks.idx_backing().tree_unsliced_drops, chunks, "an index's drop is counted");
        check_marks(&ks);
        assert_eq!([0; 3].map(|_| turn(&mut ks)), [all[2], all[3], all[0]]);
        let chunks = chunks + tree(&ks, CACHE, IndexId(8)).chunks();
        ks.ns_drop_uncataloged(b"cache").expect("known");
        assert_eq!(ks.idx_backing().tree_unsliced_drops, chunks, "a store's drop is counted");
        check_marks(&ks);
        assert_eq!([0; 3].map(|_| turn(&mut ks)), [all[2], all[0], all[2]]);
        drain(&mut ks);
    }

    /// The turns are the tick's: passes of each scope between its steps move
    /// none of them.
    #[test]
    fn a_pass_takes_no_turn_of_the_tick() {
        let mut ks = indexed(&[2, 4]);
        cache(&mut ks, EvictionPolicy::AllKeysRandom, Some(1));
        declare(&mut ks, CACHE, IndexId(8));
        let all = [(0, 2), (0, 4), (16, 8)].map(|(ns, id)| (NsId(ns), IndexId(id)));
        for (ns, id) in all {
            fill(&mut ks, ns, id, 0..40_000);
        }
        ks.flush_all(NOW);
        for _ in 0..3 {
            for at in all {
                let turn = ks.trim_step(TrimScope::Cell, 1, &mut TrimAllowance::tick());
                assert!(matches!(turn, TrimStep::Freed(1)));
                assert_eq!(ks.trim_at, Some(at));
                for scope in [TrimScope::Pool, TrimScope::Namespace(CACHE)] {
                    let pass = ks.trim_step(scope, 1, &mut TrimAllowance::tick());
                    assert!(matches!(pass, TrimStep::Freed(1)), "VACUOUS: {scope:?} {pass:?}");
                }
            }
        }
    }

    /// Under a node limit the write gate and the tick free the spares of the
    /// trees the hand's target counts before any key, whatever the policy; a
    /// budgeted namespace's are not theirs.
    #[test]
    fn the_node_hand_frees_spares_before_keys() {
        for policy in [EvictionPolicy::AllKeysRandom, EvictionPolicy::NoEviction] {
            for tick in [false, true] {
                let mut ks = indexed(&[1]);
                cache(&mut ks, EvictionPolicy::AllKeysRandom, Some(1 << 30));
                declare(&mut ks, CACHE, IndexId(2));
                fill(&mut ks, NsId(0), IndexId(1), 0..20_000);
                fill(&mut ks, CACHE, IndexId(2), 0..20_000);
                ks.flush_all(NOW);
                assert_eq!(self::tick(&mut ks, 1), 1, "the next turn is the namespace's tree");
                let other = tree(&ks, CACHE, IndexId(2)).memory().total_bytes();
                set_keys(&mut ks, NsId(0), 100);
                let spares = tree(&ks, NsId(0), IndexId(1)).memory().total_bytes();
                let limit = ks.pool_used_bytes() - spares / 2;
                ks.set_pressure(PressureConfig { limit_bytes: limit, policy, samples: 5 });
                assert!(ks.over_limit(), "the spares count until freed");
                if tick {
                    let evicted = evict_tick(&mut ks, 64);
                    assert_eq!(evicted.evicted, 0, "a key died with a tree marked");
                    assert!((1..=16).contains(&evicted.spares_freed));
                } else {
                    assert_eq!(ks.free_for_write(NOW), Ok(()), "{policy:?}");
                }
                assert_eq!(ks.db(0).expect("db 0").len(), 100, "keys died with a tree marked");
                assert!(tick || !ks.over_limit());
                let left = tree(&ks, CACHE, IndexId(2)).memory().total_bytes();
                assert_eq!(left, other, "its spares are its own budget's");
                assert_eq!(ks.trees.marked_stores(), 2, "a pass stops at its target");
                check_marks(&ks);
            }
        }
    }

    /// A named store with no budget of its own is the node's: its trees'
    /// spares go before any key, as those of a durable namespace do.
    #[test]
    fn the_node_hand_frees_the_spares_of_every_store_it_counts() {
        for mode in [NsMode::Memory, NsMode::Durable] {
            for tick in [false, true] {
                let mut ks = Keyspace::new(
                    StoreConfig::default(),
                    &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
                );
                named(&mut ks, mode, None, None);
                declare(&mut ks, CACHE, IndexId(1));
                fill(&mut ks, CACHE, IndexId(1), 0..20_000);
                ks.idx_sidecar_reset(CACHE, IndexId(1));
                set_keys(&mut ks, NsId(0), 100);
                let spares = tree(&ks, CACHE, IndexId(1)).memory().total_bytes();
                let limit_bytes = ks.pool_used_bytes() - spares / 2;
                let policy = EvictionPolicy::AllKeysRandom;
                ks.set_pressure(PressureConfig { limit_bytes, policy, samples: 5 });
                assert!(ks.over_limit(), "the spares count until freed");
                if tick {
                    let pass = evict_tick(&mut ks, 64);
                    assert!((1..=16).contains(&pass.spares_freed), "{mode:?}: {pass:?}");
                } else {
                    assert_eq!(ks.free_for_write(NOW), Ok(()), "{mode:?}");
                }
                let keys = ks.db(0).expect("db 0").len();
                assert_eq!(keys, 100, "{mode:?}: keys died with a tree marked");
                assert_eq!(ks.trees.marked_stores(), 1, "a pass stops at its target");
            }
        }
    }

    /// A pass whose last evictions cover no step of a marked tree evicts
    /// nothing: the pop that leaves one chunk cuts its pool's table too.
    #[test]
    fn a_pass_too_short_for_a_step_evicts_nothing() {
        for of_namespace in [false, true] {
            let mut ks = indexed(&[2]);
            cache(&mut ks, EvictionPolicy::AllKeysRandom, Some(1 << 30));
            declare(&mut ks, CACHE, IndexId(4));
            let (ns, id) = if of_namespace { (CACHE, 4) } else { (NsId(0), 2) };
            fill(&mut ks, ns, IndexId(id), 0..8_000);
            ks.idx_sidecar_reset(ns, IndexId(id));
            while tick(&mut ks, 1) == 1 {}
            assert_eq!(ks.trees.marked_stores(), 1, "VACUOUS: no step is left");
            set_keys(&mut ks, ns, 100);
            let policy = EvictionPolicy::AllKeysRandom;
            if of_namespace {
                ks.ns_set_memory(b"cache", Some(policy), Some(1)).expect("a budget");
            } else {
                ks.set_pressure(PressureConfig { limit_bytes: 1, policy, samples: 5 });
            }
            let keys = |ks: &Keyspace| {
                if of_namespace { ks.ns_store(ns) } else { ks.db(0) }.expect("store").len()
            };
            let pass = evict_tick(&mut ks, 1);
            assert_eq!((pass.evicted, pass.spares_freed), (0, 0), "a step costs two");
            assert_eq!(keys(&ks), 100, "a key died with a tree marked");
            let pass = evict_tick(&mut ks, 3);
            assert_eq!((pass.evicted, pass.spares_freed), (1, 2), "the step, then a key");
        }
    }

    /// A tick's frees alone lift the write path's flag.
    #[test]
    fn a_tick_alone_lifts_the_pressure_it_freed() {
        let mut ks = indexed(&[1]);
        fill(&mut ks, NsId(0), IndexId(1), 0..20_000);
        ks.flush_ns(NsId(0), NOW);
        let limit_bytes = ks.pool_used_bytes() - 1;
        let policy = EvictionPolicy::NoEviction;
        ks.set_pressure(PressureConfig { limit_bytes, policy, samples: 5 });
        assert!(ks.over_limit());
        assert!(tick(&mut ks, u32::MAX) > 0);
        assert!(!ks.over_limit(), "its frees brought the cell under its limit");
    }

    /// The shortfalls a tree counted outlive it.
    #[test]
    fn a_dropped_tree_keeps_its_shortfalls_counted() {
        let mut ks = indexed(&[1, 2]);
        for id in [IndexId(1), IndexId(2)] {
            let tree = ks.idx_sidecar_tree_mut(NsId(0), id).expect("attached");
            tree.unguarded().draw_short();
        }
        assert_eq!(ks.idx_backing().reserve_short, 2);
        ks.idx_drop_finish(IndexId(1)).expect("declared");
        assert_eq!(ks.idx_backing().reserve_short, 2, "a dropped tree's and a live one's");
        ks.idx_drop_finish(IndexId(2)).expect("declared");
        assert_eq!(ks.idx_backing().reserve_short, 2, "two dropped trees'");
    }

    /// The same for a namespace's own budget, which counts its trees alone.
    #[test]
    fn a_namespace_pass_frees_its_spares_before_its_keys() {
        for policy in [EvictionPolicy::AllKeysRandom, EvictionPolicy::NoEviction] {
            for tick in [false, true] {
                let mut ks = indexed(&[1]);
                cache(&mut ks, policy, Some(1 << 30));
                declare(&mut ks, CACHE, IndexId(2));
                fill(&mut ks, NsId(0), IndexId(1), 0..20_000);
                fill(&mut ks, CACHE, IndexId(2), 0..20_000);
                ks.flush_all(NOW);
                set_keys(&mut ks, CACHE, 100);
                let other = tree(&ks, NsId(0), IndexId(1)).memory().total_bytes();
                let spares = tree(&ks, CACHE, IndexId(2)).memory().total_bytes();
                let store = ks.ns_store(CACHE).expect("store");
                let share = store.used_bytes() + spares / 2;
                ks.ns_set_memory(b"cache", Some(policy), Some(share)).expect("a budget");
                assert!(ks.ns_over_limit(CACHE), "the spares count until freed");
                if tick {
                    let evicted = evict_tick(&mut ks, 64);
                    assert_eq!(evicted.evicted, 0, "a key died with a tree marked");
                    assert!((1..=16).contains(&evicted.spares_freed));
                } else {
                    assert_eq!(ks.ns_free_for_write(CACHE, NOW), Some(Ok(())), "{policy:?}");
                }
                assert_eq!(ks.ns_store(CACHE).expect("store").len(), 100, "its keys stay");
                let left = tree(&ks, NsId(0), IndexId(1)).memory().total_bytes();
                assert_eq!(left, other, "another store's spares are not its budget's");
                check_marks(&ks);
            }
        }
    }

    /// A tick's trim and its eviction pass free at most the tick's limit
    /// between them, whatever evictions the pass is given and however many
    /// budgets it serves; past it the pass ends, and a key dies in no tick
    /// that leaves a tree it counts marked.
    #[test]
    fn a_tick_frees_one_allowance_across_its_trim_and_its_passes() {
        let mut ks = indexed(&[1, 2]);
        cache(&mut ks, EvictionPolicy::AllKeysRandom, Some(1 << 30));
        declare(&mut ks, CACHE, IndexId(4));
        for (ns, id) in [(NsId(0), 1), (NsId(0), 2), (CACHE, 4)] {
            fill(&mut ks, ns, IndexId(id), 0..40_000);
        }
        ks.flush_all(NOW);
        set_keys(&mut ks, NsId(0), 2_000);
        set_keys(&mut ks, CACHE, 2_000);
        let policy = EvictionPolicy::AllKeysRandom;
        ks.set_pressure(PressureConfig { limit_bytes: 1, policy, samples: 5 });
        ks.ns_set_memory(b"cache", Some(policy), Some(1)).expect("a budget");
        let keys = |ks: &Keyspace| ks.db(0).expect("db 0").len();
        let spares = ks.idx_backing().trim_allocations;
        let (mut ticks, mut alone, mut died) = (0, 0, 0);
        while ks.trees.marked_stores() > 0 {
            let (was, held) = (ks.idx_backing().trim_allocations, keys(&ks));
            let mut left = TrimAllowance::tick();
            let trimmed = ks.idx_trim_tick([0, 5, u32::MAX][ticks % 3], &mut left);
            let pass = ks.evict_tick(
                NOW,
                EvictBudget { max_evictions: 4096 },
                &mut left,
                &mut DeathRun::new(),
            );
            let freed = ks.idx_backing().trim_allocations - was;
            assert_eq!(freed, u64::from(trimmed) + pass.spares_freed);
            assert!(freed <= u64::from(IDX_TRIM_ALLOCATIONS_PER_TICK_MAX), "a tick freed {freed}");
            assert!(freed > 0, "a tick freed nothing with a tree marked");
            alone += u32::from(trimmed == 0);
            let db_marked = ks.db(0).expect("db 0").idx.marked().count() > 0;
            assert!(!db_marked || keys(&ks) == held, "a key died with a tree marked");
            died += held - keys(&ks);
            ticks += 1;
        }
        let spares = ks.idx_backing().trim_allocations - spares;
        let least = spares.div_ceil(u64::from(IDX_TRIM_ALLOCATIONS_PER_TICK_MAX));
        assert!(ticks as u64 >= least && least > 4, "VACUOUS: {spares} spares, {ticks} ticks");
        assert!(alone > 0, "VACUOUS: no pass had the whole allowance");
        evict_tick(&mut ks, 64);
        assert!(died > 0 || keys(&ks) < 2_000, "VACUOUS: keys follow the spares");
    }

    /// A write's gate frees at most its own allowance, and past it ends with
    /// a tree marked and no key dead.
    #[test]
    fn a_gate_frees_its_own_allowance() {
        for of_namespace in [false, true] {
            let mut ks = indexed(&[1]);
            cache(&mut ks, EvictionPolicy::AllKeysRandom, Some(1));
            declare(&mut ks, CACHE, IndexId(3));
            fill(&mut ks, NsId(0), IndexId(1), 0..20_000);
            fill(&mut ks, CACHE, IndexId(3), 0..20_000);
            ks.flush_all(NOW);
            set_keys(&mut ks, NsId(0), 100);
            set_keys(&mut ks, CACHE, 100);
            let policy = EvictionPolicy::AllKeysRandom;
            ks.set_pressure(PressureConfig { limit_bytes: 1, policy, samples: 5 });
            for left in [0, 1, 2, 3, 4, 7] {
                let spares = &mut TrimAllowance { left };
                let pass = if of_namespace {
                    ks.evict_ns_toward(
                        0,
                        1,
                        INLINE_MAX_EVICTIONS,
                        spares,
                        NOW,
                        &mut DeathRun::new(),
                    )
                } else {
                    ks.evict_toward(1, INLINE_MAX_EVICTIONS, spares, NOW, &mut DeathRun::new())
                };
                assert!(pass.spares_freed <= u64::from(left), "{} of {left}", pass.spares_freed);
                assert!(left < 2 || pass.spares_freed > 0, "an allowance of {left} freed nothing");
                assert_eq!(pass.evicted, 0, "a key died with a tree marked");
                check_marks(&ks);
            }
            assert_eq!(TrimAllowance::write().left, IDX_TRIM_ALLOCATIONS_PER_WRITE_MAX);
        }
    }

    /// The gate, reached through `free_for_write`, frees at most its row of
    /// spares and answers `OOM` with a tree still marked and no key dead: the
    /// row binds, the pass's own bound being no lower.
    #[test]
    fn a_write_at_the_limit_frees_its_row_and_no_more() {
        let row = u64::from(IDX_TRIM_ALLOCATIONS_PER_WRITE_MAX);
        // Ascending keys leave leaves of 31, so a tree has nine chunks of them:
        // ten spare allocations each, its table's two cuts among them.
        let trees: Vec<u32> = (1..=INDEXES_PER_NODE_MAX as u32).map(|i| 2 * i).collect();
        let mut ks = indexed(&trees);
        for id in trees {
            fill(&mut ks, NsId(0), IndexId(id), 0..14_500);
        }
        ks.flush_all(NOW);
        set_keys(&mut ks, NsId(0), 100);
        let policy = EvictionPolicy::AllKeysRandom;
        ks.set_pressure(PressureConfig { limit_bytes: 1, policy, samples: 5 });
        let (before, held) = (ks.idx_backing().trim_allocations, ks.db(0).expect("db 0").len());
        assert_eq!(ks.free_for_write(NOW), Err(OpError::OutOfMemory));
        let freed = ks.idx_backing().trim_allocations - before;
        let step = u64::from(IDX_TRIM_STEP_ALLOCATIONS);
        assert!(freed <= row && freed + step > row, "the gate freed {freed} of its {row}");
        assert_eq!(ks.db(0).expect("db 0").len(), held, "a key died with a tree marked");
        assert!(ks.trees.marked_stores() > 0, "VACUOUS: the spares ran out before the row");
        check_marks(&ks);
    }

    /// A write one byte over the limit frees one step's spares and no more: a
    /// chunk and at most its table, then the gate reads its target again.
    #[test]
    fn a_write_a_byte_over_the_limit_frees_one_step() {
        let mut ks = indexed(&[1]);
        fill(&mut ks, NsId(0), IndexId(1), 0..20_000);
        ks.flush_ns(NsId(0), NOW);
        let limit_bytes = ks.pool_used_bytes() - 1;
        let policy = EvictionPolicy::AllKeysRandom;
        ks.set_pressure(PressureConfig { limit_bytes, policy, samples: 5 });
        let before = ks.idx_backing().trim_allocations;
        assert_eq!(ks.free_for_write(NOW), Ok(()));
        let freed = ks.idx_backing().trim_allocations - before;
        assert!((1..=2).contains(&freed), "one byte over freed {freed} allocations");
        assert!(ks.trees.marked_stores() > 0, "VACUOUS: no spare was left to free");
    }

    /// Once no counted tree is marked the pass evicts, and what it spent on
    /// spares is spent.
    #[test]
    fn keys_follow_the_spares_within_one_allowance() {
        let mut ks = indexed(&[2]);
        fill(&mut ks, NsId(0), IndexId(2), 0..5_000);
        ks.flush_ns(NsId(0), NOW);
        set_keys(&mut ks, NsId(0), 1_000);
        let pressure =
            PressureConfig { limit_bytes: 1, policy: EvictionPolicy::AllKeysRandom, samples: 5 };
        ks.set_pressure(pressure);
        let stats = evict_tick(&mut ks, 64);
        assert!(stats.spares_freed > 0, "VACUOUS: no spare was freed");
        assert!(stats.evicted > 0, "VACUOUS: no key was evicted");
        assert_eq!(stats.evicted + stats.spares_freed, 64, "one allowance for both");
        assert_eq!(ks.trees.marked_stores(), 0, "no key died before the last spare");
    }

    /// The debug build's walk names the fault of the tree whose turn it is.
    #[cfg(debug_assertions)]
    #[test]
    fn the_walk_names_a_planted_fault() {
        let mut ks = indexed(&[2, 4]);
        for id in [2, 4] {
            fill(&mut ks, NsId(0), IndexId(id), 0..100);
        }
        for _ in 0..8 {
            tick(&mut ks, 0);
        }
        assert!(ks.idx_walks() >= 2, "VACUOUS: the walk read no tree");
        ks.idx_plant_fault(NsId(0), IndexId(4));
        let walks = core::panic::AssertUnwindSafe(|| (0..8).for_each(|_| _ = tick(&mut ks, 0)));
        let caught = std::panic::catch_unwind(walks).expect_err("the fault was not reported");
        let said = caught.downcast_ref::<String>().map_or("", String::as_str);
        assert!(said.contains("index 4 of namespace 0"), "{said}");
    }

    /// A tree that grows as fast as the walk earns holds no other tree's
    /// turn back.
    #[cfg(debug_assertions)]
    #[test]
    fn a_growing_tree_holds_no_walk_back() {
        let mut ks = indexed(&[2, 4]);
        fill(&mut ks, NsId(0), IndexId(4), 0..10);
        fill(&mut ks, NsId(0), IndexId(2), 0..1_000);
        for at in 0..500 {
            fill(&mut ks, NsId(0), IndexId(2), 1_000 + at * 64..1_000 + (at + 1) * 64);
            tick(&mut ks, 0);
        }
        assert!(ks.idx_walks() >= 4, "{} walks", ks.idx_walks());
    }

    /// Spares under a live last chunk mark nothing and no tick frees one;
    /// the next draws take them, and the last block's leaving marks the tree.
    #[test]
    fn pinned_spares_wait_for_the_chunk_above_them() {
        let (id, db) = (IndexId(1), NsId(0));
        let mut ks = indexed(&[1]);
        fill(&mut ks, db, id, 0..20_000);
        for v in 0..19_999 {
            assert!(remove(&mut ks, db, id, v));
        }
        check_marks(&ks);
        assert_eq!(ks.trees.marked_stores(), 0, "nothing a step can free");
        assert_eq!(tick(&mut ks, u32::MAX), 0);
        let (was, bytes) = (ks.idx_backing(), ks.report().idx_tree_bytes);
        assert!(was.heap_pinned_bytes > 1 << 19, "VACUOUS: {was:?}");
        assert!(was.heap_pinned_bytes < was.heap_free_bytes, "free blocks are no spares");
        fill(&mut ks, db, id, 0..10_000);
        let reused = ks.idx_backing();
        assert_eq!(ks.report().idx_tree_bytes, bytes, "the draws took what was pinned");
        assert!(reused.heap_pinned_bytes < was.heap_pinned_bytes, "the lowest spares first");
        for v in (0..10_000).chain([19_999]) {
            assert!(remove(&mut ks, db, id, v));
        }
        check_marks(&ks);
        assert_eq!(ks.trees.marked_stores(), 1);
        assert_eq!(ks.idx_backing().heap_pinned_bytes, 0);
        drain(&mut ks);
        assert!(ks.report().idx_tree_bytes < bytes / 2);
    }

    /// An index dropped while its walk is half way, its trees' growths refused
    /// now and then: the ticks free all it held, no tick over its budget, and
    /// the store's other index keeps every pair.
    #[test]
    fn a_drop_in_mid_walk_gives_back_every_byte() {
        use inf_foundation::fault::{self, FaultSpec};
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        ks.db_mut(0);
        const DOCS: u64 = 3_000;
        for v in 0..DOCS {
            let json = format!(r#"{{"n":"{:040}"}}"#, v.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let idoc = inf_doc::JsonParser::new().parse(json.as_bytes()).expect("a document");
            let doc = inf_doc::CanonicalDoc::validate(&idoc).expect("canonical");
            let key = format!("d{v}");
            ks.db_mut(0).json_set(key.as_bytes(), &doc, Default::default(), NOW).expect("set");
        }
        let ids = [IndexId(1), IndexId(3)];
        for id in ids {
            ks.idx_create(IndexSpec {
                id,
                generation: 1,
                ns: NsId(0),
                name: format!("by-{}", id.0).into_bytes(),
                program: inf_doc::path::compile(b"$.n").expect("a path").as_bytes().to_vec(),
                key_type: IndexKeyType::Utf8,
                state: IndexState::Declared,
            })
            .expect("declare");
        }
        let budget = crate::BackfillBudget { max_docs: 16, max_steps: 64 };
        while tree(&ks, NsId(0), ids[0]).len() < DOCS / 2 {
            assert!(ks.idx_backfill_tick(NOW, budget).active > 0, "VACUOUS: the walk ended");
        }
        let held = tree(&ks, NsId(0), ids[0]).memory().total_bytes();
        let all = ks.report().idx_tree_bytes;
        let (mut store, issuer) = ks.existing_store_and_issuer(NsId(0)).expect("db 0");
        let detached = store.idx_mut().detach(ids[0], issuer).expect("attached");
        assert!(ks.idx_reclaim.push(detached));
        ks.indexes.remove(ids[0]).expect("declared");
        assert_eq!(ks.report().idx_tree_bytes, all, "its bytes are the cell's until freed");
        let (mut ticks, before) = (0, ALLOC.thread_freed_bytes());
        while !ks.idx_reclaim.is_empty() {
            // Its walk's twin goes on between the ticks.
            fault::arm(crate::fault::IDX_BACKING_REFUSE, FaultSpec::Nth(1 + ticks % 3));
            let was = ks.idx_backing().trim_allocations;
            let freed = tick(&mut ks, 3);
            fault::disarm(crate::fault::IDX_BACKING_REFUSE);
            assert!(freed <= 3, "a tick of three freed {freed}");
            let counted = ks.idx_backing().trim_allocations - was;
            assert_eq!(counted, u64::from(freed), "a tick charges what the queue freed");
            ticks += 1;
            assert!(ticks < 1_000, "the queue never drained");
        }
        assert!(ALLOC.thread_freed_bytes() - before >= held, "less was freed than it held");
        assert_eq!(ks.report().idx_tree_bytes, all - held, "all it held, and no other's");
        while ks.idx_backfill_tick(NOW, budget).active > 0 {}
        let other = tree(&ks, NsId(0), ids[1]);
        assert_eq!((other.len(), other.validate()), (DOCS, Ok(())));
        check_marks(&ks);
    }

    /// The marks stay the trees' answers through inserts, removals, truncates,
    /// ticks, refused draws and drops, in a fixed pseudo-random order.
    #[test]
    fn the_marks_follow_every_mutation() {
        use inf_foundation::fault::{self, FaultSpec};
        let mut ks = indexed(&[1, 2, 3, 4]);
        let mut held = [0u64; 5];
        let (mut seed, mut marked, mut refused) = (0x9E37_79B9_7F4A_7C15_u64, 0u32, 0u32);
        for step in 0..4_000u32 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let id = IndexId(1 + (seed >> 8) as u32 % 4);
            let count = &mut held[id.0 as usize];
            match seed % 16 {
                0..=6 => {
                    fill(&mut ks, NsId(0), id, *count..*count + 40);
                    *count += 40;
                }
                7..=11 => {
                    for v in count.saturating_sub(60)..*count {
                        assert!(remove(&mut ks, NsId(0), id, v));
                    }
                    *count = count.saturating_sub(60);
                }
                12 if seed & 0x100_0000 == 0 => {
                    ks.idx_sidecar_reset(NsId(0), id);
                    *count = 0;
                }
                13 => {
                    // Inserts up to one whose growth is refused.
                    for _ in 0..200 {
                        fault::arm(crate::fault::IDX_BACKING_REFUSE, FaultSpec::Nth(1));
                        let at = PkRef::from_key_hash(*count);
                        let got = ks.idx_tree_insert(NsId(0), id, &key(id, *count), at);
                        fault::disarm(crate::fault::IDX_BACKING_REFUSE);
                        if got != Some(Ok(true)) {
                            refused += 1;
                            break;
                        }
                        *count += 1;
                    }
                }
                _ => {
                    tick(&mut ks, seed as u32 % 8);
                }
            }
            marked += u32::from(ks.trees.marked_stores() > 0);
            check_marks(&ks);
            if step % 256 == 0 {
                assert_eq!(tree(&ks, NsId(0), id).validate(), Ok(()));
            }
        }
        assert!(marked > 100, "VACUOUS: marked at {marked} steps");
        assert!(refused > 10, "VACUOUS: {refused} draws refused");
        #[cfg(debug_assertions)]
        assert!(ks.idx_walks() > 50, "VACUOUS: {} debug walks", ks.idx_walks());
    }
}
