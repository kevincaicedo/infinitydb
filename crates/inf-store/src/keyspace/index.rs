//! Keyspace × secondary indexes (M4.5): declarations, attach-block
//! brackets, backfill custody, sidecar emission, and replay maintenance.

use super::*;
use crate::catalog::IndexPair;

/// A `CREATE`'s reservation on one cell (ADR-0216 D3): the
/// declaration its validate leg checked, with the room for it. Its apply
/// takes it with the receipt; dropped, it is released.
#[must_use]
#[derive(Debug)]
pub struct IdxCreateReserved {
    spec: IndexSpec,
}

impl IdxCreateReserved {
    /// The pair the reservation declares.
    #[must_use]
    pub fn pair(&self) -> IndexPair {
        IndexPair { id: self.spec.id, generation: self.spec.generation }
    }
}

/// A `DROP`'s reservation on one cell (ADR-0216 D3): the exact pair its
/// validate leg found declared, with a reclaim slot free under the ticket.
#[must_use]
#[derive(Debug)]
pub struct IdxDropReserved {
    pair: IndexPair,
}

/// A `REBUILD`'s reservation on one cell (ADR-0216 D3): the index its
/// validate leg found at the old generation, and the new one.
#[must_use]
#[derive(Debug)]
pub struct IdxRebuildReserved {
    rebuild: crate::catalog::IndexRebuild,
}

impl IdxRebuildReserved {
    /// The rebuild the reservation applies.
    #[must_use]
    pub fn rebuild(&self) -> crate::catalog::IndexRebuild {
        self.rebuild
    }
}

impl Keyspace {
    // ---- index declarations (M4.5-S03, ADR-0216 D2, D10) ----

    /// Registers an index declaration on this cell (the DDL fan's apply
    /// leg and the S10 origin leg share this path). The namespace-mode
    /// gate runs here — the registry itself is namespace-agnostic.
    ///
    /// # Errors
    /// `UnknownNamespace` for an unregistered named target;
    /// `TierRefusesIndexes` (ADR-0072 D8a); `InvalidProgram` from the
    /// gauntlet; the registry's own typed refusals.
    pub fn idx_create(&mut self, spec: IndexSpec) -> Result<(), IndexError> {
        self.idx_namespace_check(spec.ns)?;
        validate_program_gate(&spec.program)?;
        #[cfg(feature = "doc")]
        let attach = (spec.id, spec.generation, spec.key_type, spec.ns);
        #[cfg(feature = "doc")]
        let program = spec.program.clone();
        self.indexes.create(spec, false)?;
        // Attach-block sync point (ADR-0139 D1): a materialized store
        // gets its tree now; a lazy store installs at materialization.
        #[cfg(feature = "doc")]
        let trees = self.trees.clone();
        #[cfg(feature = "doc")]
        if let Some((mut store, issuer)) = self.existing_store_and_issuer(attach.3) {
            store.idx_mut().install(
                (attach.0, attach.1, attach.2),
                &program,
                false,
                issuer,
                &trees,
            );
        }
        self.refresh_pressure();
        Ok(())
    }

    /// A `CREATE`'s validate leg on this cell (ADR-0216 D3
    /// step 2): the namespace live and not tiered, the program
    /// through the gauntlet, the name free, under the cap; then the
    /// registry's and the attach block's room for the entry, reserved. It
    /// changes nothing else, so a refused program leaves the cell as it was.
    ///
    /// # Errors
    /// As [`idx_create`](Self::idx_create), and `Reserve` where the
    /// allocator refuses the room.
    pub fn idx_create_validate(
        &mut self,
        spec: IndexSpec,
    ) -> Result<IdxCreateReserved, IndexError> {
        self.idx_namespace_check(spec.ns)?;
        validate_program_gate(&spec.program)?;
        self.indexes.check_create(&spec)?;
        // Fault point: the allocator refuses this cell's room, the stand-in
        // for any one cell's refusal of the leg (the release fan's row).
        if inf_foundation::fault::fire(crate::fault::IDX_VALIDATE_REFUSE) {
            return Err(IndexError::Reserve);
        }
        self.indexes.try_reserve_one().map_err(|_| IndexError::Reserve)?;
        #[cfg(feature = "doc")]
        if let Some((mut store, _)) = self.existing_store_and_issuer(spec.ns) {
            store.idx_mut().try_reserve_one().map_err(|_| IndexError::Reserve)?;
        }
        // The plant: the validate leg applies its verb, so a program another
        // cell refuses leaves the declaration here (ADR-0216 D3 step 2).
        if cfg!(inf_canary_ddl_refused_applies) {
            let _ = self.idx_create(spec.clone());
        }
        Ok(IdxCreateReserved { spec })
    }

    /// A `CREATE`'s apply leg (ADR-0216 D3 step 4): registers the
    /// declaration `Declared` and attaches its empty tree, by the receipt
    /// of the catalog's swap, so never before it (ADR-0216 D3).
    ///
    /// # Errors
    /// None under the DDL ticket, which holds every check of the validate
    /// leg; a refusal is a defect the plane stops on, as a namespace
    /// `DROP`'s refused apply (ADR-0189 D4). `Unknown` where the receipt
    /// names another pair.
    pub fn idx_create_apply(
        &mut self,
        reserved: IdxCreateReserved,
        receipt: &crate::ns::ddl::IndexDeclared,
    ) -> Result<(), IndexError> {
        let IdxCreateReserved { spec } = reserved;
        if receipt.pair() != (IndexPair { id: spec.id, generation: spec.generation }) {
            return Err(IndexError::Unknown);
        }
        self.idx_create(spec)
    }

    /// A `DROP`'s validate leg on this cell (ADR-0216 D3 step 2): the exact
    /// pair is declared here, and the reclaim queue has the slot its apply
    /// will move the tree into. It changes nothing.
    ///
    /// # Errors
    /// `Unknown` where the cell holds no index of that pair; `ReclaimFull`
    /// where every slot holds a tree still being freed.
    pub fn idx_drop_validate(&mut self, pair: IndexPair) -> Result<IdxDropReserved, IndexError> {
        let spec = self.indexes.get_by_id(pair.id).ok_or(IndexError::Unknown)?;
        if spec.generation != pair.generation {
            return Err(IndexError::Unknown);
        }
        // The plant: the leg reserves no slot, so a full queue meets the
        // apply after the catalog's swap.
        #[cfg(feature = "doc")]
        if !self.idx_reclaim.has_room() && !cfg!(inf_canary_ddl_drop_ignores_full_queue) {
            return Err(IndexError::ReclaimFull);
        }
        Ok(IdxDropReserved { pair })
    }

    /// A `DROP`'s apply leg (ADR-0216 D3 step 4, D9), by the receipt of the
    /// catalog's swap: the declaration goes, and the tree, its walk
    /// cancelled with its entry, is emptied in place and moved into the
    /// reclaim slot; the MAINTAIN trim frees its chunks a budget at a time.
    ///
    /// # Errors
    /// None under the DDL ticket; `Unknown` where the receipt names another
    /// pair, or the queue has no slot: a defect the plane stops on.
    pub fn idx_drop_apply(
        &mut self,
        reserved: IdxDropReserved,
        receipt: &crate::ns::ddl::IndexRetired,
    ) -> Result<(), IndexError> {
        let IdxDropReserved { pair } = reserved;
        if receipt.pair() != pair {
            return Err(IndexError::Unknown);
        }
        #[cfg(feature = "doc")]
        if !self.idx_reclaim.has_room() {
            return Err(IndexError::ReclaimFull);
        }
        let spec = self.indexes.remove(pair.id)?;
        #[cfg(feature = "doc")]
        {
            let detached = self
                .existing_store_and_issuer(spec.ns)
                .and_then(|(mut store, issuer)| store.idx_mut().detach(pair.id, issuer));
            // The slot was checked above, under the same ticket.
            if let Some(tree) = detached
                && !self.idx_reclaim.push(tree)
            {
                return Err(IndexError::ReclaimFull);
            }
        }
        #[cfg(not(feature = "doc"))]
        let _ = spec;
        self.refresh_pressure();
        Ok(())
    }

