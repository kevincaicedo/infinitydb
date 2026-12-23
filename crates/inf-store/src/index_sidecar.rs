//! Sidecar boot loader (M4.5-S06, ADR-0250 D6): consumes validated tag
//! 0x06 sections during checkpoint load, appends pairs into the attach
//! trees through the ascending fast path, and resolves the per-index
//! rebuild-vs-load decision. Every failure past the file's framing is
//! **body-class**: it discards one projection and rebuilds it through
//! the S05 machine — a sidecar can never refuse a boot (L2).
//!
//! The state machine per `(ns, index id)`: `Accepting` (sections must
//! arrive contiguous, canonical, generation/encoding/scheme-exact) →
//! `Loaded` (a FINAL section closed the stream with a matching total)
//! or `Discarded { reason }` (first violation wins; later sections for
//! the pair are ignored). At checkpoint end, `Accepting` means the
//! writer abandoned the stream mid-emission or an unattributed damaged
//! section swallowed part of it — either way `Incomplete`, discarded
//! (the ADR-0250 D4 resolution of unattributable damage). At end of
//! replay a `Loaded` tree commits `Ready` only if its cell-local veto
//! is still clear: a trip in the replayed tail commits as `Rebuilt {
//! Degraded }` (ADR-0250 D6) — the veto is never laundered by a reboot.
//!
//! Ordering across sections needs no bookkeeping: the tree starts
//! empty at boot and replay maintenance is unarmed until
//! [`SidecarLoader::finish_load`], so the tree maximum *is* the last
//! loaded pair — [`IndexTree::append`]'s own refusal enforces the
//! cross-section canon.

#[cfg(feature = "doc")]
use inf_foundation::time::Nanos;
#[cfg(feature = "doc")]
use inf_log::IckIdxSidecarSection;
use inf_log::NsId;

#[cfg(feature = "doc")]
use crate::index_key::INDEX_KEY_ENCODING_VERSION;
#[cfg(feature = "doc")]
use crate::index_maint::{IDX_MAINT_RULES, IndexReplay, StopCause};
#[cfg(feature = "doc")]
use crate::index_reconcile::{
    NotedRefs, ReconcileBounds, ReconcileStep, ReconcileWalk, Reconciled,
};
use crate::index_registry::{IndexId, SidecarBootDecision};
#[cfg(feature = "doc")]
use crate::index_registry::{IndexState, SidecarRebuildReason};
#[cfg(feature = "doc")]
use crate::keyspace::Keyspace;
#[cfg(feature = "doc")]
use crate::ordered::AppendError;
#[cfg(feature = "doc")]
use crate::wall::WallAnchor;

/// Cell-scope INFO fold of this boot's decisions (ADR-0250 D6;
/// rendered as `idx_sidecar_*` — cumulative per boot like the S04/S05
/// `idx_*` lines).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SidecarBootInfo {
    /// Indexes whose sidecar loaded whole.
    pub loaded: u32,
    /// Indexes rebuilding from scratch (reasons on the per-index rows).
    pub rebuilt: u32,
    /// Well-framed 0x06 sections whose body failed CRC or canon —
    /// counted here because they are attributable to no index (L10).
    pub damaged_sections: u64,
    /// Pairs appended across every loaded index.
    pub entries_loaded: u64,
    /// Refs whose rows the reconciliation took (ADR-0250 D9).
    pub reconcile_refs: u64,
    /// Rows it took less the rows it put back.
    pub rows_removed: u64,
    /// Rows it put back, of documents that stand.
    pub rows_put_back: u64,
}

/// One per-index outcome row — the caller logs these (the decision
/// itself is also recorded on the registry entry for `INF.IDX LIST`).
#[derive(Clone, Debug)]
pub struct SidecarBootRow {
    pub ns: NsId,
    pub id: IndexId,
    /// The ADR-0216 D8 hint: `true` + a rebuild decision is the loud
    /// case — the index was serving before the crash and now is not.
    pub was_ready: bool,
    pub decision: SidecarBootDecision,
}

#[cfg(feature = "doc")]
enum LoadState {
    Accepting { loaded: u64 },
    Loaded { total: u64 },
    Discarded { reason: SidecarRebuildReason },
}

#[cfg(feature = "doc")]
struct LoadRec {
    ns: NsId,
    id: IndexId,
    state: LoadState,
}

/// The per-boot loader — owned by the recovery driver, one per cell.
#[cfg(feature = "doc")]
pub struct SidecarLoader {
    records: Vec<LoadRec>,
    damaged_sections: u64,
    /// Namespaces in their tail from `finish_load` to the commit.
    armed: Vec<NsId>,
    finished: bool,
    /// The walk under way.
    walk: Option<ReconcileWalk>,
    /// Tests: bounds other than the shipped ones.
    bounds: Option<ReconcileBounds>,
    /// The clock replay judges deadlines by, and its wall time.
    now: Nanos,
    anchor: WallAnchor,
}

