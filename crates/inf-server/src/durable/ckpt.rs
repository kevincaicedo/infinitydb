//! The durable cell's checkpoint side: the `.ick` slice state machine
//! (ADR-0072/ADR-0079 section classes, the tier and sidecar walks), the
//! manifest swap, and their completion hooks.

use super::*;

use inf_foundation::FileOffsetRefused;
use inf_log::fs::DueUnlink;
use inf_log::{IckStream, LiveSetFileEntry, SectionLease, SegmentId};

use super::ack_class::AckClasses;
use crate::ckpt::{DiskNeed, Finish, Landed};

// ---- tiered checkpoint walk (M4-S26; ADR-0057 D1/D3, ADR-0059 D3) ----

/// One tiered walk step's verdict.
enum TierStep {
    /// Staged entries (or budget/section bounds hit) — continue.
    Progress,
    /// A pending section of another class must seal before this pass
    /// stages — the caller queues the block now (class purity).
    SealFirst,
    /// The next image would breach the section bound (ADR-0117 D1): the
    /// pending section seals now and the walk resumes at that image.
    SealForBound,
    /// This namespace's walk is complete (retirement scan included).
    NsDone,
}

/// Entries pulled per `ckpt_walk_slice` call (home-group granular).
const TIER_WALK_CHUNK: usize = 256;

/// What a visit weighs in a slice where nothing is staged for it: an address
/// reference's bytes, so a slice visits at most the entries that one full of
/// references names.
const VISIT_BYTES: u32 = 24;

/// Whether a step over a tiered table's index stopped at its entry count, which
/// its visits then reached; one that ended its pass made fewer.
fn stopped_at_count(step: &TierStep, tier_pass: u8, cursor: u64) -> bool {
    matches!(step, TierStep::Progress) && tier_pass <= 1 && cursor != 0
}

/// One bounded step of a tiered namespace's hybrid walk. Passes: 0 =
/// address refs (cold majority, zero record touches), 1 = RAM images,
/// 2 = per-file live-set entries, 3 = cold blob references, 4 = end
/// walk + retirement scan (ADR-0059 D3 phase 1 — between walk end and
/// the manifest). Section classes never mix inside a pass, so seals
/// happen only at pass boundaries.
#[allow(clippy::too_many_arguments)] // the fill loop's split fields
fn tier_walk_step<F: SegmentFs>(
    stream: &mut inf_log::IckStream,
    table: &mut inf_store::TieredTable,
    tier_ns: &mut crate::tier_cell::TierNs<F>,
    ns: NsId,
    ckpt_id: u64,
    cursor: &mut u64,
    resume: &mut Option<inf_store::ChainPos>,
    tier_pass: &mut u8,
    slice_cap: u32,
    emitted: &mut u32,
) -> TierStep {
    // Pass boundaries: seal any pending section before a class change.
    if *cursor == 0 && resume.is_none() && stream.can_seal() {
        return TierStep::SealFirst;
    }
    match *tier_pass {
        0 => {
            if *cursor == 0 {
                // The pin belongs to this checkpoint id (ADR-0057 A3,
                // F-L03-04): a pin still held here leaked from an aborted
                // walk the reconciliation never saw (the `EINVAL`
                // downgrade retries without a backoff), so it is released
                // — with its stamped-but-uncovered retirement marks — and
                // the walk re-latches `W` and the stamp under its own id.
                if table.space().walk_watermark().is_some() {
                    table.end_ckpt_walk();
                    table.abort_retirement();
                }
                table.begin_ckpt_walk(ckpt_id);
            }
            let w = table.space().walk_watermark().expect("begun at cursor 0").to_raw();
            let next = table.ckpt_walk_slice(
                *cursor,
                TIER_WALK_CHUNK,
                |hash, addr| {
                    stream.stage_addr_ref(ns.0, w, hash, addr.to_raw());
                    *emitted = emitted.saturating_add(VISIT_BYTES);
                },
                |_image| {},
            );
            advance_pass(cursor, tier_pass, next);
            TierStep::Progress
        }
        1 => {
            let mut at = inf_store::WalkCursor { group: *cursor, chain: resume.take() };
            let done = table.ckpt_walk_slice_bounded(
                &mut at,
                TIER_WALK_CHUNK,
                |_hash, _addr| {},
                |parts| {
                    let rec = match parts.type_tag {
                        inf_store::TypeTag::String => {
                            RecordView::StringPostImage { ns, key: parts.key, value: parts.value }
                        }
                        inf_store::TypeTag::StringExtent => {
                            let ext = inf_store::ExtentRef::decode(parts.value);
                            RecordView::StringExtentRef {
                                ns,
                                key: parts.key,
                                extent_id: ext.extent_id,
                                offset: ext.offset,
                                len: ext.len,
                            }
                        }
                        // Documents are not command-reachable on tiered
                        // namespaces in M4 — a doc image here is a bug.
                        other @ inf_store::TypeTag::JsonDoc => {
                            debug_assert!(false, "tiered walk met a {other:?} record");
                            return true;
                        }
                    };
                    // ADR-0117 D1/D2: seal before an image the section
                    // cannot take; the walk resumes at this entry.
                    if !stream.fits(rec.encoded_len()) {
                        return false;
                    }
                    *emitted = emitted.saturating_add(rec.encoded_len() as u32);
                    stream.stage_record(&rec);
                    true
                },
            );
            if done {
                *cursor = 0;
                *tier_pass = 2;
                return TierStep::Progress;
            }
            *cursor = at.group;
            *resume = at.chain;
            if at.chain.is_some() { TierStep::SealForBound } else { TierStep::Progress }
        }
        2 => {
            // Resume by file id, not ordinal (the C4 rule applied
            // defensively): `files()` ascends by id and today only
            // shrinks at `commit_retirement` — which the swap sequences
            // strictly after the walk — but that ordering is a coupling,
            // not an invariant, and an id-keyed resume costs nothing.
            let from = u32::try_from(*cursor).ok();
            let mut files = from.map(|from| table.live_set_entries(from)).into_iter().flatten();
            let Some(first) = files.next() else {
                *cursor = 0;
                *tier_pass = 3;
                return TierStep::Progress;
            };
            for entry in core::iter::once(first).chain(files).take(TIER_WALK_CHUNK) {
                let LiveSetFileEntry { file_id, data_len, dead_bytes, byte_exact } = entry;
                stream.stage_live_set(ns.0, file_id, data_len, dead_bytes, byte_exact);
                *emitted = emitted.saturating_add(24);
                *cursor = u64::from(file_id) + 1;
                if stream.section_full() || *emitted >= slice_cap {
                    break;
                }
            }
            TierStep::Progress
        }
        3 => {
            // The 0x05 resume is an *address* (review of 2026-08-30, C4 /
            // F-L03-01, F-L14-02): the reference map mutates between
            // slices (foreground DEL/overwrite, compaction), and the
            // ordinal `.skip` this replaces stepped over one live entry
            // per below-cursor removal — the checkpoint then published
            // silently short and the next boot's sweep unlinked a live
            // extent. `range(cursor..W)` is stable under removals on
            // either side of the cursor.
            let entries: Vec<(u64, u64, u64)> =
                table.extent_ckpt_entries_from(*cursor).take(TIER_WALK_CHUNK).collect();
            if entries.is_empty() {
                *cursor = 0;
                *tier_pass = 4;
                return TierStep::Progress;
            }
            for (addr, extent_id, len) in &entries {
                stream.stage_blob_ref(ns.0, *addr, *extent_id, *len);
                *emitted = emitted.saturating_add(24);
                *cursor = *addr + 1;
                if stream.section_full() || *emitted >= slice_cap {
                    break;
                }
            }
            TierStep::Progress
        }
        _ => {
            // End the walk (release debt drains next MAINTAIN), then the
            // retirement scan stamps fully-dead candidates against this
            // checkpoint (ADR-0059 D3 phase 1).
            table.end_ckpt_walk();
            let _ = table.retire_scan(ckpt_id, &tier_ns.flush);
            TierStep::NsDone
        }
    }
}