    /// A `REBUILD`'s validate leg on this cell (ADR-0216 D3 step 2): the
    /// index is declared here at the old generation. It changes nothing.
    ///
    /// # Errors
    /// `Unknown` where the cell holds no index of that pair;
    /// `StaleGeneration` where the new generation is not above it.
    pub fn idx_rebuild_validate(
        &mut self,
        rebuild: crate::catalog::IndexRebuild,
    ) -> Result<IdxRebuildReserved, IndexError> {
        let spec = self.indexes.get_by_id(rebuild.id).ok_or(IndexError::Unknown)?;
        if spec.generation != rebuild.old {
            return Err(IndexError::Unknown);
        }
        if rebuild.new <= rebuild.old {
            return Err(IndexError::StaleGeneration);
        }
        // Fault point: this cell refuses the leg, the stand-in for any one
        // cell's refusal: under the ticket no other refusal reaches a
        // rebuild's program, whose refused end asks again after its cell's
        // retry delay (ADR-0216 D6).
        if inf_foundation::fault::fire(crate::fault::IDX_VALIDATE_REFUSE) {
            return Err(IndexError::Reserve);
        }
        Ok(IdxRebuildReserved { rebuild })
    }

    /// A `REBUILD`'s apply leg (ADR-0216 D3 step 4), by the receipt of the
    /// catalog's swap: the new generation `Backfilling`, the tree truncated
    /// in place and queued for its walk.
    ///
    /// # Errors
    /// None under the DDL ticket; `Unknown` where the receipt names another
    /// rebuild: a defect the plane stops on.
    pub fn idx_rebuild_apply(
        &mut self,
        reserved: IdxRebuildReserved,
        receipt: &crate::ns::ddl::IndexRebuilt,
    ) -> Result<(), IndexError> {
        let IdxRebuildReserved { rebuild } = reserved;
        if receipt.rebuild() != rebuild {
            return Err(IndexError::Unknown);
        }
        self.idx_rebuild(rebuild.id, rebuild.new)
    }

    /// The retired trees still being freed on this cell and the chunks
    /// they hold (`LIST`'s reclaim cell).
    #[must_use]
    pub fn idx_reclaim_backlog(&self) -> (u64, u64) {
        #[cfg(feature = "doc")]
        {
            self.idx_reclaim.backlog()
        }
        #[cfg(not(feature = "doc"))]
        {
            (0, 0)
        }
    }

    /// The retired trees' bytes, attributed to the cell until freed.
    pub(crate) fn idx_reclaim_memory(&self) -> crate::index_registry::IndexMemory {
        #[cfg(feature = "doc")]
        {
            self.idx_reclaim.memory()
        }
        #[cfg(not(feature = "doc"))]
        {
            crate::index_registry::IndexMemory::default()
        }
    }

    /// Whether the MAINTAIN trim has work: an index declared, or a retired
    /// tree not yet freed.
    #[must_use]
    pub fn idx_trim_due(&self) -> bool {
        #[cfg(feature = "doc")]
        {
            !self.indexes.is_empty() || !self.idx_reclaim.is_empty()
        }
        #[cfg(not(feature = "doc"))]
        {
            !self.indexes.is_empty()
        }
    }

    /// The namespace half of a `CREATE`'s checks: a named namespace is
    /// registered and not tiered (ADR-0072 D8a).
    fn idx_namespace_check(&self, ns: NsId) -> Result<(), IndexError> {
        if ns.0 >= FIRST_NAMED_NS_ID {
            let ns_spec = self.named.get_by_id(ns).ok_or(IndexError::UnknownNamespace(ns.0))?;
            if ns_spec.tier.is_some() {
                return Err(IndexError::TierRefusesIndexes);
            }
        }
        Ok(())
    }

    /// Tests alone: the entry and its tree go in the call, freed inline. A
    /// served `DROP` detaches the tree into a reclaim slot instead
    /// (ADR-0216 D9), so no shipped path frees a tree here.
    ///
    /// # Errors
    /// `Unknown` for an unregistered id.
    #[cfg(any(test, feature = "test-support"))]
    pub fn idx_drop_finish(&mut self, id: IndexId) -> Result<(), IndexError> {
        let spec = self.indexes.remove(id)?;
        #[cfg(feature = "doc")]
        if let Some(mut store) = self.existing_store_mut(spec.ns) {
            store.idx_mut().remove(id);
        }
        #[cfg(not(feature = "doc"))]
        let _ = spec;
        self.refresh_pressure();
        Ok(())
    }

    /// Rebuild on this cell: the catalog transition (generation bump,
    /// ADR-0216 D2) and the attach tree reset (ADR-0139 D1) together.
    ///
    /// # Errors
    /// `Unknown` / `InvalidTransition` (only `Ready` rebuilds).
    pub fn idx_rebuild(&mut self, id: IndexId, new_generation: u64) -> Result<(), IndexError> {
        self.indexes.rebuild(id, new_generation)?;
        #[cfg(feature = "doc")]
        {
            let ns = self.indexes.get_by_id(id).expect("just rebuilt").ns;
            if let Some((mut store, issuer)) = self.existing_store_and_issuer(ns) {
                let how = crate::index_maint::Requeue::Rebuild(new_generation);
                store.idx_mut().requeue(id, how, issuer);
            }
        }
        self.refresh_pressure();
        Ok(())
    }

    /// The per-cell index registry (lifecycle transitions, trees,
    /// binding validation — DDL/MAINTAIN-rate access only).
    pub fn idx_registry(&self) -> &IndexRegistry {
        &self.indexes
    }

    /// Folds one tick into the cumulative INFO totals (M4.5-S05).
    pub(crate) fn idx_backfill_note_totals(&mut self, stats: &BackfillTickStats) {
        self.backfill_docs_total += stats.docs_scanned;
        self.backfill_inserted_total += stats.entries_inserted;
        self.backfill_ticks_cut += u64::from(stats.cut);
    }

    /// The cumulative walk totals half of [`BackfillInfo`] (M4.5-S05).
    pub(crate) fn backfill_totals(&self) -> BackfillInfo {
        BackfillInfo {
            docs_scanned_total: self.backfill_docs_total,
            entries_inserted_total: self.backfill_inserted_total,
            walk_ticks_cut: self.backfill_ticks_cut,
            ..BackfillInfo::default()
        }
    }

    /// The registry, lent mutably inside this crate alone: a caller holding
    /// two keyspaces' `&mut IndexRegistry` could swap them and restart the
    /// catalog epoch unseen (ADR-0238 D5.3), so a caller outside it moves an
    /// index through the keyspace's own transitions below.
    pub(crate) fn idx_registry_mut(&mut self) -> &mut IndexRegistry {
        &mut self.indexes
    }

    /// One catalog-state transition of `id` on this cell, ADR-0075 D3's
    /// edges: the MAINTAIN edge's `Ready` flip, and the walks tests make.
    ///
    /// # Errors
    /// `Unknown` / the explicit `InvalidTransition`.
    pub fn idx_set_catalog_state(&mut self, id: IndexId, to: IndexState) -> Result<(), IndexError> {
        self.indexes.set_catalog_state(id, to)
    }