#[cfg(feature = "doc")]
impl SidecarLoader {
    /// The loader of one boot, opened before its first image: from here a
    /// document that dies has its ref noted (ADR-0250 D6), so no boot loads
    /// a sidecar whose deaths nobody noted. `now` and `anchor` are replay's:
    /// the clock it judges each deadline by.
    #[must_use]
    pub fn open(ks: &mut Keyspace, now: Nanos, anchor: WallAnchor) -> SidecarLoader {
        let stores: Vec<NsId> = ks.idx_registry().iter().map(|spec| spec.ns).collect();
        for ns in stores {
            ks.idx_set_replay(ns, IndexReplay::Images);
        }
        ks.idx_set_unmet_replay(IndexReplay::Images);
        SidecarLoader {
            records: Vec::new(),
            damaged_sections: 0,
            armed: Vec::new(),
            finished: false,
            walk: None,
            bounds: None,
            now,
            anchor,
        }
    }

    /// Tests: the walk's bounds, and a filter of `2^bits` bits, so that refs
    /// nobody noted are taken too; `None`, one whose memory was refused.
    #[cfg(any(test, feature = "test-support"))]
    pub fn reconcile_for_tests(
        &mut self,
        ks: &Keyspace,
        bounds: ReconcileBounds,
        bits: Option<u32>,
    ) {
        self.bounds = Some(bounds);
        *ks.idx_noted_refs().borrow_mut() = bits.map_or(NotedRefs::Lost, NotedRefs::with_bits);
    }

    /// Consumes one validated section. Infallible by design: every
    /// verdict is a state-machine transition, never a boot error.
    pub fn apply_section(&mut self, ks: &mut Keyspace, section: &IckIdxSidecarSection<'_>) {
        assert!(!self.finished, "sections after the checkpoint footer");
        let (ns, id) = (NsId(section.ns), IndexId(section.index_id));
        let at = match self.records.iter().position(|r| r.ns == ns && r.id == id) {
            Some(at) => at,
            None => {
                self.records.push(LoadRec { ns, id, state: LoadState::Accepting { loaded: 0 } });
                self.records.len() - 1
            }
        };
        match self.records[at].state {
            // First violation wins; later sections for the pair are
            // ignored (the tree is already reset).
            LoadState::Discarded { .. } => {}
            // A writer never emits past FINAL — writer bug or damage.
            LoadState::Loaded { .. } => {
                self.discard(ks, at, SidecarRebuildReason::AfterFinal);
            }
            LoadState::Accepting { loaded } => {
                if let Some(reason) = self.section_reason(ks, section, loaded) {
                    self.discard(ks, at, reason);
                    return;
                }
                match Self::append_entries(ks, ns, id, section) {
                    Err(reason) => self.discard(ks, at, reason),
                    Ok(appended) => {
                        let loaded = loaded + appended;
                        if !section.final_section {
                            self.records[at].state = LoadState::Accepting { loaded };
                            return;
                        }
                        if section.total_entries != loaded {
                            self.discard(ks, at, SidecarRebuildReason::TotalMismatch);
                            return;
                        }
                        // Pair assertion against the writer's count:
                        // the tree began empty and every append landed.
                        debug_assert_eq!(
                            ks.tree_of(ns, id).map(|t| t.len()),
                            Some(loaded),
                            "a loaded stream's cardinality equals its tree's"
                        );
                        self.records[at].state = LoadState::Loaded { total: loaded };
                    }
                }
            }
        }
    }

    /// Binding checks against the seeded registry (ADR-0073 D5, ADR-0250
    /// D6) plus the contiguity canon. `None` = the section may load.
    fn section_reason(
        &self,
        ks: &Keyspace,
        section: &IckIdxSidecarSection<'_>,
        loaded: u64,
    ) -> Option<SidecarRebuildReason> {
        let id = IndexId(section.index_id);
        let Some(spec) = ks.idx_registry().get_by_id(id).filter(|s| s.ns.0 == section.ns) else {
            return Some(SidecarRebuildReason::StaleDeclaration);
        };
        if spec.generation != section.generation {
            return Some(SidecarRebuildReason::GenerationMismatch);
        }
        if section.key_encoding_version != INDEX_KEY_ENCODING_VERSION {
            return Some(SidecarRebuildReason::EncodingVersion);
        }
        if spec.key_type.fixed8() != section.fixed8 {
            return Some(SidecarRebuildReason::SchemeMismatch);
        }
        if section.maint_rules != IDX_MAINT_RULES && !cfg!(inf_canary_sidecar_rules_ignored) {
            return Some(SidecarRebuildReason::MaintenanceRules);
        }
        if self.clock_behind(ks, section.cut_unix_ms) && !cfg!(inf_canary_sidecar_clock_ignored) {
            return Some(SidecarRebuildReason::ClockBehind);
        }
        if section.entries_before != loaded {
            return Some(SidecarRebuildReason::NonContiguous);
        }
        None
    }