/// Walk-slice cursor bookkeeping: 0 = this pass finished.
/// Leaves the walk's current namespace, whichever way it ended (walked to
/// its end, or dropped mid-walk under either branch): the next one starts
/// at its first pass with its cursor and resume point cleared, so no
/// namespace inherits another's place. A tiered namespace dropped past its
/// first pass would otherwise hand the next tiered one a later pass, whose
/// walk was never begun: its address references and images left out of
/// the checkpoint, or the walk's latch read with no walk pinned.
fn next_namespace(
    ns_idx: &mut usize,
    cursor: &mut u64,
    resume: &mut Option<inf_store::ChainPos>,
    tier_pass: &mut u8,
    walk_done: &mut bool,
    ns_ids: &[u32],
) {
    *ns_idx += 1;
    *cursor = 0;
    *resume = None;
    *tier_pass = 0;
    if *ns_idx == ns_ids.len() {
        *walk_done = true;
    }
}

fn advance_pass(cursor: &mut u64, tier_pass: &mut u8, next: u64) {
    if next == 0 {
        *cursor = 0;
        *tier_pass += 1;
    } else {
        *cursor = next;
    }
}

// ---- index-sidecar walk (M4.5-S06; ADR-0250 D1/D2) ----

/// Pairs pulled per sidecar emission call — bounds the section-target
/// overshoot to one chunk (the staging buffer absorbs it).
const SIDECAR_CHUNK_ENTRIES: u32 = 256;

/// One bounded step of the sidecar phase. The plan captures once at
/// entry (converged, non-degraded indexes on the walk's namespaces —
/// ADR-0250 D1); each index streams through its re-seek cursor and
/// closes with a FINAL marker. Eligibility is re-checked every step:
/// a drop, rebuild, or degrade mid-emission abandons the stream — no
/// FINAL, and the loader discards it as incomplete. Returns `true`
/// when the pending section must seal now (index boundary, FINAL, or
/// a foreign class left from the record walk).
#[allow(clippy::too_many_arguments)] // the fill loop's split fields
fn sidecar_walk_step(
    stream: &mut inf_log::IckStream,
    ks: &Keyspace,
    ns_ids: &[u32],
    plan: &mut Option<Vec<IdxSidecarMeta>>,
    at: &mut usize,
    cursor: &mut inf_store::OrderedCursor,
    emitted_pairs: &mut u64,
    done: &mut bool,
    slice_cap: u32,
    emitted: &mut u32,
) -> bool {
    let plan = plan.get_or_insert_with(|| {
        let mut entries = Vec::new();
        for &ns_raw in ns_ids {
            for (id, generation, fixed8, _entries) in ks.idx_sidecar_candidates(NsId(ns_raw)) {
                entries.push(IdxSidecarMeta {
                    ns: ns_raw,
                    index_id: id.0,
                    generation,
                    key_encoding_version: inf_store::INDEX_KEY_ENCODING_VERSION,
                    fixed8,
                    maint_rules: inf_store::IDX_MAINT_RULES,
                });
            }
        }
        entries
    });
    loop {
        let Some(meta) = plan.get(*at).copied() else {
            *done = true;
            // A pending tail section seals through the caller's
            // walk-complete condition.
            return false;
        };
        // Class purity: a pending foreign section (the record walk's
        // tail, or a previous index's) seals before this index stages.
        let key = (meta.ns, meta.index_id, meta.generation);
        if stream.has_pending_section() && stream.pending_idx_stream() != Some(key) {
            return true;
        }
        if !ks.idx_sidecar_eligible(NsId(meta.ns), IndexId(meta.index_id), meta.generation) {
            *at += 1;
            *cursor = inf_store::OrderedCursor::from_start();
            *emitted_pairs = 0;
            if stream.has_pending_section() {
                return true; // flush the abandoned partial section
            }
            continue;
        }
        let pulled = ks.idx_sidecar_emit(
            NsId(meta.ns),
            IndexId(meta.index_id),
            cursor,
            SIDECAR_CHUNK_ENTRIES,
            |key_bytes, entry_ref| {
                stream.stage_idx_entry(&meta, *emitted_pairs, key_bytes, entry_ref);
                *emitted_pairs += 1;
                let entry_bytes = if meta.fixed8 { 16 } else { 2 + key_bytes.len() + 8 };
                *emitted = emitted.saturating_add(entry_bytes as u32);
            },
        );
        if pulled < SIDECAR_CHUNK_ENTRIES {
            // Exhausted at this instant (fuzzy — tail catch-up owns any
            // later drift): close the stream and seal the FINAL section.
            stream.stage_idx_final(&meta, *emitted_pairs);
            *at += 1;
            *cursor = inf_store::OrderedCursor::from_start();
            *emitted_pairs = 0;
            return true;
        }
        if stream.section_full() || *emitted >= slice_cap {
            return false; // a full section seals below; budget ends the slice
        }
    }
}