    /// Tests alone: one cell-machine transition of `id`, as this cell's
    /// backfill makes it.
    ///
    /// # Errors
    /// `Unknown` / the explicit `InvalidTransition`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn idx_set_cell_state(&mut self, id: IndexId, to: IndexState) -> Result<(), IndexError> {
        self.indexes.set_cell_state(id, to)
    }

    /// Whether `ns` carries any live index declaration — the recompute
    /// source for the S04 store-side cached flag (ADR-0072 D2), never
    /// the per-mutation consultation itself.
    #[must_use]
    pub fn ns_has_indexes(&self, ns: NsId) -> bool {
        self.indexes.has_indexes(ns)
    }

    /// The plane's bracket guard (M4.5-S04, ADR-0139 D3): one cheap test
    /// per write command — with zero indexes anywhere it is a load of an
    /// empty list's length.
    #[must_use]
    pub fn ns_indexed(&self, ns: NsId) -> bool {
        self.indexes.has_indexes(ns)
    }

    /// The store owning `ns` **iff already materialized** (attach sync
    /// points must never force materialization on the DDL path).
    #[cfg(feature = "doc")]
    pub(crate) fn existing_store_mut(&mut self, ns: NsId) -> Option<StoreMut<'_>> {
        self.existing_store_and_issuer(ns).map(|(store, _)| store)
    }

    /// Read-only resolution of `ns` to its store (defaults + named).
    #[cfg(feature = "doc")]
    pub(crate) fn existing_store(&self, ns: NsId) -> Option<&CellStore> {
        if ns.0 < FIRST_NAMED_NS_ID {
            self.stores.db(ns.0 as usize)
        } else {
            self.stores.named().iter().find(|e| e.id == ns).map(crate::store::NamedStore::store)
        }
    }

    /// The entries a read over `ns`'s documents may pass on this cell: its
    /// store's path entry limit, a numbered database's as a named
    /// namespace's, else the ceiling where this cell holds no store of `ns`,
    /// so the read finds no document here (ADR-0244 D1).
    #[cfg(feature = "doc")]
    #[must_use]
    pub fn doc_max_path_entries(&self, ns: NsId) -> u64 {
        self.existing_store(ns)
            .map_or(inf_doc::limits::PATH_WALK_ENTRIES_MAX, CellStore::doc_max_path_entries)
    }

    /// Enters the cell's guard for one bracket on `ns` (ADR-0139 A1.1): the
    /// plane takes it before `begin`, as an RAII value whose drop is
    /// [`idx_bracket_exit`](Self::idx_bracket_exit) on every path out.
    /// Materializes the store, as `begin` does.
    ///
    /// # Errors
    /// [`IdxMaintRefusal::NoBracket`](crate::IdxMaintRefusal::NoBracket)
    /// while another bracket's span is live on the cell: that bracket is
    /// untouched and commits as it would have.
    #[cfg(feature = "doc")]
    pub fn idx_bracket_enter(&mut self, ns: NsId) -> Result<(), crate::IdxMaintRefusal> {
        match self.bracket_store_mut(ns) {
            Some(mut store) => store.idx_bracket_enter(),
            None => Ok(()),
        }
    }

    /// The guard's exit for `ns`'s span: a bracket whose commit did not run
    /// is lost here, before any other command runs on the cell. Each index it
    /// closed asks for the node-wide rebuild if its replica reads `Ready`, and
    /// a walk it parked owes this cell's restart (ADR-0227 D13 step 3; ADR-0216
    /// D5), the registry being the keyspace's to read.
    #[cfg(feature = "doc")]
    pub fn idx_bracket_exit(&mut self, ns: NsId) {
        let Keyspace { stores, holds, indexes, .. } = self;
        let Some(mut store) = stores.lend(holds, super::lent_of(ns)) else { return };
        store.idx_bracket_exit();
        // The replica, never the cell machine: a copy converged here before
        // the fleet's flip restarts its own walk (ADR-0216 D5, D7).
        store.idx_mut().settle_rebuild_requests(|id| indexes.replica(id));
    }

    /// The rebuild a lost bracket asked for `(ns, id)` on this cell (ADR-0139
    /// A1.1 step 3); the index's rebuild program runs it. `None` until the store
    /// materializes or when undeclared.
    #[cfg(feature = "doc")]
    pub fn idx_rebuild_request(&self, ns: NsId, id: IndexId) -> Option<crate::RebuildRequest> {
        self.existing_store(ns).and_then(|s| s.idx.rebuild_request(id))
    }

    /// Whether any request on this cell is asked: step (2)'s read, one
    /// mask load a store (ADR-0216 D6), nothing more where none is.
    #[must_use]
    pub fn idx_rebuild_any_asked(&self) -> bool {
        self.all_stores().any(|store| store.idx.rebuild_any_asked())
    }

    /// Step (2) (ADR-0216 D6), its slot's permit and unit granted: the first
    /// asked request in ascending index id after `after`, wrapping, moves
    /// `InFlight` and is counted an attempt. `None` where none is asked.
    #[cfg(feature = "doc")]
    pub fn idx_rebuild_begin(&mut self, after: Option<IndexId>) -> Option<crate::RebuildStart> {
        let mut pick: Option<(IndexId, bool, NsId)> = None;
        for spec in self.indexes.iter() {
            let Some(store) = self.existing_store(spec.ns) else { continue };
            if store.idx.rebuild_request(spec.id) != Some(crate::RebuildRequest::Asked) {
                continue;
            }
            // Ids past `after` first, then the wrapped ones, each ascending.
            let wrapped = after.is_some_and(|after| spec.id <= after);
            let better = pick.is_none_or(|(id, w, _)| (wrapped, spec.id) < (w, id));
            if better {
                pick = Some((spec.id, wrapped, spec.ns));
            }
        }
        let (id, _, ns) = pick?;
        let generation = self.existing_store_mut(ns)?.idx_mut().rebuild_begin(id)?;
        Some(crate::RebuildStart { ns, id, generation })
    }

    /// The cell's own program's recheck, under the ticket and at the send
    /// (ADR-0216 D6): its request still reads `InFlight` at its generation.
    #[cfg(feature = "doc")]
    #[must_use]
    pub fn idx_rebuild_recheck(
        &self,
        start: crate::RebuildStart,
        at: crate::RebuildRecheck,
    ) -> bool {
        // The plants: the program skips the recheck under the ticket, or at
        // the send, so a moved request runs a second rebuild.
        let skipped = match at {
            crate::RebuildRecheck::Ticket => cfg!(inf_canary_ddl_request_skips_recheck),
            crate::RebuildRecheck::Send => cfg!(inf_canary_ddl_send_skips_recheck),
        };
        skipped
            || self
                .existing_store(start.ns)
                .is_some_and(|store| store.idx.rebuild_in_flight(start.id, start.generation))
    }

    /// The cell's own program's end that writes its request (ADR-0216 D6):
    /// `Refused` asks again, `Spent` sticks, each only where the request
    /// reads `InFlight` at the started generation; otherwise it is counted
    /// overtaken. An `Applied` end writes nothing: the apply cleared it.
    #[cfg(feature = "doc")]
    pub fn idx_rebuild_end(&mut self, start: crate::RebuildStart, end: crate::RebuildUnapplied) {
        if let Some(mut store) = self.existing_store_mut(start.ns) {
            store.idx_mut().rebuild_end(start.id, start.generation, end);
        }
    }

    /// A build without documents holds no index: step (2) begins nothing.
    #[cfg(not(feature = "doc"))]
    pub fn idx_rebuild_begin(&mut self, _after: Option<IndexId>) -> Option<crate::RebuildStart> {
        None
    }

    /// A build without documents holds no request: none stands.
    #[cfg(not(feature = "doc"))]
    #[must_use]
    pub fn idx_rebuild_recheck(
        &self,
        _start: crate::RebuildStart,
        _at: crate::RebuildRecheck,
    ) -> bool {
        false
    }

    /// A build without documents holds no request: the end writes nothing.
    #[cfg(not(feature = "doc"))]
    pub fn idx_rebuild_end(&mut self, _start: crate::RebuildStart, _end: crate::RebuildUnapplied) {}

    /// The requests stuck and those asked on this cell, a fold at `INFO`
    /// (`idx_rebuild_requests_stuck`, `idx_rebuild_requests_waiting`).
    #[must_use]
    pub fn idx_rebuild_gauges(&self) -> (u64, u64) {
        self.all_stores().fold((0, 0), |(stuck, waiting), store| {
            let (s, w) = store.idx.rebuild_gauges();
            (stuck + s, waiting + w)
        })
    }

    /// `(ns, id)`'s state on this cell (ADR-0223 table 2): the read `LIST`
    /// renders. `None` until the store materializes or when undeclared.
    #[cfg(feature = "doc")]
    pub fn idx_phase(&self, ns: NsId, id: IndexId) -> Option<crate::index_maint::AttachState> {
        self.existing_store(ns).and_then(|s| s.idx.state(id))
    }

    /// The cell's tick read a stop mark naming `(id, generation)` from cell
    /// `marker` (ADR-0223 A2 rule 1): this cell's copy parks by it. `false`
    /// where no copy of that generation is here.
    #[cfg(feature = "doc")]
    pub fn idx_park_by_mark(
        &mut self,
        (ns, id, generation): (NsId, IndexId, u64),
        marker: inf_foundation::CellId,
    ) -> bool {
        self.existing_store_and_issuer(ns).is_some_and(|(mut store, issuer)| {
            store.idx_mut().park_by_mark((id, generation), marker, issuer)
        })
    }

    /// The plane's read of the cell's log for this MAINTAIN tick (ADR-0227
    /// D21 rule 5): a walk that ends in it ends at `log.staged`, and a word
    /// is reported once `log.durable` reaches its walk's end.
    #[cfg(feature = "doc")]
    pub fn idx_note_log(&mut self, log: crate::IdxLog) {
        self.idx_log = log;
    }

    /// Step (1) of the tick (ADR-0227 D21 rules 1, 2): each copy whose bit
    /// is clear and whose generation a stop mark names is parked by the
    /// lowest marking cell. The bit is read first: a copy that has read
    /// `Ready` is never read against the board, so no mark reaches it and
    /// the steady state reads no board word (`marker(slot, generation)`
    /// scans every cell's). A copy parked already keeps its cause, but a
    /// loss's, and a boot's loaded tree waits for its commit.
    #[cfg(feature = "doc")]
    pub fn idx_marks_read(
        &mut self,
        ranks: &crate::IdxSlotRanks,
        marker: impl Fn(usize, u64) -> Option<inf_foundation::CellId>,
    ) {
        let mut named = [(NsId(0), IndexId(0), 0u64, inf_foundation::CellId(0)); 64];
        let mut count = 0;
        for (spec, served) in self.indexes.iter_with_served() {
            // The plant: the reader ignores its own bit, and parks a copy
            // that has served (OD-A1-4 (c)).
            if served && !cfg!(inf_canary_ddl_fan_parks_served) {
                continue;
            }
            let Some(slot) = ranks.slot(spec.id) else { continue };
            let Some(by) = marker(slot, spec.generation) else { continue };
            if let Some(row) = named.get_mut(count) {
                *row = (spec.ns, spec.id, spec.generation, by);
                count += 1;
            }
        }
        for &(ns, id, generation, by) in &named[..count] {
            if let Some((mut store, issuer)) = self.existing_store_and_issuer(ns) {
                store.idx_mut().read_mark((id, generation), by, issuer);
            }
        }
    }

    /// Step (4)'s marks (ADR-0227 D21 rule 1): `(slot, generation)` for each
    /// copy parked by its own measure or shortage whose bit is clear. A loss's,
    /// an `Over`'s, a sweep's park and a mark's own park mark nothing.
    #[cfg(feature = "doc")]
    pub fn idx_stop_reports<'a>(
        &'a self,
        ranks: &'a crate::IdxSlotRanks,
    ) -> impl Iterator<Item = (usize, u64)> + 'a {
        self.indexes.iter().filter_map(move |spec| {
            let generation = self.idx_stop_mark(spec.ns, spec.id)?;
            ranks.slot(spec.id).map(|slot| (slot, generation))
        })
    }

    /// The generation of the stop mark `(ns, id)`'s copy here stands for
    /// (ADR-0227 D21 rules 1, 2): parked by its own measure or shortage, its
    /// bit clear. `LIST`'s cell and step (4)'s row read it.
    #[cfg(feature = "doc")]
    #[must_use]
    pub fn idx_stop_mark(&self, ns: NsId, id: IndexId) -> Option<u64> {
        use crate::index_maint::{AttachState, ParkedBy, StopCause};
        // The plants: a stop reports no mark; the reporter ignores its bit,
        // and a copy that has served marks the others.
        let served =
            self.indexes.served(id).unwrap_or(true) && !cfg!(inf_canary_ddl_reporter_ignores_bit);
        if cfg!(inf_canary_ddl_stop_reports_nothing) || served {
            return None;
        }
        let own = matches!(
            self.idx_phase(ns, id),
            Some(AttachState::Parked(ParkedBy::Stop(StopCause::OwnMeasure | StopCause::Shortage)))
        );
        own.then(|| self.indexes.get_by_id(id).map(|spec| spec.generation)).flatten()
    }

    /// Whether `(ns, id)`'s copy here is *kept* (ADR-0227 D18): `LIST`'s cell.
    #[cfg(feature = "doc")]
    #[must_use]
    pub fn idx_kept(&self, ns: NsId, id: IndexId) -> Option<bool> {
        self.existing_store(ns).and_then(|s| s.idx.word(id)).map(|(_, _, kept)| kept)
    }

    /// Whether `(ns, id)`'s copy here may report its word (ADR-0216 D7 as
    /// ADR-0227 D21 rule 5 reads it): converged, not vetoed, its window open,
    /// and the log durable through its walk's end. `None` where the store is
    /// not materialized: no copy, no tree, nothing to wait for.
    #[cfg(feature = "doc")]
    pub(crate) fn idx_word_stands(&self, ns: NsId, id: IndexId) -> Option<bool> {
        let (open, walk_end, _) = self.existing_store(ns)?.idx.word(id)?;
        // The plant: the word is reported before the log's sync.
        let synced = cfg!(inf_canary_ddl_word_before_sync) || walk_end <= self.idx_log.durable;
        Some(open && synced)
    }

    /// The walk end `(ns, id)`'s copy waits for its log to reach, where its
    /// word's window is open (ADR-0227 D21 rule 5): a test host compares it
    /// with the durable plane's own watermark.
    #[cfg(feature = "doc")]
    #[must_use]
    pub fn idx_walk_end(&self, ns: NsId, id: IndexId) -> Option<u64> {
        let (open, walk_end, _) = self.existing_store(ns)?.idx.word(id)?;
        open.then_some(walk_end)
    }

    /// Converged copies whose word waits for the log (`idx_words_waiting_log`).
    #[cfg(feature = "doc")]
    pub fn idx_words_waiting_log(&self) -> u64 {
        self.indexes.iter().filter(|spec| self.idx_word_waits_log(spec.ns, spec.id)).count() as u64
    }

    /// Whether `(ns, id)`'s copy here is converged and open, its word
    /// waiting for the log to be durable through its walk's end (ADR-0227
    /// D21 rule 5): `LIST`'s `waiting_log` cell.
    #[cfg(feature = "doc")]
    #[must_use]
    pub fn idx_word_waits_log(&self, ns: NsId, id: IndexId) -> bool {
        let word = self.existing_store(ns).and_then(|store| store.idx.word(id));
        word.is_some_and(|(open, walk_end, _)| open && walk_end > self.idx_log.durable)
    }

    /// The cell's restart of a loss (ADR-0216 D5; ADR-0223 A2 rule 9): the
    /// copy is queued at its generation, its walk waiting for its turn.
    #[cfg(feature = "doc")]
    pub fn idx_restart(&mut self, ns: NsId, id: IndexId) {
        if let Some((mut store, issuer, registry)) = self.store_issuer_registry(ns)
            && store.idx_mut().requeue(id, crate::index_maint::Requeue::Restart, issuer)
        {
            // The cell machine walks again with its copy (ADR-0216 D5).
            let restarted = registry.restart_cell(id);
            debug_assert!(restarted.is_ok(), "an attached index is registered");
        }
    }

    /// The bracket pre-half for one command on `ns` (ADR-0072 D3 rows —
    /// the plane calls this inside the guard, after admission, before
    /// execution). Materializes the store: an indexed namespace's first
    /// write must still run its bracket. The token goes to
    /// [`idx_bracket_commit`](Self::idx_bracket_commit) and nowhere else.
    ///
    /// # Errors
    /// [`IdxMaintRefusal`](crate::IdxMaintRefusal) — the caller answers the
    /// typed refusal and the command never executes (nothing changed).
    #[cfg(feature = "doc")]
    pub fn idx_bracket_begin(
        &mut self,
        ns: NsId,
        keys: &[&[u8]],
        mutation: Option<&crate::PathMutation>,
    ) -> Result<crate::IndexBracket, crate::IdxMaintRefusal> {
        match self.bracket_store_mut(ns) {
            Some(mut store) => store.idx_bracket_begin(keys, mutation),
            None => Ok(crate::IndexBracket::unopened()),
        }
    }

    /// The bracket commit-half (after the mutation applied and, on
    /// durable namespaces, staged), over the keys the begin noted.
    /// Infallible — failures land in the degraded backstop (ADR-0072 D7.2).
    #[cfg(feature = "doc")]
    pub fn idx_bracket_commit(&mut self, ns: NsId, bracket: crate::IndexBracket) {
        match self.existing_store_mut(ns) {
            Some(mut store) => store.idx_bracket_commit(bracket),
            None => {
                let opened = bracket.into_opened();
                debug_assert!(!opened, "a bracket that set a mark keeps its store");
            }
        }
    }

    /// The store a bracket on `ns` runs on, materialized; `None` for a
    /// named namespace this cell does not hold.
    #[cfg(feature = "doc")]
    fn bracket_store_mut(&mut self, ns: NsId) -> Option<StoreMut<'_>> {
        if ns.0 < FIRST_NAMED_NS_ID {
            Some(self.db_mut(ns.0 as usize))
        } else {
            self.ns_store_mut(ns)
        }
    }

    /// Inserts a pair in `(ns, id)`'s tree: tests and benches grow one with
    /// no document corpus. `None` until the store materializes or when
    /// undeclared.
    #[cfg(all(feature = "doc", any(test, feature = "test-support")))]
    pub fn idx_tree_insert(
        &mut self,
        ns: NsId,
        id: IndexId,
        key: &[u8],
        at: crate::ordered::PkRef,
    ) -> Option<Result<bool, crate::ordered::OrderedMapError>> {
        self.existing_store_mut(ns)?.into_idx_mut().tree_mut(id).map(|tree| tree.insert(key, at))
    }

    /// A `$key` point's read of the record at `key` in `ns` (ADR-0237 D8.2):
    /// no index and no gate, so it is never refused; no store of `ns` here
    /// reads absent. `now` is the read's one clock: the record is expired by
    /// it, and an expired one is reaped by the store's expiry path after
    /// `read` returns, so the reader alone judges it.
    #[cfg(feature = "doc")]
    pub fn with_point<R>(
        &mut self,
        ns: NsId,
        key: &[u8],
        now: Nanos,
        read: impl FnOnce(crate::PointRead<'_>) -> R,
    ) -> R {
        let (out, reap) = match self.existing_store(ns) {
            None => (read(crate::PointRead::Absent), None),
            Some(store) => {
                let arena: &inf_alloc::Arena = &store.arena;
                let index: &crate::index::Index = &store.index;
                let parts = (arena, index, &store.docs);
                let (point, reap) =
                    crate::index_read::point_read(parts, store.cfg.hasher, key, now);
                (read(point), reap)
            }
        };
        if let Some(addr) = reap
            && let Some(mut store) = self.existing_store_mut(ns)
        {
            store.reap_expired_listed(vec![addr], now);
        }
        out
    }

    /// A `.SCAN` leg's read of `ns`'s record table on this cell (ADR-0141
    /// D5): no index and no gate. `read` walks the table through the view;
    /// `None`: no store of `ns` is here, so the cell's table is empty. `now`
    /// is the read's one clock: an expired record the walk meets is passed
    /// as absent, and the first `IDX_READ_REAPS_MAX` of them are reaped by
    /// the store's expiry path after `read` returns (ADR-0241 D7).
    #[cfg(feature = "doc")]
    pub fn with_scan<R>(
        &mut self,
        ns: NsId,
        now: Nanos,
        read: impl FnOnce(&mut crate::ScanView<'_>) -> R,
    ) -> Option<R> {
        let (out, reaps) = {
            let store = self.existing_store(ns)?;
            let arena: &inf_alloc::Arena = &store.arena;
            let index: &crate::index::Index = &store.index;
            let mut view = crate::ScanView::new((arena, index, &store.docs), store.cfg.hasher, now);
            let out = read(&mut view);
            (out, view.into_reaps())
        };
        if !reaps.is_empty()
            && let Some(mut store) = self.existing_store_mut(ns)
        {
            store.reap_expired_listed(reaps, now);
        }
        Some(out)
    }

    /// The one gate a read of an index passes (ADR-0215 D5; ADR-0142 D4):
    /// the binding against the catalog, then the index's state on this cell,
    /// before any entry is read. `read` runs on the serving tree; what it
    /// finds is applied here after it returns, whatever it answered: an
    /// entry with no member takes the lost path for this index on this cell
    /// (closed, its rebuild asked for) and refuses by the window's state; an
    /// alias walk past a limit counts, may log, and refuses with nothing
    /// closed. An expired record the read met is reaped by the store's
    /// expiry path, whatever the closure answered. `Ok(None)`: this cell
    /// holds no store of `ns` or no copy of the index, so no entry: the
    /// leg's range is empty here. `now` is the caller's injected clock, the
    /// read's one: a member is expired by it, and the log line's interval
    /// is measured on it.
    ///
    /// # Errors
    /// [`IndexReadRefusal`], each a refusal of the statement.
    #[cfg(feature = "doc")]
    pub fn with_index<R>(
        &mut self,
        ns: NsId,
        binding: crate::IndexBinding,
        now: Nanos,
        read: impl FnOnce(&mut crate::IndexView<'_>) -> R,
    ) -> Result<Option<R>, crate::IndexReadRefusal> {
        use crate::IndexReadRefusal as Refused;
        use crate::index_read::Finding;
        self.indexes
            .validate_binding(ns, binding.id, binding.generation)
            .map(|_| ())
            // The plant: a leg reads a copy whose walk has not ended.
            .or_else(|e| if cfg!(inf_canary_ql_serves_unready) { Ok(()) } else { Err(e) })
            .map_err(Refused::Binding)?;
        let (out, (finding, reaps)) = {
            let Some(store) = self.existing_store(ns) else { return Ok(None) };
            let parts = match store.idx.read_gate(binding.id) {
                None => return Ok(None),
                Some(Err(refusal)) => return Err(Refused::Window(refusal)),
                Some(Ok(parts)) => parts,
            };
            let mut view = crate::IndexView::new(
                (parts.tree, parts.key_type, parts.program),
                &store.arena,
                &store.index,
                &store.docs,
                (store.cfg.hasher, store.cfg.doc_max_path_matches),
                now,
            );
            let out = read(&mut view);
            (out, view.into_found())
        };
        if !reaps.is_empty()
            && let Some(mut store) = self.existing_store_mut(ns)
        {
            store.reap_expired_listed(reaps, now);
        }
        match finding {
            None => Ok(Some(out)),
            Some(Finding::Stale) => Err(self.idx_read_stale(ns, binding.id)),
            // The plant: a walk past a limit takes the lost path.
            Some(Finding::Over(_)) if cfg!(inf_canary_page_alias_over_rebuilds) => {
                Err(self.idx_read_stale(ns, binding.id))
            }
            Some(Finding::Over(limit)) => {
                let log = self.existing_store_mut(ns).is_some_and(|mut store| {
                    store.idx_mut().read_found_over(binding.id, limit, now.0 / 1_000_000)
                });
                Err(Refused::AliasOver { limit, log })
            }
        }
    }

    /// A read's stale entry (ADR-0215 D5): ADR-0139 A1.1's lost path for
    /// `id` on this cell, its request settled by the replica as a lost
    /// bracket's is at the guard's exit, and the window's reply after it.
    #[cfg(feature = "doc")]
    fn idx_read_stale(&mut self, ns: NsId, id: IndexId) -> crate::IndexReadRefusal {
        let walking = crate::IdxMaintRefusal::RebuildWindowWalking;
        let Keyspace { stores, holds, indexes, .. } = self;
        let Some(mut store) = stores.lend(holds, super::lent_of(ns)) else {
            debug_assert!(false, "a read's store is materialized");
            return crate::IndexReadRefusal::Window(walking);
        };
        store.idx_mut().read_found_stale(id);
        store.idx_mut().settle_rebuild_requests(|id| indexes.replica(id));
        let refusal = store.idx_mut().read_refusal(id);
        debug_assert!(refusal.is_some(), "a stale read closes its index");
        crate::IndexReadRefusal::Window(refusal.unwrap_or(walking))
    }

    /// This cell's tree for `(ns, id)` in any state, for tests, benches and
    /// the simulator; a read serves through [`with_index`](Self::with_index)
    /// alone, which checks the binding and the cell's state first (ADR-0215
    /// D5). `None` until the store materializes or when undeclared.
    #[cfg(any(test, feature = "test-support"))]
    pub fn idx_tree(&self, ns: NsId, id: IndexId) -> Option<&crate::index_registry::IndexTree> {
        self.tree_of(ns, id)
    }

    /// The memory of `(ns, id)`'s tree here, in any state (`LIST`'s cells).
    pub fn idx_tree_memory(&self, ns: NsId, id: IndexId) -> Option<crate::OrderedMapMemory> {
        self.tree_of(ns, id).map(crate::index_registry::IndexTree::memory)
    }

    /// `(ns, id)`'s tree for what reads it whatever its state: the
    /// sidecar's cut and its count, never a statement.
    pub(crate) fn tree_of(
        &self,
        ns: NsId,
        id: IndexId,
    ) -> Option<&crate::index_registry::IndexTree> {
        #[cfg(feature = "doc")]
        {
            self.existing_store(ns).and_then(|s| s.idx.tree(id))
        }
        #[cfg(not(feature = "doc"))]
        {
            let _ = (ns, id);
            None
        }
    }

    /// The cell-local serving veto (ADR-0072 D7.2), for tests and the
    /// simulator: `Some(true)` while parked or vetoed. A read is gated by
    /// [`with_index`](Self::with_index), which reads the state itself.
    #[cfg(any(test, feature = "test-support"))]
    pub fn idx_degraded(&self, ns: NsId, id: IndexId) -> Option<bool> {
        // The plant: the gate does not read the veto, so a parked or vetoed
        // tree is served.
        #[cfg(feature = "doc")]
        {
            let vetoed = self.existing_store(ns).and_then(|s| s.idx.is_vetoed(id));
            vetoed.map(|vetoed| vetoed && !cfg!(inf_canary_ddl_serve_ignores_veto))
        }
        #[cfg(not(feature = "doc"))]
        {
            let _ = (ns, id);
            None
        }
    }

    /// Per-index maintenance counters (S10's `INF.IDX LIST` renders
    /// these; tests assert them).
    pub fn idx_counters(&self, ns: NsId, id: IndexId) -> Option<crate::index_maint::IdxCounters> {
        #[cfg(feature = "doc")]
        {
            self.existing_store(ns).and_then(|s| s.idx.counters(id))
        }
        #[cfg(not(feature = "doc"))]
        {
            let _ = (ns, id);
            None
        }
    }

    /// Node-fold of the maintenance counters (the INFO stats lines).
    pub fn idx_counters_total(&self) -> crate::index_maint::IdxCounters {
        let mut total = crate::index_maint::IdxCounters::default();
        for store in self.all_stores() {
            total.absorb(&store.idx.counters_fold());
        }
        total
    }

    /// Tests: no holder's removal on any store stopped on its meter
    /// (`idx_meter_removal_degraded` 0), as no stored state outgrows its
    /// holders outside a lowered start (ADR-0223 D15, I-M). Each index
    /// carrier of the crash matrix reads it at its end.
    #[cfg(any(test, feature = "test-support"))]
    #[track_caller]
    pub fn assert_no_removal_degraded(&self) {
        let degraded = self.idx_counters_total().meter_removal_degraded;
        assert_eq!(
            degraded, 0,
            "removal-degraded:{degraded}: a holder's removal stopped on its meter"
        );
    }

    /// Tests and benches: this cell's copy of `(ns, id)` converges at once,
    /// its walk skipped (a fixture that writes before any tick).
    #[cfg(all(feature = "doc", any(test, feature = "test-support")))]
    pub fn idx_set_converged(&mut self, ns: NsId, id: IndexId) {
        if let Some(mut store) = self.existing_store_mut(ns) {
            store.idx_mut().set_converged(id);
        }
    }

    // ---- checkpoint sidecar (M4.5-S06, ADR-0250) ----

    /// Sidecar-eligible indexes on `ns` (ADR-0250 D1: converged and
    /// non-degraded). Rows: `(id, generation, fixed8, entries)` — the
    /// checkpoint driver captures its emission plan from these.
    #[must_use]
    pub fn idx_sidecar_candidates(&self, ns: NsId) -> Vec<(IndexId, u64, bool, u64)> {
        #[cfg(feature = "doc")]
        {
            self.existing_store(ns).map(|s| s.idx.sidecar_candidates()).unwrap_or_default()
        }
        #[cfg(not(feature = "doc"))]
        {
            let _ = ns;
            Vec::new()
        }
    }

    /// Whether `(ns, id, generation)` is still sidecar-eligible — the
    /// driver re-checks between slices and abandons the stream (no
    /// FINAL) on any change (ADR-0250 D1).
    #[must_use]
    pub fn idx_sidecar_eligible(&self, ns: NsId, id: IndexId, generation: u64) -> bool {
        #[cfg(feature = "doc")]
        {
            self.existing_store(ns).is_some_and(|s| s.idx.sidecar_eligible(id, generation))
        }
        #[cfg(not(feature = "doc"))]
        {
            let _ = (ns, id, generation);
            false
        }
    }

    /// Emits up to `max_entries` pairs of `(ns, id)`'s tree from
    /// `cursor` in ascending order (the re-seek cursor is the walk's
    /// resume state — never pinned across slices). Returns the emitted
    /// count; fewer than `max_entries` means the tree is exhausted.
    pub fn idx_sidecar_emit(
        &self,
        ns: NsId,
        id: IndexId,
        cursor: &mut crate::ordered::OrderedCursor,
        max_entries: u32,
        mut emit: impl FnMut(&[u8], u64),
    ) -> u32 {
        let Some(tree) = self.tree_of(ns, id) else { return 0 };
        let mut emitted = 0u32;
        while emitted < max_entries {
            let Some((key, entry_ref)) = tree.cursor_next(cursor) else { break };
            emit(key, entry_ref.to_raw());
            emitted += 1;
        }
        emitted
    }

    /// Whether any declaration targets a durable namespace — the `.ick`
    /// v2 selection predicate's index half (ADR-0073 D2 as refined by
    /// ADR-0250 D7: registration, not convergence, drives the version).
    #[must_use]
    pub fn idx_declared_on_durable(&self) -> bool {
        self.indexes
            .iter()
            .any(|spec| self.named.get_by_id(spec.ns).is_some_and(|ns| ns.mode == NsMode::Durable))
    }

    /// Mutable tree access for the sidecar loader, materializing the
    /// owning store (an index on an unwritten namespace still loads its
    /// empty-FINAL sidecar — the backfill-tick materialization
    /// precedent).
    #[cfg(feature = "doc")]
    pub(crate) fn idx_sidecar_tree_mut(
        &mut self,
        ns: NsId,
        id: IndexId,
    ) -> Option<&mut crate::index_trim::MarkedTree> {
        let store = if ns.0 < FIRST_NAMED_NS_ID {
            self.db_mut(ns.0 as usize)
        } else {
            self.ns_store_mut(ns)?
        };
        store.into_idx_mut().load_tree(id)
    }

    /// The loader's body-class discard: empty the tree, touch nothing
    /// else (ADR-0250 D6).
    #[cfg(feature = "doc")]
    pub(crate) fn idx_sidecar_reset(&mut self, ns: NsId, id: IndexId) {
        if let Some((mut store, issuer)) = self.existing_store_and_issuer(ns) {
            store.idx_mut().reset_tree_contents(id, issuer);
        }
    }

    /// The loader's commit gate (ADR-0250 D6): a tree the tail vetoed is
    /// queued again, empty. Answers the veto's cause, if it had one.
    #[cfg(feature = "doc")]
    pub(crate) fn idx_sidecar_discharge_veto(
        &mut self,
        ns: NsId,
        id: IndexId,
    ) -> Option<crate::index_maint::StopCause> {
        self.existing_store_and_issuer(ns)
            .and_then(|(mut store, issuer)| store.idx_mut().discharge(id, issuer))
    }

    /// Every loaded tree of `ns` vetoed with `cause` (ADR-0227 D19).
    #[cfg(feature = "doc")]
    pub(crate) fn idx_discard_loaded(&mut self, ns: NsId, cause: crate::index_maint::StopCause) {
        if let Some(mut store) = self.existing_store_mut(ns) {
            store.idx_mut().discard_loaded(cause);
        }
    }

    /// The phase of the stores no record has made yet (ADR-0250 D6).
    #[cfg(feature = "doc")]
    pub(crate) fn idx_set_unmet_replay(&mut self, phase: crate::index_maint::IndexReplay) {
        self.trees.unmet_replay().set(phase);
    }

    /// The cell's filter of the refs that died in this boot (ADR-0250 D9).
    #[cfg(feature = "doc")]
    pub(crate) fn idx_noted_refs(&self) -> &std::cell::RefCell<crate::index_reconcile::NotedRefs> {
        self.trees.noted()
    }

    #[cfg(feature = "doc")]
    pub(crate) fn idx_set_taken_bytes(&self, bytes: u64) {
        self.trees.taken_bytes().set(bytes);
    }

    /// The memory the boot's reconciliation holds: its filter and the table
    /// of the store it walks (ADR-0250 D9). 0 outside a boot.
    #[cfg(feature = "doc")]
    pub(crate) fn idx_boot_scratch_bytes(&self) -> u64 {
        self.trees.noted().borrow().held_bytes() + self.trees.taken_bytes().get()
    }

    /// `finish_load`: a complete stream's tree holds the tail (ADR-0223 D19).
    #[cfg(feature = "doc")]
    pub(crate) fn idx_mark_loaded(&mut self, ns: NsId, id: IndexId) {
        if let Some(mut store) = self.existing_store_mut(ns) {
            store.idx_mut().mark_loaded(id);
        }
    }

    /// `commit_ready`: a loaded tree the tail kept converges.
    #[cfg(feature = "doc")]
    pub(crate) fn idx_commit_loaded(
        &mut self,
        ns: NsId,
        id: IndexId,
        reconciled: &crate::index_reconcile::Reconciled,
    ) {
        if let Some(mut store) = self.existing_store_mut(ns) {
            store.idx_mut().commit_loaded(id, reconciled);
        }
    }

    /// This boot's sidecar fold (`INFO stats` renders `idx_sidecar_*`).
    #[must_use]
    pub fn idx_sidecar_info(&self) -> crate::index_sidecar::SidecarBootInfo {
        self.sidecar_info
    }

    /// Written once by the loader's commit (ADR-0250 D6).
    #[cfg(feature = "doc")]
    pub(crate) fn note_sidecar_totals(&mut self, info: crate::index_sidecar::SidecarBootInfo) {
        self.sidecar_info = info;
    }

    /// The phase of `ns`'s indexes in a boot (ADR-0250 D6).
    #[cfg(feature = "doc")]
    pub(crate) fn idx_set_replay(&mut self, ns: NsId, phase: crate::index_maint::IndexReplay) {
        if let Some(mut store) = self.existing_store_mut(ns) {
            store.idx_mut().set_replay(phase);
        }
    }

    /// Tests: where the boot stands for `ns`.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn idx_replay_for_tests(&self, ns: NsId) -> crate::index_maint::IndexReplay {
        self.ns_store(ns)
            .map_or_else(|| self.trees.unmet_replay().get(), |store| store.idx.replay_for_tests())
    }

    /// Tests: the memory the boot's reconciliation holds.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn idx_boot_scratch_for_tests(&self) -> u64 {
        self.idx_boot_scratch_bytes()
    }

    /// Tests: whether the boot's filter of dead refs is held.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn idx_notes_held_for_tests(&self) -> bool {
        !matches!(*self.idx_noted_refs().borrow(), crate::index_reconcile::NotedRefs::None)
    }

    /// Tests: a replay over trees a test converged itself.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn idx_set_replay_for_tests(&mut self, ns: NsId, phase: crate::index_maint::IndexReplay) {
        self.idx_set_replay(ns, phase);
    }
}