    /// Whether a document reaped before the section was sealed can stand
    /// again in this boot (ADR-0250 D10). The clock is replay's, which is
    /// the one that brings it back: the running one is past it, and would
    /// load a section whose dead replay still holds.
    fn clock_behind(&self, ks: &Keyspace, cut_unix_ms: Option<u64>) -> bool {
        #[cfg(not(inf_canary_sidecar_clock_running))]
        let (judged_by, _) = (self.now, ks);
        #[cfg(inf_canary_sidecar_clock_running)]
        let judged_by = self.now.max(ks.expiry_ran_at);
        cut_unix_ms.is_none_or(|cut| cut > self.anchor.unix_from_internal(judged_by))
    }

    /// Appends a section's pairs through the ascending fast path. The
    /// tree's own refusal enforces the cross-section canon (module
    /// docs); capacity refusals are body-class like everything else.
    fn append_entries(
        ks: &mut Keyspace,
        ns: NsId,
        id: IndexId,
        section: &IckIdxSidecarSection<'_>,
    ) -> Result<u64, SidecarRebuildReason> {
        let Some(tree) = ks.idx_sidecar_tree_mut(ns, id) else {
            debug_assert!(false, "a registered index materializes an attach tree");
            return Err(SidecarRebuildReason::GenerationMismatch);
        };
        let mut appended = 0u64;
        for (key, entry_ref) in section.iter() {
            match tree.append(key, crate::ordered::PkRef::from_raw(entry_ref)) {
                Ok(()) => appended += 1,
                Err(AppendError::OutOfOrder) => return Err(SidecarRebuildReason::OutOfOrder),
                Err(AppendError::Map(_)) => return Err(SidecarRebuildReason::Capacity),
            }
        }
        Ok(appended)
    }

    /// Body-class discard (ADR-0250 D6): reset the tree, freeze the
    /// reason. The declaration itself is untouched — the S05 machine
    /// rebuilds it without knowing sidecars exist.
    fn discard(&mut self, ks: &mut Keyspace, at: usize, reason: SidecarRebuildReason) {
        let (ns, id) = (self.records[at].ns, self.records[at].id);
        ks.idx_sidecar_reset(ns, id);
        self.records[at].state = LoadState::Discarded { reason };
    }

    /// A well-framed section whose body failed CRC or canon — counted,
    /// unattributed (ADR-0250 D4; per-index outcomes resolve through
    /// the completeness rules at [`finish_load`](Self::finish_load)).
    pub fn note_damaged(&mut self) {
        self.damaged_sections += 1;
    }

    /// Checkpoint end (the reader's `Done`), or a log read from its start:
    /// discard every stream still open, then bracket the tail's records on every
    /// namespace with a loaded index (ADR-0250 D6) — before the first
    /// tail record applies. Idempotent: a no-checkpoint boot reaches
    /// [`commit_ready`](Self::commit_ready) without an ick phase, and
    /// the commit path finishes an untouched loader itself.
    pub fn finish_load(&mut self, ks: &mut Keyspace) {
        if self.finished {
            return;
        }
        self.finished = true;
        for at in 0..self.records.len() {
            if matches!(self.records[at].state, LoadState::Accepting { .. }) {
                self.discard(ks, at, SidecarRebuildReason::Incomplete);
            }
        }
        for at in 0..self.records.len() {
            let rec = &self.records[at];
            if !matches!(rec.state, LoadState::Loaded { .. }) {
                continue;
            }
            // Marked before the tail opens: the loaded trees are the
            // tail's holders, no strict assert armed (ADR-0223 D19).
            ks.idx_mark_loaded(rec.ns, rec.id);
            if !self.armed.contains(&rec.ns) {
                self.armed.push(rec.ns);
            }
        }
        let stores: Vec<NsId> = ks.idx_registry().iter().map(|spec| spec.ns).collect();
        for ns in stores {
            let loaded = self.armed.contains(&ns);
            ks.idx_set_replay(ns, if loaded { IndexReplay::Tail } else { IndexReplay::Off });
        }
        ks.idx_set_unmet_replay(IndexReplay::Off);
        // No tree is loaded: no row can stand for a document that is gone.
        if self.armed.is_empty() {
            *ks.idx_noted_refs().borrow_mut() = NotedRefs::None;
        }
    }