// ---- block offer (ADR-0178 D2, ADR-0088 D3; ADR-0167 D2) ----

/// Which block a checkpoint slice offers next.
#[derive(Copy, Clone, PartialEq, Eq)]
enum CkptBlock {
    /// A full or final section, or a class-boundary seal, and the wall clock
    /// it is sealed at.
    Section { wall_unix_ms: u64 },
    /// The footer, once the walk and the sidecars drained.
    Footer,
}

/// What offering one checkpoint block did.
enum BlockOffer {
    /// Sealed and pushed; its lease is in flight.
    Pushed,
    /// The device budget deferred it: nothing sealed, re-offered next slice.
    Deferred,
    /// Its position is above the driver's range: nothing admitted or
    /// sealed, and the caller aborts the checkpoint (ADR-0167 D2).
    Unaddressable(FileOffsetRefused),
}

/// Offers the next checkpoint block; when the budget answers `Now`, seals
/// it and pushes its write. The block lands at the stream's running size,
/// checked before the budget offer and the seal, so a refusal admits and
/// seals nothing (ADR-0167 D2). The budget sees the block at its padded
/// length before it seals; a block above the class cap is issued by the
/// budget's overrun, never refused for ever (ADR-0178 D1/D3).
fn offer_ckpt_block(
    stream: &mut IckStream,
    block: CkptBlock,
    fd: std::os::fd::RawFd,
    write_seq: &mut u64,
    in_flight: &mut Option<SectionLease>,
    budget: &mut DeviceBudget,
    cx: &mut LoopCx<'_>,
) -> BlockOffer {
    let position = match FileOffset::new(stream.file_bytes()) {
        Ok(position) => position,
        Err(refused) => return BlockOffer::Unaddressable(refused),
    };
    let block_bytes = match block {
        CkptBlock::Section { .. } => stream.pending_block_len(),
        CkptBlock::Footer => stream.footer_block_len(),
    };
    match budget.offer(IoClass::Checkpoint, block_bytes as u64, 1) {
        Issue::Now => {}
        Issue::NotThisSlice => return BlockOffer::Deferred,
    }
    let lease = match block {
        CkptBlock::Section { wall_unix_ms } => stream.seal_section(wall_unix_ms),
        CkptBlock::Footer => stream.finish(),
    };
    debug_assert_eq!(lease.offset(), position.bytes(), "the block lands where it was checked");
    *write_seq += 1;
    cx.push(IoOp::LogWrite {
        fd,
        offset: position,
        data: log_bytes::ckpt_block(stream, &lease),
        token: ckpt_token(TokenClass::CkptWrite, *write_seq),
        barrier: WriteBarrier::None,
    });
    *in_flight = Some(lease);
    BlockOffer::Pushed
}

/// An image's end (ADR-0221 D1): the last durable seq staged when its footer
/// was pushed. The image and the log through it are one recovery unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ImageEnd(u64);

impl ImageEnd {
    #[cfg(test)]
    pub(crate) fn at(seq: u64) -> ImageEnd {
        ImageEnd(seq)
    }

    /// Whether a log durable through `durable` completes the image.
    pub(crate) fn covered_by(self, durable: DurableThrough) -> bool {
        durable.seq >= self.0
    }
}

/// What the log is durable through, read in one step: its last durable seq,
/// and the segment the durable watermark stands in (ADR-0221 D5). The ledger
/// registers a segment's log-directory barrier ahead of every ticket of its
/// frames, so that segment's name is durable too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DurableThrough {
    seq: u64,
    segment: SegmentId,
}

impl DurableThrough {
    #[cfg(test)]
    pub(crate) fn at(seq: u64, segment: SegmentId) -> DurableThrough {
        DurableThrough { seq, segment }
    }

    pub(crate) fn segment(self) -> SegmentId {
        self.segment
    }
}

impl<F: SegmentFs> DurableCell<F> {
    /// The end of the image whose footer this MAINTAIN slice pushes: an apply
    /// and its records are one poll, and no command runs between the walk's
    /// last emission and here, so nothing a phase captured is past it. A seq,
    /// not an LSN: the last staged record's frame may not have sealed.
    fn image_end(&self) -> ImageEnd {
        // Canary: the end is the begin marker's seq.
        #[cfg(inf_canary_ckpt_begin_gate)]
        return ImageEnd(self.ckpt.marker_seq);
        #[cfg(not(inf_canary_ckpt_begin_gate))]
        ImageEnd(self.last_seq)
    }