#[cfg(all(test, feature = "doc"))]
mod tests {
    use super::*;
    use crate::index_key::IndexKeyType;
    use crate::ordered::{OrderedCursor, PkRef};

    const DB: NsId = NsId(0);
    const CACHE: NsId = NsId(16);
    const ID: IndexId = IndexId(1);

    /// The tree's own mutations, 300 of them from `first` up.
    fn fill(ks: &mut Keyspace, ns: NsId, first: u64) {
        let tree = ks.idx_sidecar_tree_mut(ns, ID).expect("an installed index");
        for v in first..first + 300 {
            assert_eq!(tree.insert(&v.to_be_bytes(), PkRef::from_key_hash(v)), Ok(true));
        }
    }

    fn next(ks: &Keyspace, ns: NsId, cursor: &mut OrderedCursor) -> Option<u64> {
        let mut got = None;
        ks.idx_sidecar_emit(ns, ID, cursor, 1, |key, _| {
            got = Some(u64::from_be_bytes(key.try_into().expect("eight bytes")));
        });
        got
    }

    fn declare(ks: &mut Keyspace, ns: NsId, id: IndexId) {
        ks.idx_create(IndexSpec {
            id,
            generation: 1,
            ns,
            name: format!("by-{}", id.0).into_bytes(),
            program: inf_doc::path::compile(b"$.n").expect("a path").as_bytes().to_vec(),
            key_type: IndexKeyType::I64,
            state: IndexState::Declared,
        })
        .expect("declare");
        for state in [IndexState::Backfilling, IndexState::Ready] {
            ks.indexes.set_catalog_state(id, state).expect("an admitted edge");
        }
    }