    /// One unit of the reconciliation, after the last record of the tail: the
    /// caller calls again until it answers [`ReconcileStep::Done`], whose
    /// proof [`commit_ready`](Self::commit_ready) takes. Where nothing is
    /// noted the first call answers it.
    pub fn reconcile(&mut self, ks: &mut Keyspace) -> ReconcileStep {
        self.finish_load(ks);
        let walk = self.walk.get_or_insert_with(|| {
            let died = !matches!(*ks.idx_noted_refs().borrow(), NotedRefs::None);
            // The plant: the proof is made without the walk.
            let walked = died && !cfg!(inf_canary_reconcile_walk_skipped);
            let stores = if walked { self.armed.clone() } else { Vec::new() };
            ReconcileWalk::over(stores, self.bounds)
        });
        walk.step(ks)
    }

    /// End of tail replay: loaded trees are caught up — commit them
    /// (converged + cell `Ready`; the ADR-0216 D7 completion protocol,
    /// entered sideways), disarm replay maintenance, and record every
    /// index's decision (L10). A loaded tree whose veto rose during the
    /// tail or the reconciliation commits as `Rebuilt` instead (ADR-0250
    /// D6): its rows are not the documents', so `Ready` would launder the
    /// veto through the reboot. Returns the rows for the caller's boot log;
    /// the fold lands on the keyspace for `INFO stats`.
    ///
    /// `reconciled` is the walk's proof: a boot that forgets the walk does
    /// not compile.
    pub fn commit_ready(
        mut self,
        ks: &mut Keyspace,
        reconciled: Reconciled,
    ) -> Vec<SidecarBootRow> {
        for ns in self.armed.drain(..) {
            ks.idx_set_replay(ns, IndexReplay::Off);
        }
        *ks.idx_noted_refs().borrow_mut() = NotedRefs::None;
        let walked = reconciled.report();
        let mut info = SidecarBootInfo {
            damaged_sections: self.damaged_sections,
            reconcile_refs: walked.refs_taken,
            rows_removed: walked.rows_taken.saturating_sub(walked.rows_put_back),
            rows_put_back: walked.rows_put_back,
            ..Default::default()
        };
        let specs: Vec<(NsId, IndexId)> = ks.idx_registry().iter().map(|s| (s.ns, s.id)).collect();
        let mut rows = Vec::with_capacity(specs.len());
        for (ns, id) in specs {
            let mut decision = match self.records.iter().find(|r| r.ns == ns && r.id == id) {
                Some(LoadRec { state: LoadState::Loaded { total }, .. }) => {
                    SidecarBootDecision::Loaded { entries: *total }
                }
                Some(LoadRec { state: LoadState::Discarded { reason }, .. }) => {
                    SidecarBootDecision::Rebuilt { reason: *reason }
                }
                Some(LoadRec { state: LoadState::Accepting { .. }, .. }) => {
                    unreachable!("finish_load discarded every open stream")
                }
                // Canary `inf_canary_ddl_boot_trusts_ready`: a copy `META` read
                // `Ready` is committed as loaded with no sidecar, its tree
                // empty and unwalked; every boot walks it again (ADR-0216 D8).
                None if cfg!(inf_canary_ddl_boot_trusts_ready)
                    && ks.idx_registry().was_ready(id) == Some(true) =>
                {
                    ks.idx_mark_loaded(ns, id);
                    SidecarBootDecision::Loaded { entries: 0 }
                }
                None => SidecarBootDecision::Rebuilt { reason: SidecarRebuildReason::NoSidecar },
            };
            // The commit gate (ADR-0250 D6): a veto raised by the tail
            // outranks the load. Discharge into the boot-fresh state —
            // empty tree, veto clear — and let S05 walk from zero; a
            // veto on a discarded or absent tree discharges the same
            // way (the from-zero walk covers it, the reason stands).
            let veto = ks.idx_sidecar_discharge_veto(ns, id);
            if let (Some(cause), SidecarBootDecision::Loaded { .. }) = (veto, decision) {
                let reason = match cause {
                    StopCause::Unreconciled => SidecarRebuildReason::Unreconciled,
                    StopCause::OwnMeasure
                    | StopCause::Shortage
                    | StopCause::Over
                    | StopCause::Sweep
                    | StopCause::Loss => SidecarRebuildReason::Degraded,
                };
                decision = SidecarBootDecision::Rebuilt { reason };
            }
            if let SidecarBootDecision::Loaded { entries } = decision {
                info.loaded += 1;
                info.entries_loaded += entries;
                ks.idx_commit_loaded(ns, id);
                ks.idx_registry_mut()
                    .set_cell_state(id, IndexState::Ready)
                    .expect("a seeded index is Backfilling; Backfilling → Ready is a D3 edge");
            } else {
                info.rebuilt += 1;
            }
            ks.idx_registry_mut().note_sidecar_boot(id, decision);
            let was_ready = ks.idx_registry().was_ready(id).unwrap_or(false);
            rows.push(SidecarBootRow { ns, id, was_ready, decision });
        }
        ks.note_sidecar_totals(info);
        rows
    }
}