    /// `None` until this life's first barrier completes.
    fn durable_through(&self) -> Option<DurableThrough> {
        let segment = self.commit.watermark()?.segment;
        // Canary: the list runs through the active segment.
        #[cfg(inf_canary_manifest_lists_active)]
        let segment = {
            let _ = segment;
            self.rotor.active_segment()
        };
        Some(DurableThrough { seq: self.durable_seq(), segment })
    }

    /// Stages checkpoint `id`'s begin marker, which [`Self::admit_marker`]
    /// admitted in this step: one record, its frame sealed by the next LOG
    /// step that holds it for nothing, the fill window at most later
    /// (ADR-0277 D3). `frame_bytes` is the log's on-disk total.
    fn stage_marker(&mut self, id: u64, marker: &MutationEffect<'_>, frame_bytes: u64) {
        let at = self.staging.stage(marker).expect("admission pre-checked");
        self.commit.note_staged(FsyncClass::Everysec);
        self.records_appended += 1;
        self.last_seq += 1;
        #[cfg(inf_canary_ckpt_begin_gate)]
        {
            self.ckpt.marker_seq = self.last_seq;
        }
        self.ckpt.consume_request();
        // Trigger re-base is begin-anchored (`bytes_at_last` docs):
        // everything staged after this instant is tail the new checkpoint
        // does not cover.
        self.ckpt.bytes_at_begin = frame_bytes;
        self.ckpt.records_at_begin = self.records_appended;
        self.ckpt.phase = CkptPhase::AwaitBeginLsn { id, at };
    }

    /// The trigger, where no walk is out: a cause that is due begins the next
    /// checkpoint, once the last one's commit is over. `need` reads the tiered
    /// tables, asked only where a checkpoint may begin.
    fn begin_where_due(&mut self, now: Nanos, need: impl FnOnce() -> DiskNeed) {
        // ADR-0088 D4: the accumulator is on-disk frame bytes (header,
        // trailer, v3 padding — what the device saw); the record cap
        // rides beside it; before the first checkpoint the interval is
        // the floor alone (the published file's size is the only
        // measurement — a content estimate chased a growing dataset
        // and never fired, the node_e2e threshold test's finding).
        let total = self.commit.stats().frame_bytes_queued;
        let idle = self.manifest.idle();
        if idle {
            self.ckpt.at_rest(now);
        }
        if self.ckpt.tick_backoff() || !idle {
            return;
        }
        let need = need();
        let owed = self.ckpt.pressure.due(now, &need);
        let Some(cause) = self.ckpt.should_begin(total, self.records_appended, owed) else {
            return;
        };
        let id = self.ckpt.pending_id();
        if !self.ckpt.begin_at_kept_marker(id, self.records_appended) {
            let effect = MutationEffect::CkptBegin { ckpt_id: id };
            match self.admit_marker(effect.encoded_len()) {
                LogAdmission::Fits => self.stage_marker(id, &effect, total),
                LogAdmission::Oversized | LogAdmission::Full | LogAdmission::NoSpace => {
                    self.ckpt.note_begin_unplaced();
                    return;
                }
            }
        }
        self.ckpt.begun(now, cause, &need);
    }