    /// A `DROP`'s validate leg reserves the slot its apply moves the tree
    /// into (ADR-0216 D9): with every slot holding a retired tree it refuses
    /// `ReclaimFull` and changes nothing, so no swap is sent that the apply
    /// could not finish. Planted, the leg passes and the apply meets the
    /// full queue after the catalog's swap
    /// (`inf_canary_ddl_drop_ignores_full_queue`).
    #[test]
    fn a_drop_finds_the_reclaim_queue_full_in_its_validate_leg() {
        let mut ks = Keyspace::new(
            crate::StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        declare(&mut ks, DB, ID);
        let mut issuer = crate::instance::InstanceIssuer::new();
        while ks.idx_reclaim.has_room() {
            let tree = crate::index_registry::IndexTree::new(IndexKeyType::I64, issuer.mint());
            assert!(ks.idx_reclaim.push(tree), "VACUOUS: a slot takes a tree");
        }
        let pair = IndexPair { id: ID, generation: 1 };
        let refused = ks.idx_drop_validate(pair).map(|_| ());
        assert_eq!(refused, Err(IndexError::ReclaimFull), "a full queue refuses the validate leg");
        assert!(ks.indexes.get_by_id(ID).is_some(), "the refused leg changed nothing");
    }

    fn ns_spec(id: u32, name: &[u8], mode: NsMode) -> NsSpec {
        NsSpec {
            id: NsId(id),
            name: name.to_vec(),
            mode,
            fsync: (mode == NsMode::Durable).then_some(inf_log::FsyncClass::Always),
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: None,
        }
    }

    type Site = fn(&mut Keyspace, NsId);

    /// The sites that put an empty tree in an index's place, each with whether
    /// it touches every namespace: FLUSHDB and FLUSHALL replace the record
    /// table of any namespace too; the others touch the index `ID` in `DB`.
    const SITES: [(&str, bool, Site); 6] = [
        ("FLUSHDB", true, |ks, ns| ks.flush_ns(ns, Nanos(0))),
        ("FLUSHALL", true, |ks, _| ks.flush_all(Nanos(0))),
        ("a rebuild", false, |ks, _| {
            let generation = ks.idx_registry().get_by_id(ID).expect("declared").generation;
            ks.idx_rebuild(ID, generation + 1).expect("ready");
            ks.indexes.set_catalog_state(ID, IndexState::Ready).expect("backfilling");
        }),
        ("a sidecar's discard", false, |ks, ns| ks.idx_sidecar_reset(ns, ID)),
        ("a boot veto's discharge", false, |ks, ns| {
            ks.existing_store_mut(ns).expect("a store").idx_mut().veto_all_for_test();
            assert!(ks.idx_sidecar_discharge_veto(ns, ID).is_some(), "the veto was set");
        }),
        ("a catalog seed", false, |ks, _| {
            let census = CapCensus::new(inf_foundation::CellId(0)).0;
            // The export carries no index section: the registry's own
            // records are the catalog's here, as the writer's book would be.
            let entries = ks.idx_registry().iter().cloned().collect();
            let index = crate::IndexCatalog { next_id: 8, next_generation: 1_000, entries };
            let catalog = ks.export_catalog(FIRST_NAMED_NS_ID + 8).with_index(index);
            ks.seed_catalog(&catalog, &census).expect("its own catalog");
        }),
    ];

    /// A cursor held across each site that puts an empty tree in an index's
    /// place re-seeks in the new one (ADR-0213 D3), each time the site runs,
    /// in a numbered database and in a named store.
    #[test]
    fn a_hint_is_void_across_each_site_that_empties_a_tree() {
        let census = CapCensus::new(inf_foundation::CellId(0)).0;
        for (site, _, empty) in SITES {
            for ns in [DB, CACHE] {
                let mut ks = Keyspace::new(
                    StoreConfig::default(),
                    &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
                );
                ks.ns_create(ns_spec(16, b"cache", NsMode::Memory), &census).expect("create");
                declare(&mut ks, ns, ID);
                for round in 0..3 {
                    fill(&mut ks, ns, 0);
                    let mut cursor = OrderedCursor::from_start();
                    assert_eq!([0, 1].map(|_| next(&ks, ns, &mut cursor)), [Some(0), Some(1)]);
                    empty(&mut ks, ns);
                    let held = ks.idx_tree(ns, ID).map_or(0, |tree| tree.len());
                    assert_eq!(held, 0, "{site}");
                    fill(&mut ks, ns, 1_000);
                    let got = next(&ks, ns, &mut cursor);
                    let first = Some(1_000);
                    assert_eq!(got, first, "{site}, {ns:?}, {round}: the first past the resume");
                    empty(&mut ks, ns);
                }
            }
        }
    }

    /// No two instances of a cell share a stamp, and none comes back
    /// (ADR-0213 D1): the trees' and the record tables', of numbered
    /// databases, named stores and a tiered table, after each site.
    #[test]
    fn no_two_instances_of_a_cell_share_a_stamp() {
        let census = CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let tier = Some(crate::ns::TierSpec::for_budget(64 << 20));
        for spec in [
            ns_spec(16, b"cache", NsMode::Memory),
            ns_spec(17, b"ledger", NsMode::Durable),
            NsSpec { tier, ..ns_spec(18, b"archive", NsMode::Durable) },
        ] {
            ks.ns_create(spec, &census).expect("create");
        }
        for (ns, id) in [(0, 1), (0, 2), (3, 3), (16, 4), (16, 5), (17, 6)] {
            declare(&mut ks, NsId(ns), IndexId(id));
            assert!(ks.idx_sidecar_tree_mut(NsId(ns), IndexId(id)).is_some(), "attached");
        }
        let instances = |ks: &Keyspace| {
            let mut held = Vec::new();
            for store in ks.all_stores() {
                held.push(store.index.instance());
                held.extend(store.idx.trees().map(|(_, tree)| tree.instance()));
            }
            held.extend(ks.tiered_store(NsId(18)).map(|table| table.instance()));
            held
        };
        let first = instances(&ks);
        assert_eq!(first.len(), 4 + 6 + 1, "VACUOUS: a store or a tree is not read");
        let (mut seen, mut held) = (first.clone(), first);
        for (at, instance) in held.iter().enumerate() {
            assert!(!held[..at].contains(instance), "two instances share {instance:?}");
        }
        for (site, every_ns, empty) in SITES {
            for ns in [NsId(0), NsId(16), NsId(17)] {
                if ns != DB && !every_ns {
                    continue;
                }
                empty(&mut ks, ns);
                let now = instances(&ks);
                assert_ne!(now, held, "VACUOUS: {site} of {ns:?} made no instance");
                for (at, instance) in now.iter().enumerate() {
                    let what = format!("{site} of {ns:?}: {instance:?}");
                    assert!(!now[..at].contains(instance), "{what} is two instances'");
                    if !held.contains(instance) {
                        assert!(!seen.contains(instance), "{what} came back");
                        seen.push(*instance);
                    }
                }
                held = now;
            }
        }
    }
}