    /// One fuzzy-checkpoint slice (M2-S10, ADR-0221 D11): runs under the
    /// `GroupClass::Checkpoint` deficit — `budget_units` convert at
    /// 1 unit ≈ 1 KiB streamed, hard-capped by `CkptConfig::slice_bytes`.
    /// Returns the units to charge. All data writes ride the driver; the
    /// only blocking ops are file create/rename/dir-fsync metadata (the
    /// rotor-prealloc class).
    pub fn ckpt_slice(
        &mut self,
        ks: &mut Keyspace,
        tier: Option<&mut crate::tier_cell::TierCell<F>>,
        cx: &mut LoopCx<'_>,
        budget_units: u32,
        anchor: WallAnchor,
    ) -> u32 {
        let mut tier = tier;
        if self.failed {
            return 0;
        }
        // Idle: trigger check → begin at the marker an ended attempt left, or
        // stage one (one record; its frame seals at this iteration's LOG
        // step). A pending MANIFEST blocks the next trigger: one recovery-unit
        // transition in flight, ever. The swap waits for no tick; a ckpt
        // directory that cannot be opened, or no block for `MANIFEST.new`,
        // holds it, and the trigger, until an operator cures that.
        if matches!(self.ckpt.phase, CkptPhase::Idle) {
            let tier = tier.as_deref();
            let need = || tier.map(|tier| tier.disk_need(ks)).unwrap_or_default();
            // Canary: the tables are read only in a turn that ran a command.
            #[cfg(inf_canary_pressure_check_needs_traffic)]
            let need = || if cx.commands() > 0 { need() } else { DiskNeed::default() };
            self.begin_where_due(cx.now, need);
            return 0;
        }
        // Begin LSN resolves at LOG (`on_frame_sealed`); nothing to do yet.
        if matches!(self.ckpt.phase, CkptPhase::AwaitBeginLsn { .. }) {
            return 0;
        }
        // Begun: create the .ick.new file + queue the header write.
        if let CkptPhase::Begun { id, begin_lsn } = self.ckpt.phase {
            let ns_ids = ks.durable_ns_ids();
            // v2 iff tiered namespaces or index declarations on durable
            // namespaces exist (ADR-0073 D2 / ADR-0250 D7) — cells with
            // neither keep writing v1 byte-identically.
            let v2 =
                ns_ids.iter().any(|&raw| ks.is_tiered(NsId(raw))) || ks.idx_declared_on_durable();
            if let Err(err) = self.ckpt.open_stream(id, begin_lsn, ns_ids, v2, cx.now) {
                self.ckpt.abort("create", &err.to_string());
                return 1;
            }
            let CkptPhase::Stream(st) = &mut self.ckpt.phase else { unreachable!("just opened") };
            let lease = st.in_flight.as_ref().expect("header staged by open_stream");
            debug_assert_eq!(lease.offset(), 0, "IckStream::begin leases the first block");
            // The header is one block, charged unconditionally (the file
            // is already created): what the class's credit cannot hold is
            // owed and repaid before it grows again — D4's `C` term in the
            // class's progress bound (ADR-0178 D2, D4).
            self.budget.charge(IoClass::Checkpoint, u64::from(lease.len()), 1);
            st.write_seq += 1;
            cx.push(IoOp::LogWrite {
                fd: st.fd,
                // The file's first block: always addressable (ADR-0167 D2).
                offset: FileOffset::from_u32_bytes(0),
                data: log_bytes::ckpt_block(&st.stream, lease),
                token: ckpt_token(TokenClass::CkptWrite, st.write_seq),
                barrier: WriteBarrier::None,
            });
            return 1;
        }
        let cfg = self.ckpt.cfg;
        // Publish once the completion fdatasync landed (rename). A published
        // `.ick` hands off to the MANIFEST driver: its directory's barrier,
        // then the swap once the log is durable through the image's end
        // (ADR-0221 D1), in `manifest_slice`.
        if self.ckpt.finished() {
            if let Some(image) = self.ckpt.publish(anchor.unix_from_internal(cx.now)) {
                // Every tiered table this walk covered began under its id: pass 0
                // owns the pin.
                let behind = ks
                    .tiered_namespaces()
                    .filter(|(_, table)| table.walk_ckpt_id().is_some_and(|w| w < image.id()))
                    .count() as u64;
                self.ckpt.note_walks_behind(behind);
                // The commit's seals run beside the name barrier (ADR-0247
                // D3): asked here, waited for at the swap's gate.
                if let Some(tier) = tier {
                    tier.request_commit_seal(ks, image.id());
                }
                self.manifest.note_published_ick(image, self.ckpt.epoch_in_flight);
            }
            return 1;
        }
        // Read ahead of the stream's borrow: nothing stages inside a slice.
        let end = self.image_end();
        let CkptPhase::Stream(st) = &mut self.ckpt.phase else { return 0 };
        // One deref, split fields (borrow splitting doesn't cross `Box`).
        let crate::ckpt::Streaming {
            id,
            stream,
            fd,
            ns_ids,
            ns_idx,
            cursor,
            resume,
            bound_splits: walk_bound_splits,
            tier_pass,
            walk_done,
            stopped_at_visits,
            v2,
            sidecar_plan,
            sidecar_at,
            sidecar_cursor,
            sidecar_emitted,
            sidecar_done,
            finish,
            #[cfg(inf_canary_ckpt_end_at_images)]
            images_end,
            in_flight,
            write_seq,
            opened_at,
            streamed_bytes,
            ..
        } = &mut **st;
        // Set again below: a slice the device or the pace holds waits for it.
        *stopped_at_visits = false;
        // One section in flight max: wait for its completion.
        if in_flight.is_some() {
            return 0;
        }
        // Pacing (ADR-0221 D11): the walk streams at most `stream_bytes_per_sec
        // × elapsed` — an unpaced walk dirties pages at memcpy speed and
        // the kernel's writeback throttling then stalls the log write's
        // CQE path (the S12-measured foreground cliff). Injected time, so
        // DST compresses it (L7). Sidecar emission is walk output like
        // any other (M4.5-S06) and rides the same meter.
        // ADR-0088 D5: with a device model present the budget governs the
        // rate (the pace's reason — writeback throttling — is gone with
        // the direct `.ick`); the pace is the unprobed fallback only.
        if self.budget.model_absent()
            && !(*walk_done && *sidecar_done)
            && cfg.stream_bytes_per_sec > 0
        {
            let elapsed_ms = cx.now.saturating_sub(*opened_at).as_millis();
            let allowed = (u64::from(cfg.stream_bytes_per_sec) * elapsed_ms.max(1)) / 1000;
            if *streamed_bytes >= allowed {
                return 0;
            }
        }
        // Footer written+released → the completion barrier.
        match *finish {
            Finish::Streaming => {}
            Finish::Footer(end) => {
                *finish = Finish::Syncing(end);
                *write_seq += 1;
                self.budget.charge(IoClass::Checkpoint, 0, 1);
                cx.push(IoOp::Fdatasync {
                    fd: *fd,
                    token: ckpt_token(TokenClass::CkptSync, *write_seq),
                });
                return 0;
            }
            Finish::Syncing(_) | Finish::Synced(_) => return 0,
        }
        // Fill: pull post-images under the byte budget (the walker — the
        // resize-stable SCAN cursor, ADR-0221 D8).
        let mut emitted: u32 = 0;
        // The weight of visits that staged less than a reference each: a pass
        // names one class, and a step over the others stages nothing.
        let mut unstaged: u32 = 0;
        let mut visits: u64 = 0;
        let mut force_seal = false;
        let mut bound_splits = 0u64;
        let slice_cap = cfg.slice_bytes.min(budget_units.saturating_mul(1024)).max(1);
        if !*walk_done {
            while emitted.saturating_add(unstaged) < slice_cap
                && !*walk_done
                && !stream.section_full()
                && !force_seal
            {
                let Some(&ns_raw) = ns_ids.get(*ns_idx) else {
                    *walk_done = true;
                    break;
                };
                let ns = NsId(ns_raw);
                // Tiered namespaces walk the ADR-0057 hybrid (M4-S26):
                // refs, images, live-set + blob sections, retirement scan.
                if ks.is_tiered(ns) {
                    let before = emitted;
                    let step = match (ks.tiered_store_mut(ns), tier.as_deref_mut()) {
                        (Some(table), Some(tc)) => match tc.ns_mut(ns) {
                            Some(t) => tier_walk_step(
                                stream,
                                table,
                                t,
                                ns,
                                *id,
                                cursor,
                                resume,
                                tier_pass,
                                slice_cap,
                                &mut emitted,
                            ),
                            None => TierStep::NsDone,
                        },
                        // Dropped mid-walk (or a plane without tier state
                        // — unreachable when tiered namespaces exist).
                        _ => TierStep::NsDone,
                    };
                    if stopped_at_count(&step, *tier_pass, *cursor) {
                        visits += TIER_WALK_CHUNK as u64;
                        // Canary: a visit that stages nothing weighs nothing.
                        if !cfg!(inf_canary_walk_visits_unweighed) {
                            let floor = TIER_WALK_CHUNK as u32 * VISIT_BYTES;
                            unstaged += floor.saturating_sub(emitted - before);
                        }
                    }
                    match step {
                        TierStep::Progress => {}
                        TierStep::SealFirst => force_seal = true,
                        TierStep::SealForBound => {
                            force_seal = true;
                            bound_splits += 1;
                        }
                        TierStep::NsDone => {
                            next_namespace(ns_idx, cursor, resume, tier_pass, walk_done, ns_ids);
                        }
                    }
                    continue;
                }
                match ks.ns_store_mut(ns) {
                    // Dropped mid-walk: its records replay as skips anyway.
                    // A tiered namespace dropped mid-walk lands here too.
                    None => {
                        next_namespace(ns_idx, cursor, resume, tier_pass, walk_done, ns_ids);
                    }
                    Some(mut store) => {
                        let bytes = &mut emitted;
                        let mut at = inf_store::WalkCursor { group: *cursor, chain: resume.take() };
                        let done = store.scan_checkpoint_images_bounded(
                            &mut at,
                            SCAN_CHUNK_ENTRIES,
                            cx.now,
                            |key, image, expire_ms| {
                                let rec = match image {
                                    CheckpointImage::String(value) => {
                                        RecordView::StringPostImage { ns, key, value }
                                    }
                                    #[cfg(feature = "doc")]
                                    CheckpointImage::JsonDoc { lineage, version, idoc } => {
                                        RecordView::DocFull { ns, key, lineage, version, idoc }
                                    }
                                };
                                let expiry = expire_ms.map(|ms| {
                                    let at_unix_ms =
                                        anchor.unix_from_internal(Nanos::from_millis(ms));
                                    RecordView::ExpireAt { ns, at_unix_ms, key }
                                });
                                // ADR-0117 D1: an image and its expiry ride
                                // one section; a pair the pending section
                                // cannot take seals it first (the walk
                                // resumes at this entry — D2).
                                let len = rec.encoded_len() + expiry.map_or(0, |e| e.encoded_len());
                                if !stream.fits(len) {
                                    return false;
                                }
                                *bytes = bytes.saturating_add(rec.encoded_len() as u32);
                                stream.stage_record(&rec);
                                if let Some(rec) = expiry {
                                    *bytes = bytes.saturating_add(rec.encoded_len() as u32);
                                    stream.stage_record(&rec);
                                }
                                true
                            },
                        );
                        if done {
                            next_namespace(ns_idx, cursor, resume, tier_pass, walk_done, ns_ids);
                        } else {
                            *cursor = at.group;
                            *resume = at.chain;
                            if at.chain.is_some() {
                                force_seal = true;
                                bound_splits += 1;
                            }
                        }
                    }
                }
            }
            *stopped_at_visits =
                emitted < slice_cap && !*walk_done && !stream.section_full() && !force_seal;
        } else if !*sidecar_done {
            // Sidecar phase (M4.5-S06, ADR-0250 D1): derived data last —
            // converged trees stream after every record image. A v1
            // stream cannot represent them (an index converging mid-walk
            // waits for the next checkpoint, which opens v2).
            if *v2 {
                force_seal = sidecar_walk_step(
                    stream,
                    ks,
                    ns_ids,
                    sidecar_plan,
                    sidecar_at,
                    sidecar_cursor,
                    sidecar_emitted,
                    sidecar_done,
                    slice_cap,
                    &mut emitted,
                );
            } else {
                *sidecar_done = true;
            }
        }
        // Canary: the end is read at the images' end, ahead of the leaves.
        #[cfg(inf_canary_ckpt_end_at_images)]
        let end = if *walk_done { *images_end.get_or_insert(end) } else { end };
        *walk_bound_splits += bound_splits;
        // Queue at most one block per slice: a full (or final partial)
        // section, a class-boundary seal (M4-S26 tiered passes / S06
        // index boundaries), or — once everything drained — the footer.
        // `Deferred` leaves the section staged (the walk simply does not
        // advance past it this tick) and the offer repeats next slice.
        let block = if stream.section_full()
            || (force_seal && stream.can_seal())
            || (*walk_done && *sidecar_done && stream.can_seal())
        {
            Some(CkptBlock::Section { wall_unix_ms: anchor.unix_from_internal(cx.now) })
        } else if *walk_done && *sidecar_done {
            Some(CkptBlock::Footer)
        } else {
            None
        };
        if let Some(block) = block {
            self.ckpt.block_wait.offered(cx.now);
            match offer_ckpt_block(stream, block, *fd, write_seq, in_flight, &mut self.budget, cx) {
                BlockOffer::Pushed => {
                    self.ckpt.block_wait.ended();
                    if block == CkptBlock::Footer {
                        *finish = Finish::Footer(end);
                        self.ckpt.end_sync.pushed(end, cx.now);
                        // The swap waits for the log through the end: its
                        // barrier is owed now, beside the `.ick`'s own,
                        // never at the next tick (ADR-0221 D2).
                        #[cfg(not(inf_canary_ckpt_footer_owes_no_sync))]
                        self.commit.owe_through_now(SyncAsker::Footer);
                        // Canary: the footer asks for none.
                        #[cfg(inf_canary_ckpt_footer_owes_no_sync)]
                        {
                            self.ckpt.footers += 1;
                        }
                    }
                }
                BlockOffer::Deferred => {}
                BlockOffer::Unaddressable(refused) => {
                    self.ckpt.abort("offset", &refused.to_string());
                    return emitted.div_ceil(1024).max(1);
                }
            }
        }
        *streamed_bytes += u64::from(emitted);
        self.ckpt.note_slice_visits(visits);
        // Canary: the footer's sync is owed in every walk slice.
        #[cfg(inf_canary_ckpt_sync_each_slice)]
        self.commit.owe_through_now(SyncAsker::Footer);
        emitted.saturating_add(unstaged).div_ceil(1024).max(1)
    }

    /// REAP: a checkpoint section/header/footer write completed — release
    /// the lease (the `StableBytes` custody point).
    pub fn on_ckpt_written(&mut self) {
        let CkptPhase::Stream(st) = &mut self.ckpt.phase else {
            panic!("CkptWrite completion with no checkpoint streaming")
        };
        let lease = st.in_flight.take().expect("CkptWrite with no in-flight lease");
        st.stream.release(lease);
    }

    /// REAP: the checkpoint's completion fdatasync landed — publish next
    /// MAINTAIN slice.
    pub fn on_ckpt_synced(&mut self) {
        let CkptPhase::Stream(st) = &mut self.ckpt.phase else {
            panic!("CkptSync completion with no checkpoint streaming")
        };
        let Finish::Syncing(end) = st.finish else {
            panic!("CkptSync completion with no sync in flight")
        };
        st.finish = Finish::Synced(end);
    }

    /// REAP: a checkpoint op failed — abort the checkpoint, never the
    /// process (the old checkpoint and the whole log stay valid; the
    /// milestone's "checkpoints abort cleanly" rule). `EINVAL` under
    /// `Direct` is the filesystem refusing the direct write the boot
    /// probe could not foresee: the cell downgrades to `Buffered` for
    /// good and retries at once (ADR-0088 D3 as amended); every other
    /// errno — and `EINVAL` under `Buffered` — is an ordinary abort with
    /// the backoff.
    pub fn on_ckpt_error(&mut self, errno: i32) {
        if errno == EINVAL && self.ckpt.io_mode_direct() {
            self.ckpt.abort_refused_direct("I/O");
            return;
        }
        self.ckpt.abort("I/O", &format!("errno {errno}"));
    }

    /// The MANIFEST + truncation slice (M2-S11/S12, ADR-0221 D15, D16), from
    /// MAINTAIN — never the hot path, **never a device barrier on the
    /// loop**, and **no large unlink on the loop from this slice** (freeing a
    /// truncated file's pages is O(size) in the kernel — a measured multi-ms
    /// stall); a checkpoint abort still removes its partial `.ick.new` inline
    /// on the cell thread:
    ///
    /// 1. **Swap machine**: `.ick` dir-fsync → the image's end durable →
    ///    `MANIFEST.new` stage+fdatasync → rename → shard dir-fsync →
    ///    commit (floor advance). Barriers ride the driver
    ///    (`TokenClass::ManifestSync`); one in flight, ever.
    /// 2. **Truncate**: forget sealed segments below the floor (fully
    ///    covered by the named checkpoint; the M5 retention hook can exempt
    ///    topic segments) and delegate their unlinks to the control thread.
    ///    Budget adapts to the covered backlog (M2.5-S11, ADR-0022 D8.4):
    ///    ≥ [`MAX_UNLINKS_PER_SLICE`], ≤ [`MAX_TRUNC_PER_SLICE_ADAPTIVE`].
    /// 3. **GC**: delegate ≤ [`MAX_UNLINKS_PER_SLICE`] stale-`.ick`/orphan
    ///    unlinks queued at commit.
    ///
    /// `control = None` (planeless/test tiers) falls back to inline
    /// unlinks — those tiers have no foreground tail to protect.
    /// Returns Maintenance units to charge (≈ one per file op).
    pub fn manifest_slice(
        &mut self,
        cx: &mut LoopCx<'_>,
        control: Option<&crate::ControlHandle>,
        unix_now_ms: u64,
        ks: &mut Keyspace,
        tier: Option<&mut crate::tier_cell::TierCell<F>>,
    ) -> u32 {
        if self.failed {
            return 0;
        }
        let durable = self.durable_through();
        self.ckpt.end_sync.observed(durable, cx.now);
        let before = self.manifest.stats();
        let dirs_named = !self.extents.names_owed();
        let mut units = self.manifest.swap_slice(cx, durable, dirs_named, ks, tier);
        if self.manifest.seal_cut() {
            let point = inf_log::fault::CKPT_COMMIT_SEAL_CUT;
            self.fail_stop("checkpoint commit", &format!("injected fault: {point}"));
        }
        #[cfg(inf_canary_ckpt_open_abandons)]
        if let Some(image) = self.manifest.open_abandoned.take() {
            self.ckpt.hand_back(Some(image.begin()));
        }
        // ADR-0088 D5/D7: the swap's barriers and the MANIFEST envelope are
        // metered under `Checkpoint`, never deferred (a checkpoint that
        // wrote its bytes must publish).
        // The envelope bytes ride a synchronous `SegmentFile::write_at`
        // (not the driver): they are disclosed as `manifest_bytes_total`
        // and enter the write-amplification figure, but not the class
        // ledger, whose identity is "what the driver saw".
        let after = self.manifest.stats();
        let syncs = after.syncs_issued.saturating_sub(before.syncs_issued);
        if syncs > 0 {
            self.budget.charge(IoClass::Checkpoint, 0, syncs);
        }
        // A MANIFEST just committed (dir-fsync durable): publish the
        // control-board slot — the `INF.CKPT WAIT`/`LASTSAVE` observable
        // (M2-S20, ADR-0021 D6).
        if let Some((epoch, ckpt_id)) = self.manifest.take_published() {
            self.ckpt.pressure.landed();
            if let Some(control) = control {
                let slot = control.ckpt_board().slot(self.manifest.cell());
                slot.publish(epoch, ckpt_id, unix_now_ms);
            }
        }
        if let Some(floor) = self.manifest.floor() {
            // Adaptive drain (M2.5-S11, ADR-0022 D8.4): the budget follows
            // the covered backlog — half of it per slice, floored at the
            // fixed cap, ceilinged at MAX_TRUNC_PER_SLICE_ADAPTIVE — so a
            // fast writer cannot grow retained log unboundedly while the
            // drain plods at 2/slice. Still a bounded slice, never a burst.
            let backlog = self
                .rotor
                .sealed_below(floor)
                .iter()
                .filter(|meta| !self.manifest.truncation_exempt(meta.id))
                .count();
            let budget =
                MAX_UNLINKS_PER_SLICE.max(backlog.div_ceil(2)).min(MAX_TRUNC_PER_SLICE_ADAPTIVE);
            for _ in 0..budget {
                let Some(id) = self
                    .rotor
                    .sealed_below(floor)
                    .iter()
                    .map(|meta| meta.id)
                    .find(|&id| !self.manifest.truncation_exempt(id))
                else {
                    break;
                };
                // Forget-then-recycle-or-unlink (ADR-0090 D1): the rotor
                // drops the segment from the live set first so a failed/
                // late unlink can never resurrect it there (boot GC
                // re-collects survivors below the floor — pooled files
                // included). A pooled segment costs no file op here; it
                // is renamed into the next id by a later MAINTAIN prealloc.
                match self.rotor.forget_sealed(id) {
                    SealedDisposal::Recycled => {}
                    SealedDisposal::Unlink(path) => {
                        #[allow(
                            clippy::disallowed_methods,
                            reason = "unlink: `floor` is a durable MANIFEST's: no boot reads below"
                        )]
                        let due = DueUnlink::of(path);
                        match control {
                            Some(control) => {
                                if !control.request_unlink(due.clone()) {
                                    // Queue full: the file joins the GC queue
                                    // and retries next slice (bounded, never
                                    // a stall).
                                    self.manifest.defer_unlink(due);
                                }
                            }
                            None => self.manifest.unlink_now(&due),
                        }
                    }
                }
                self.manifest.note_truncated(1);
                units += 1;
            }
        }
        units + self.manifest.gc_slice(MAX_UNLINKS_PER_SLICE, control)
    }

    /// REAP: a MANIFEST-swap barrier (`TokenClass::ManifestSync`) landed —
    /// phase flip only; follow-up metadata ops run next MAINTAIN slice. The
    /// `.ick`'s name durable, what began its attempt is discharged.
    pub fn on_manifest_synced(&mut self, landed: Landed) {
        if let Some(named) = self.manifest.on_synced(landed) {
            self.ckpt.discharge(named);
        }
    }

    /// REAP: a MANIFEST-swap barrier failed — the old recovery unit stays
    /// authoritative (the checkpoint-abort class, ADR-0221 D15). An image it
    /// abandons hands back what began it, and its marker.
    pub fn on_manifest_error(&mut self, errno: i32) {
        if let Some(image) = self.manifest.on_sync_error(errno) {
            self.ckpt.hand_back(Some(image.begin()));
        }
    }

    /// Manual trigger latch (`INF.CKPT`/`BGSAVE`, M2-S20): `epoch` is the
    /// control-board request this checkpoint will satisfy; it publishes
    /// back at the MANIFEST swap's dir-fsync commit.
    pub fn request_ckpt(&mut self, epoch: u64) {
        self.ckpt.requested = true;
        self.ckpt.req_epoch = self.ckpt.req_epoch.max(epoch);
    }

    /// The stop's barrier passed: no table's disk pressure begins a checkpoint
    /// from here (ADR-0236 A2.3).
    pub fn close_pressure(&mut self) {
        self.ckpt.pressure.close();
    }

    /// Checkpoint gauges for the MAINTAIN stats flush.
    pub fn ckpt_stats(&self) -> CkptStats {
        self.ckpt.stats(self.records_appended)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A step weighs its whole count where it stopped at it: inside either pass
    /// over the index, never where the pass ended or a section seals first, nor
    /// in a pass that stages what it visits.
    #[test]
    fn a_step_weighs_its_count_only_where_it_stopped_there() {
        for (pass, over_the_index) in [(0, true), (1, true), (2, false), (3, false), (4, false)] {
            let inside = stopped_at_count(&TierStep::Progress, pass, 7);
            assert_eq!(inside, over_the_index, "pass {pass}");
            assert!(!stopped_at_count(&TierStep::Progress, pass, 0), "pass {pass}, ended");
            for step in [TierStep::SealFirst, TierStep::SealForBound, TierStep::NsDone] {
                assert!(!stopped_at_count(&step, pass, 7), "pass {pass}, a step that ends early");
            }
        }
    }
}
