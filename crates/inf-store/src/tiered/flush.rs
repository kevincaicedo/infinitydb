//! `TieredTable` flush and seal: slice sealing, the flush rounds and
//! barrier, claimable confirmation, and the checkpoint walk.

use super::*;

use std::num::NonZeroU64;

use inf_log::flush::{Planned, SeamFlush, Selection};

/// The sealed files one completed round hands back (ADR-0084 D2): at most
/// two — a capacity rotation's and a trailing gap's — each with the open
/// creation-mode handle its cold reads reuse (ADR-0054), held inline.
pub struct SealedFiles<File> {
    files: [Option<(u32, File)>; 2],
}

impl<File> SealedFiles<File> {
    fn none() -> SealedFiles<File> {
        SealedFiles { files: [None, None] }
    }

    fn push(&mut self, file: (u32, File)) {
        let slot = self.files.iter_mut().find(|slot| slot.is_none());
        debug_assert!(slot.is_some(), "a round seals at most two files");
        if let Some(slot) = slot {
            *slot = Some(file);
        }
    }
}

impl<File> IntoIterator for SealedFiles<File> {
    type Item = (u32, File);
    type IntoIter = core::iter::Flatten<core::array::IntoIter<Option<(u32, File)>, 2>>;

    fn into_iter(self) -> Self::IntoIter {
        self.files.into_iter().flatten()
    }
}

/// How a pinned checkpoint walk names one index entry, or that it does not
/// (ADR-0260 D2).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum WalkForm {
    /// Not at all: the record was logged after the checkpoint's begin marker,
    /// so the log's tail from there brings it, an extent's reference with it.
    LeftOut,
    /// `{hash, addr}`: recovery reads the record from its tier file, and
    /// an extent record's reference rides the 0x05 section (ADR-0061 D6).
    Ref,
    /// The record's bytes, read from RAM: recovery appends them under a
    /// new address, where an extent record registers its reference.
    Image,
}

/// What a checkpoint walk fixed when it began, and the one choice made
/// from it (ADR-0260 D1, D2): an entry at or above the cut is left out;
/// below it, one at or above the watermark is an image, and so is the winner
/// of a ticket that was open as the walk began; every other entry is a
/// reference. A function of the address alone for the whole walk — a ticket
/// that ends between two passes does not move its winner from one form to
/// the other, which would name the record in neither pass or its extent in
/// two sections, and a record that a write moves is left out where it lands.
#[derive(Copy, Clone)]
pub(super) struct WalkLatch<'a> {
    /// `C`, the tail as the walk began.
    cut: u64,
    watermark: u64,
    /// The addresses below the watermark that the walk images, ascending.
    image_addrs: &'a [u64],
}

impl<'a> WalkLatch<'a> {
    /// The end of the walk's references, the lower of `W` and `C`: no
    /// reference lies at or above it. The next life has every record from there
    /// on at another address, so its bytes in a tier file are dead then.
    pub(super) fn refs_end(self) -> u64 {
        self.watermark.min(self.cut)
    }

    /// The winners that the walk images below the watermark, ascending.
    pub(super) fn winners(self) -> &'a [u64] {
        self.image_addrs
    }

    /// The form of the entry at `addr`: two comparisons, and a search of the
    /// latched winners (at most `SHADOW_TICKETS_CAP`, contiguous) only
    /// below the watermark of a walk that latched one.
    #[inline]
    pub(super) fn form(self, addr: u64) -> WalkForm {
        // The planted canary has no cut: what is written while the walk goes
        // on is imaged too.
        if addr >= self.cut && !cfg!(inf_canary_walk_images_late) {
            return WalkForm::LeftOut;
        }
        if addr >= self.watermark {
            return WalkForm::Image;
        }
        if !self.image_addrs.is_empty() && self.image_addrs.binary_search(&addr).is_ok() {
            WalkForm::Image
        } else {
            WalkForm::Ref
        }
    }
}

impl TieredTable {
    /// One seal step (ADR-0053 D2/D3): advances the ro-boundary toward
    /// `tail − mutable_target`, landing only on a recorded record-start
    /// mark. The advancement bound is `slice_bytes` plus the mark
    /// granularity (a mark per stride bucket of commit pages, so a step may
    /// overrun the slice by at most one stride); when the first mark past the boundary
    /// lies beyond the window entirely (a record larger than the slice),
    /// that one mark is taken anyway — minimum one record of progress, or
    /// the pipeline deadlocks behind a single 16 MiB record. A need left
    /// above the boundary (ADR-0257 D4) takes the seal past the mutable
    /// region, by the same steps: to the first mark at or past it, or, where
    /// no record starts past the boundary, to the tail, itself a record
    /// boundary.
    /// Returns the bytes sealed.
    pub fn seal_slice(&mut self) -> u64 {
        let tail = self.space.tail().to_raw();
        let ro = self.space.ro_boundary().to_raw();
        let target_addr = tail - self.demote.mutable_target_bytes().min(tail - ro);
        if target_addr <= ro && !self.need_above(ro) {
            return 0;
        }
        let slice_limit = ro.saturating_add(self.demote.slice_bytes);
        let mut chosen: Option<u64> = None;
        while let Some(mark) = self.seal_marks.front() {
            let m = mark.addr().to_raw();
            if m <= ro {
                self.seal_marks.pop_front(); // stale: the boundary passed it
                continue;
            }
            if m > target_addr && !self.need_above(chosen.unwrap_or(ro)) {
                break;
            }
            // Within the slice window always; past it only as the
            // minimum-progress first mark.
            if m <= slice_limit || chosen.is_none() {
                chosen = Some(m);
                self.seal_marks.pop_front();
                if m > slice_limit {
                    break;
                }
                continue;
            }
            break;
        }
        // Under a need the first mark is always taken: none was, so none is
        // left. The planted canary knows no landing point but the marks.
        if chosen.is_none() && self.need_above(ro) && !cfg!(inf_canary_seal_marks_only) {
            chosen = Some(tail);
        }
        let Some(to) = chosen else { return 0 };
        self.advance_region(LogicalAddr::from_raw(to).expect("marks are 48-bit"));
        self.note_sealed_to(to);
        let sealed = to - ro;
        self.space.note_demote_slice(sealed);
        sealed
    }

    /// Whether the head has to follow the flush now (ADR-0053 D1): the committed window is
    /// within a slice of the budget, a write or a move waits for room above the head
    /// (ADR-0257 D4), or the disk is pressed at `tier_file_bytes`, since compaction takes a file
    /// that lies wholly below the head (ADR-0059 D1). Else the flushed records stay in memory,
    /// and a command on one of them reads no disk.
    #[must_use]
    fn release_due(&self, tier_file_bytes: u64) -> bool {
        let low = self.demote.mem_budget_bytes.saturating_sub(self.demote.slice_bytes);
        let needed = self.need_above(self.space.head().to_raw());
        let pressed = self.disk_admit.device_full || self.compaction_pressure(tier_file_bytes);
        // Canaries: the budget alone moves the head, so a write's need waits for good, or a
        // pressed disk keeps the files it holds; and the head follows each flush, so a table far
        // under its budget reads the disk.
        self.space.report().committed_bytes > low
            || needed && !cfg!(inf_canary_held_head_deaf_to_need)
            || pressed && !cfg!(inf_canary_held_head_deaf_to_disk)
            || cfg!(inf_canary_release_at_flush)
    }

    /// The cell's release step: [`release_slice`](Self::release_slice) where the head has to
    /// follow the flush, `0` where the flushed records stay.
    pub fn release_if_due(&mut self, tier_file_bytes: u64) -> u64 {
        if self.release_due(tier_file_bytes) { self.release_slice() } else { 0 }
    }

    /// One release step (ADR-0053 D3): advances the head toward the
    /// release ceiling — the flushed watermark, clamped to the walk pin
    /// while a hybrid checkpoint walk is in flight (its watermark, or its
    /// lowest image below that: ADR-0057 D2, ADR-0093 A12) and to the
    /// record pin while a shadow ticket is open (ADR-0093 D3) — at most
    /// `slice_bytes` per call, decommitting whole pages beneath it (RSS
    /// returns to the OS, ADR-0052 D3). The §3.1 order (`head ≤ flushed`)
    /// is structural in `advance_head`. Returns the bytes released.
    pub fn release_slice(&mut self) -> u64 {
        let head = self.space.head().to_raw();
        let flushed = self.space.release_ceiling();
        let step = (flushed - head).min(self.demote.slice_bytes);
        if step == 0 {
            return 0;
        }
        self.space.advance_head(LogicalAddr::from_raw(head + step).expect("below flushed"));
        step
    }

    /// One flush slice (M4-S11, ADR-0056 D3 — the leg between S07's seal
    /// and release steps): pulls record-aligned chunks from
    /// `[append-cursor, ro_boundary)` up to the pipeline's slice budget,
    /// appends them through `flush` (which owns rotation, early-seal,
    /// and gap seals), fdatasyncs once, and advances `flushed` to the
    /// largest appended chunk end the barrier makes claimable (full,
    /// final frames only until a file seals — the ADR-0056 D5 rewrite
    /// rule). Ring-top gaps confirm immediately after the preceding
    /// file's seal barrier (ADR-0052 D2). Drivers loop on
    /// [`FlushSliceOutcome::appended_bytes`], never on `demote_due`.
    ///
    /// # Errors
    /// [`TierFlushError`] — on `Fsync` the watermark is frozen exactly
    /// where the last good barrier left it (§8.4: the caller stops).
    /// A `StorageFull`-class `Io` failure additionally latches the
    /// disk-admission device leg (M4-S21, ADR-0063 D4): foreground
    /// refuses `DISKFULL` while MAINTAIN retries the unflushed backlog
    /// — the next successful barrier clears the latch, so recovery
    /// after space frees is automatic.
    pub fn flush_slice<F: SegmentFs>(
        &mut self,
        flush: &mut TierFlush<F>,
    ) -> Result<FlushSliceOutcome, TierFlushError> {
        let budget = flush.slice_bytes();
        self.flush_span(flush, budget)
    }

    /// The flush body over a byte budget, on either seam pipeline: the
    /// live slice ([`flush_slice`](Self::flush_slice), the slice budget)
    /// and boot replay's demote step (ADR-0174 D2 rule 4 — the sealed
    /// span as the budget, every chunk up to the cut appended, one
    /// barrier the boot pipeline claims whole). A `StorageFull`-class
    /// failure latches the device leg here as the slice does; at boot
    /// the latch dies with the refused process.
    ///
    /// # Errors
    /// As [`flush_slice`](Self::flush_slice).
    pub fn flush_span<P: SeamFlush>(
        &mut self,
        flush: &mut P,
        budget: u64,
    ) -> Result<FlushSliceOutcome, TierFlushError> {
        let res = self.flush_span_inner(flush, budget);
        if let Err(e) = &res
            && e.is_storage_full()
        {
            self.disk_admit.device_full = true;
        }
        res
    }

    fn flush_span_inner<P: SeamFlush>(
        &mut self,
        flush: &mut P,
        budget: u64,
    ) -> Result<FlushSliceOutcome, TierFlushError> {
        let flushed0 = self.space.flushed().to_raw();
        let sealed0 = flush.sealed().len();
        let mut outcome = FlushSliceOutcome::default();
        let mut cursor = self.flush_start_cursor(flush);
        assert!(cursor >= flushed0, "flush cursor behind the watermark");
        let mut spent = 0u64;
        let mut wrote = false;
        while spent < budget {
            let at = LogicalAddr::from_raw(cursor).expect("watermarks stay 48-bit");
            let Some(chunk) = self.space.next_flush_chunk(at, budget - spent) else { break };
            match chunk {
                FlushChunk::Gap { at, len } => {
                    debug_assert_eq!(at.to_raw(), cursor, "gap starts at the cursor");
                    flush.seal_for_gap()?;
                    cursor = at.to_raw() + len;
                    self.cross_gap(cursor);
                    outcome.gaps_crossed += 1;
                }
                FlushChunk::Records { addr, len } => {
                    let n = usize::try_from(len).expect("chunk fits usize");
                    flush.append_range(addr, self.space.bytes(addr, n))?;
                    // File the chunk (M4-S14): it landed in exactly one
                    // file — `append_range` seals *before* an overflowing
                    // range, so the post-call active file is the one that
                    // took it — and pending dead spans it covers drain
                    // into that file's counters at this moment.
                    let (id, base, _, _, _) =
                        flush.active().expect("append_range leaves a file active");
                    self.live.note_filed(id, base.to_raw(), addr.to_raw(), len);
                    cursor = addr.to_raw() + len;
                    if self.flush_ends.len() == FLUSH_ENDS_CAP {
                        self.flush_ends.pop_front(); // dominated candidate
                    }
                    self.flush_ends.push_back(cursor);
                    spent += len;
                    wrote = true;
                }
            }
        }
        outcome.appended_bytes = spent;
        // The device latch's recovery probe (ADR-0063 D4). `wrote` alone
        // is not enough: a sync-time failure leaves every appended byte
        // *staged* (the writer retains its batch and its cursor — the
        // append-atomicity rewind covers the mid-range case), so the
        // retry round pulls no new chunk while the latch refuses the
        // only source of new appends. The barrier therefore also runs
        // whenever the latch is set and staged bytes await durability —
        // it rewrites the retained frames at their own offsets and
        // recovery cannot starve on its own refusal.
        let pending_retry = self.disk_admit.device_full
            && flush.active().is_some_and(|(_, _, data, durable, _)| data > durable);
        if wrote || pending_retry {
            flush.sync()?;
        }
        // A successful barrier is the probe's answer: the writes and the
        // fdatasync both landed. A seal is one of its own, and the whole of a
        // retry whose refused write was a gap's footer. Canary: it is no answer.
        let sealed = flush.sealed().len() > sealed0 && !cfg!(inf_canary_device_latch_outlives_seal);
        if wrote || pending_retry || sealed {
            self.disk_admit.device_full = false;
        }
        self.confirm_to_claimable(flush);
        outcome.files_sealed =
            u32::try_from(flush.sealed().len() - sealed0).expect("seals per slice fit u32");
        outcome.confirmed_bytes = self.space.flushed().to_raw() - flushed0;
        if outcome.confirmed_bytes > 0 || outcome.appended_bytes > 0 {
            self.space.note_flush_slice(outcome.confirmed_bytes);
        }
        self.charge_flush_device(flush);
        Ok(outcome)
    }

    /// The flush passes the sealed-dead hole that ends at `to`, by either drive. No
    /// file will hold its bytes, so what is filed ends behind it as what is flushed
    /// does: left at the hole, the filed end would call them bytes still to come
    /// until the next span is filed, and a table that waits for room files none.
    fn cross_gap(&mut self, to: u64) {
        self.space.advance_flushed(LogicalAddr::from_raw(to).expect("watermarks stay 48-bit"));
        // The planted canary leaves the filed end where the last span put it.
        if !cfg!(inf_canary_gap_left_unfiled) {
            self.live.note_gap_crossed(to);
        }
        while self.flush_ends.front().is_some_and(|&end| end <= to) {
            self.flush_ends.pop_front();
        }
    }

    /// Drains the flush completely (shutdown, tests, DST quiesce, the
    /// boot hand-over, ADR-0174 R10): runs slices until nothing appends, then
    /// seals the active file so the partial tail frame becomes
    /// claimable, and confirms `flushed` up to the sealed end (=
    /// `ro_boundary` when the space had no pending gap at the very end).
    /// Returns the drain's folded outcome (bytes, gaps and files sealed,
    /// the shutdown seal included).
    ///
    /// # Errors
    /// As [`flush_slice`](Self::flush_slice).
    pub fn flush_drain<P: SeamFlush>(
        &mut self,
        flush: &mut P,
    ) -> Result<FlushSliceOutcome, TierFlushError> {
        let mut total = FlushSliceOutcome::default();
        let sealed0 = flush.sealed().len();
        loop {
            let budget = self.demote.slice_bytes;
            let outcome = self.flush_span(flush, budget)?;
            total.appended_bytes += outcome.appended_bytes;
            total.gaps_crossed += outcome.gaps_crossed;
            total.confirmed_bytes += outcome.confirmed_bytes;
            if outcome.appended_bytes == 0 && outcome.gaps_crossed == 0 {
                break;
            }
        }
        flush.seal_shutdown()?;
        if let Some(limit) = flush.confirmable_end() {
            let before = self.space.flushed().to_raw();
            if limit > before {
                self.space
                    .advance_flushed(LogicalAddr::from_raw(limit).expect("watermarks stay 48-bit"));
                self.space.note_flush_slice(limit - before);
                total.confirmed_bytes += limit - before;
            }
            let now_flushed = self.space.flushed().to_raw();
            while self.flush_ends.front().is_some_and(|&e| e <= now_flushed) {
                self.flush_ends.pop_front();
            }
        }
        total.files_sealed =
            u32::try_from(flush.sealed().len() - sealed0).expect("seals per drain fit u32");
        self.charge_flush_device(flush);
        Ok(total)
    }

    /// Barrier seal under backpressure (M4-S11, ADR-0056 D8): call when
    /// a tail-allocation stall is outstanding and the last
    /// [`flush_slice`](Self::flush_slice) appended nothing — the
    /// partial-frame holdback is all that separates `flushed` from the
    /// stalled writer's wake target, and sealing makes it claimable.
    /// Confirms `flushed` to the sealed end.
    ///
    /// # Errors
    /// As [`flush_slice`](Self::flush_slice).
    pub fn flush_barrier<F: SegmentFs>(
        &mut self,
        flush: &mut TierFlush<F>,
    ) -> Result<(), TierFlushError> {
        self.seam_seal(flush, TierFlush::seal_stall)
    }

    /// A seam-drive seal of the active file and its confirm: the stall
    /// seal's and the commit seal's one body.
    fn seam_seal<F: SegmentFs>(
        &mut self,
        flush: &mut TierFlush<F>,
        seal: impl FnOnce(&mut TierFlush<F>) -> Result<(), TierFlushError>,
    ) -> Result<(), TierFlushError> {
        // The seal writes the footer + barrier — the same device
        // surface as a slice, so the M4-S21 latch rides it identically.
        // (With no active writer the seal is a no-op: no probe ran, so
        // the latch must not clear on that Ok.)
        let probed = flush.active().is_some();
        match seal(flush) {
            Ok(()) if probed => self.disk_admit.device_full = false,
            Ok(()) => {}
            Err(e) => {
                if e.is_storage_full() {
                    self.disk_admit.device_full = true;
                }
                return Err(e);
            }
        }
        if let Some(limit) = flush.confirmable_end() {
            let before = self.space.flushed().to_raw();
            if limit > before {
                self.space
                    .advance_flushed(LogicalAddr::from_raw(limit).expect("watermarks stay 48-bit"));
                self.space.note_flush_slice(limit - before);
            }
            let now_flushed = self.space.flushed().to_raw();
            while self.flush_ends.front().is_some_and(|&e| e <= now_flushed) {
                self.flush_ends.pop_front();
            }
        }
        self.charge_flush_device(flush);
        Ok(())
    }

    /// Advances `flushed` to the largest staged chunk end the pipeline's
    /// claimable bound covers, pruning confirmed candidates (the shared
    /// confirm of the seam slice and the reactor round — ADR-0056 D5's
    /// claim rule in one place).
    fn confirm_to_claimable<P: SeamFlush>(&mut self, flush: &P) {
        let Some(limit) = flush.confirmable_end() else { return };
        let confirm = self.flush_ends.iter().copied().filter(|&e| e <= limit).max().unwrap_or(0);
        if confirm > self.space.flushed().to_raw() {
            self.space
                .advance_flushed(LogicalAddr::from_raw(confirm).expect("watermarks stay 48-bit"));
        }
        let now_flushed = self.space.flushed().to_raw();
        while self.flush_ends.front().is_some_and(|&e| e <= now_flushed) {
            self.flush_ends.pop_front();
        }
    }

    // ---- reactor-drive flush rounds (M4.5-S31, ADR-0084; ADR-0155 D1–D3) ----

    /// Plans and stages one reactor-drive flush round (ADR-0155 D1–D3): the
    /// span at the flush cursor is selected by its records' headers — the
    /// largest whole-record prefix within the slice, or the first record
    /// alone, ending at a hole, the ro-boundary or the ring top, so at most
    /// `max(S, M)` bytes; a cut is not consulted — or the hole at the cursor
    /// alone. The pipeline plans it (positions parsed, windows reserved,
    /// the next file created), then the span is filed once and staged.
    /// **No device I/O and no watermark movement**: every durability fact
    /// defers to a round effect that
    /// [`complete_flush_round`](Self::complete_flush_round) applies at the
    /// round's last barrier completion. Returns the span's record bytes (0
    /// with nothing at the cursor, or for a gap alone).
    ///
    /// # Errors
    /// The round plan's refusal, which staged nothing: file-creation I/O — a
    /// `StorageFull`-class refusal latches the device leg exactly like the
    /// seam drive (ADR-0063 D4) — exhausted file ids, or the fatal pair (an
    /// unaddressable position, a span above the pool).
    pub fn stage_flush_round<F: SegmentFs>(
        &mut self,
        flush: &mut TierFlush<F>,
    ) -> Result<u64, TierFlushError> {
        self.mark_stall_seal(flush);
        let cursor = self.flush_start_cursor(flush);
        let plan = match flush.plan_round(self.select_span(cursor, flush.slice_bytes())) {
            Planned::Round(plan) => plan,
            Planned::Nothing => return Ok(0),
            Planned::Refused(error) => {
                if error.is_storage_full() {
                    self.disk_admit.device_full = true;
                }
                return Err(error);
            }
        };
        let span_bytes = plan.span_bytes();
        let Some((addr, len)) = plan.span() else {
            flush.stage_round(plan, &[]);
            return Ok(0);
        };
        // File the span once (M4-S14), at its plan: it lands whole in the
        // one file the round plan names, and the pending dead spans it covers
        // drain into that file's counters (durability is not the counters'
        // input; the recovery appliers reconcile).
        let (id, base) = plan.span_file(flush).expect("a span's plan names its file");
        self.live.note_filed(id, base.to_raw(), addr.to_raw(), len.get());
        let n = usize::try_from(len.get()).expect("a span fits usize");
        flush.stage_round(plan, self.space.bytes(addr, n));
        let end = addr.to_raw() + len.get();
        if self.flush_ends.len() == FLUSH_ENDS_CAP {
            self.flush_ends.pop_front(); // dominated candidate
        }
        self.flush_ends.push_back(end);
        Ok(span_bytes)
    }

    /// The selection at `cursor` (ADR-0155 D1): `None` with nothing to
    /// flush; the hole at the cursor alone; or the span of whole records
    /// [`select_whole_records`](super::select::select_whole_records) picks,
    /// with the hole it ends at when
    /// it ends at one.
    ///
    /// # Panics
    /// Panics when the bytes at the cursor are not whole records below
    /// their bound — the ring's own invariant: records are allocated
    /// whole, contiguous between holes, and the ro-boundary and the ring
    /// top are record boundaries.
    fn select_span(&self, cursor: u64, slice_bytes: u64) -> Option<Selection> {
        if !self.space.flush_work_at(cursor) {
            return None;
        }
        let at = LogicalAddr::from_raw(cursor).expect("watermarks stay 48-bit");
        if let Some(hole) = self.space.hole_at(at) {
            return Some(Selection::Gap { end: cursor + hole });
        }
        let hard_end = self.space.flush_span_bound(at);
        let end = select::select_whole_records(cursor, hard_end, slice_bytes, |addr| {
            let addr = LogicalAddr::from_raw(addr).expect("watermarks stay 48-bit");
            crate::record::encoded_len_from_header(
                self.space.bytes(addr, crate::record::HEADER_LEN),
            ) as u64
        })
        .expect("the ring holds whole records below the flush bound");
        let len = NonZeroU64::new(end - cursor).expect("a selection holds a record");
        let end_at = LogicalAddr::from_raw(end).expect("watermarks stay 48-bit");
        let gap_end = (end < self.space.ro_boundary().to_raw())
            .then(|| self.space.hole_at(end_at).map(|hole| end + hole))
            .flatten();
        Some(Selection::Span { addr: at, len, gap_end })
    }

    /// Where the next flush stage starts, for the seam drive, the reactor
    /// stage and the tier round's work gate alike: the pipeline's append
    /// cursor — bytes may be staged ahead of `flushed` (partial-frame
    /// holdback), and they must never be re-appended — else the flushed
    /// watermark.
    pub(super) fn flush_start_cursor<P: SeamFlush>(&self, flush: &P) -> u64 {
        flush.append_cursor().unwrap_or(self.space.flushed().to_raw())
    }

    /// True exactly when the next [`stage_flush_round`](Self::stage_flush_round)
    /// would take a chunk (records or a gap) or seal a file that a commit or a
    /// stall marks, and so open a round. The cell's plan stages a round only when this
    /// holds (ADR-0178 D3): nothing at the cursor and no mark means no plan
    /// and no offer.
    #[must_use]
    pub fn flush_pending<F: SegmentFs>(&self, flush: &TierFlush<F>) -> bool {
        // A marked file is a round with nothing at the cursor: its seal alone
        // (ADR-0247 D3). A stall's mark is made as the round is staged.
        flush.seal_marked().is_some()
            || self.space.flush_work_at(self.flush_start_cursor(flush))
            || self.stall_seal_due(flush)
    }

    /// Applies a completed round's deferred effects **in stage order**
    /// (durable-watermark advances, seal catalog commits, gap crossings
    /// — ADR-0084 D2), then runs the shared confirm. The caller (plane)
    /// guarantees every op of the round reached a terminal successful
    /// completion — a failed barrier never gets here (§8.4 fail-stop).
    pub fn complete_flush_round<F: SegmentFs>(
        &mut self,
        flush: &mut TierFlush<F>,
    ) -> (FlushSliceOutcome, SealedFiles<F::File>) {
        let flushed0 = self.space.flushed().to_raw();
        let sealed0 = flush.sealed().len();
        let probed = flush.round_barrier_count() > 0;
        let mut outcome = FlushSliceOutcome::default();
        let mut sealed_files = SealedFiles::none();
        for effect in flush.finish_round() {
            match effect {
                inf_log::RoundEffect::DurableTo { data_len } => flush.confirm_durable_to(data_len),
                inf_log::RoundEffect::SealCommit => sealed_files.push(flush.commit_oldest_seal()),
                inf_log::RoundEffect::GapCross { to } => {
                    self.cross_gap(to);
                    outcome.gaps_crossed += 1;
                }
            }
        }
        debug_assert_eq!(flush.pending_seal_count(), 0, "every staged seal committed");
        // A successful barrier set is the ADR-0063 D4 probe's answer.
        if probed {
            self.disk_admit.device_full = false;
        }
        self.confirm_to_claimable(flush);
        outcome.files_sealed =
            u32::try_from(flush.sealed().len() - sealed0).expect("seals per round fit u32");
        outcome.confirmed_bytes = self.space.flushed().to_raw() - flushed0;
        self.space.note_flush_slice(outcome.confirmed_bytes);
        self.charge_flush_device(flush);
        (outcome, sealed_files)
    }

    /// Latches the ADR-0063 D4 device leg from a reactor-drive write
    /// completion that reported `ENOSPC` (the plane's completion handler
    /// is the only caller; the seam drive latches inside the slice).
    pub fn note_flush_device_full(&mut self) {
        self.disk_admit.device_full = true;
    }

    // ---- hybrid checkpoint walk (M4-S12, ADR-0260 D1 to D4) ----

    /// Latches, in this one step, the walk's cut `C` (= the current tail),
    /// its watermark `W` (= the current flushed watermark) and the winners
    /// of the open tickets below it, and pins page release beneath the
    /// lowest of them all — every entry at or above `C` is left out, every
    /// other at or above `W` and every latched winner images, every
    /// other entry refs, and the pin makes the image half structurally
    /// RAM-resident for the whole walk. O(tickets open below `W`), at
    /// most `SHADOW_TICKETS_CAP`, once per walk. One walk in flight per
    /// cell, ever. The caller staged the checkpoint's begin marker before
    /// this step, so whatever lies above the cut is in the log behind it.
    /// `ckpt_id` is the id the publication this walk feeds will manifest —
    /// subsequent slot-removals stamp their file with it, which is what
    /// lets a later checkpoint prove it emitted no reference into an
    /// emptied file (M4-S15, ADR-0059 D3).
    pub fn begin_ckpt_walk(&mut self, ckpt_id: u64) -> LogicalAddr {
        self.live.note_ckpt_begun(ckpt_id);
        self.walk_begun = Some((ckpt_id, self.space.flushed()));
        let flushed = self.space.flushed().to_raw();
        // Emptied here as well as at the walk's end: the latch is searched
        // in order, so it holds this walk's winners and nothing else.
        self.walk_image_addrs.clear();
        self.walk_image_addrs.extend(self.shadow.winners_below(flushed));
        debug_assert!(self.walk_image_addrs.len() <= shadow::SHADOW_TICKETS_CAP);
        debug_assert!(
            self.walk_image_addrs.is_sorted_by(|a, b| a < b),
            "the latch ascends strictly"
        );
        // The walk pin is the latch's lowest winner, handed over: what the
        // walk reads from RAM and what release holds are one set.
        let lowest_image = self
            .walk_image_addrs
            .first()
            .map(|winner| LogicalAddr::from_raw(*winner).expect("latched winners are 48-bit"));
        // The planted canary hands nothing, so the walk pins at its
        // watermark alone and release may pass a latched winner whose
        // ticket ends under the walk.
        let lowest_image = if cfg!(inf_canary_ckpt_pin_at_watermark) { None } else { lowest_image };
        let watermark = self.space.begin_walk(lowest_image);
        debug_assert_eq!(watermark.to_raw(), flushed, "the latch and the pin share one watermark");
        watermark
    }

    /// The checkpoint id the latest walk began under (`None` before the
    /// first walk of this life). Outlives the walk: a table whose value
    /// trails a published checkpoint that walked it was walked under a
    /// leaked pin — the F-L03-04 witness (ADR-0057 A3).
    #[must_use]
    pub fn walk_ckpt_id(&self) -> Option<u64> {
        self.walk_begun.map(|(id, _)| id)
    }

    /// A commit asks this namespace's pipeline for its seals (ADR-0247
    /// D3): each file that holds an address below the watermark the walk
    /// of checkpoint `ckpt_id` latched here is sealed before the commit
    /// names it. Answers the seals the commit waits for
    /// ([`TierFlush::commit_seals_owed`] from then on). A namespace that
    /// walk did not cover is asked nothing: no ref of the image names it.
    pub fn request_commit_seal<F: SegmentFs>(&self, flush: &mut TierFlush<F>, ckpt_id: u64) -> u32 {
        match self.walk_begun {
            Some((id, watermark)) if id == ckpt_id => flush.request_commit_seal(watermark),
            Some(_) | None => 0,
        }
    }

    /// A commit's seal on the seam drive (the simulator's and the tests'
    /// checkpoints; the reactor drive seals by its next round): the
    /// latest walk's request, the marked file sealed, and `flushed`
    /// confirmed to the sealed end, as [`flush_barrier`](Self::flush_barrier)
    /// does. After it [`tier_manifest`](Self::tier_manifest) names every
    /// file that walk's refs may name, whole.
    ///
    /// # Errors
    /// As [`flush_slice`](Self::flush_slice).
    pub fn flush_commit_seal<F: SegmentFs>(
        &mut self,
        flush: &mut TierFlush<F>,
    ) -> Result<(), TierFlushError> {
        let Some((id, _)) = self.walk_begun else { return Ok(()) };
        if self.request_commit_seal(flush, id) > 0 {
            self.seam_seal(flush, TierFlush::seal_commit)?;
        }
        // The kill between a commit's last seal and its unit (ADR-0247
        // D7), on the seam drive: the seals are done and nothing names them.
        let point = inf_log::fault::CKPT_COMMIT_SEAL_CUT;
        if inf_foundation::fault::fire(point) {
            return Err(TierFlushError::Io {
                path: std::path::PathBuf::from("cold"),
                source: std::io::Error::other(format!("injected fault: {point}")),
            });
        }
        Ok(())
    }

    /// Releases the walk pin, empties the latch and attributes the bytes of
    /// the tickets that settled meanwhile (ADR-0260 D9); the held-back
    /// release debt drains in the next MAINTAIN slices.
    pub fn end_ckpt_walk(&mut self) {
        self.space.end_walk();
        self.walk_image_addrs.clear();
        self.live.end_walk();
    }

    /// The pinned walk's latch: the one source of a record's form for the
    /// walk's two index passes and its 0x05 pass, in every writer.
    ///
    /// # Panics
    /// Panics when no walk is pinned
    /// ([`begin_ckpt_walk`](Self::begin_ckpt_walk) first).
    pub(super) fn walk_latch(&self) -> WalkLatch<'_> {
        let pin = self.space.walk_pin().expect("walk not begun");
        WalkLatch { cut: pin.cut, watermark: pin.watermark, image_addrs: &self.walk_image_addrs }
    }

    /// One bounded slice of the hybrid walk (ADR-0260 D2): resize-stable
    /// home-group enumeration **from the index sidecar** — the cold
    /// majority emits `{hash, addr}` with zero record touches; entries
    /// the walk's latch leaves out emit nothing; those it images emit
    /// full images from RAM (structurally: at or above the walk's release
    /// ceiling — the walker never resolves a cold address, so
    /// `cold_resolves` is flat across a walk, asserted by the
    /// checkpoint-under-load storm). Inherits the
    /// SCAN guarantee: every entry present for the whole walk and below its
    /// cut is emitted at least once; what was written since the begin is in
    /// the WAL tail from there, and replay is exact. `count` bounds the
    /// entries visited, the ones left out included. Returns the next
    /// cursor (0 = done).
    ///
    /// # Panics
    /// Panics when no walk is pinned
    /// ([`begin_ckpt_walk`](Self::begin_ckpt_walk) first).
    pub fn ckpt_walk_slice(
        &self,
        cursor: u64,
        count: usize,
        emit_ref: impl FnMut(u64, LogicalAddr),
        mut emit_image: impl FnMut(RecordParts<'_>),
    ) -> u64 {
        let mut at = crate::index::WalkCursor { group: cursor, chain: None };
        let done = self.ckpt_walk_slice_bounded(&mut at, count, emit_ref, |parts| {
            emit_image(parts);
            true
        });
        if done { 0 } else { at.group }
    }

    /// [`ckpt_walk_slice`](Self::ckpt_walk_slice) with an image emission
    /// the caller may refuse (ADR-0117 D2): `emit_image` returns `false`
    /// to stop *before* that entry, and the next call resumes at exactly
    /// it through the cursor's in-chain position. References are never
    /// refused (24 B each — a chunk of them sits far under any bound).
    /// Returns `true` once the index is fully walked.
    pub fn ckpt_walk_slice_bounded(
        &self,
        cursor: &mut crate::index::WalkCursor,
        count: usize,
        mut emit_ref: impl FnMut(u64, LogicalAddr),
        mut emit_image: impl FnMut(RecordParts<'_>) -> bool,
    ) -> bool {
        let latch = self.walk_latch();
        let mask = self.index.group_count() as u64 - 1;
        let mut group = cursor.group & mask;
        let mut resume = cursor.chain.take();
        let mut visited = 0usize;
        loop {
            let space = &self.space;
            // A group that holds no entry is a visit too, or a slice over an
            // emptied index walks it whole.
            let group_end = visited + 1;
            let stopped = self.index.scan_home_group_ext_from(
                group as usize,
                resume.take(),
                |addr, hash, _pos| {
                    match latch.form(addr.to_raw()) {
                        WalkForm::LeftOut => {}
                        WalkForm::Ref => emit_ref(hash, addr),
                        // ADR-0093 A12: a latched winner lies below the
                        // flushed watermark — sealing and flushing pass it
                        // (D3), only release is pinned, so it is
                        // RAM-resident here; a ref would restore it as a
                        // second cold slot of its key with no RAM sibling
                        // for the rebuild to pair (a stale read and a
                        // phantom key after recovery).
                        WalkForm::Image => {
                            let head = space.bytes(addr, crate::record::HEADER_LEN);
                            let full_len = crate::record::encoded_len_from_header(head);
                            let bytes = space.bytes(addr, full_len);
                            if !emit_image(RecordParts::of(RecordView::new(bytes))) {
                                return false;
                            }
                        }
                    }
                    visited += 1;
                    true
                },
            );
            if let Some(pos) = stopped {
                *cursor = crate::index::WalkCursor { group, chain: Some(pos) };
                return false;
            }
            visited = visited.max(group_end);
            group = crate::store::next_rev_cursor(group, mask);
            if group == 0 {
                *cursor = crate::index::WalkCursor::START;
                return true;
            }
            if visited >= count {
                *cursor = crate::index::WalkCursor { group, chain: None };
                return false;
            }
        }
    }

    /// One bounded SCAN slice over the index (M4-S26): resize-stable
    /// home-group enumeration emitting `{hash, addr}` — the plane
    /// resolves keys (RAM slots directly; cold slots fetch + decode,
    /// which is what a beyond-RAM enumeration inherently costs).
    /// Inherits the SCAN guarantee: entries present the whole scan emit
    /// at least once; mid-scan mutations may duplicate. Returns the
    /// next cursor (0 = done).
    pub fn scan_slots(
        &self,
        cursor: u64,
        count: usize,
        mut emit: impl FnMut(u64, LogicalAddr),
    ) -> u64 {
        let mask = self.index.group_count() as u64 - 1;
        let mut cursor = cursor & mask;
        let mut emitted = 0usize;
        loop {
            self.index.scan_home_group_ext(cursor as usize, |addr, hash| {
                // ADR-0093 A3: a ticket's cold slot is emitted like any
                // cold slot — it is either the key's old record (the key
                // is named twice within one scan, legal by the SCAN
                // contract) or a collision key the winner's read has not
                // yet told apart (which must be named). Hiding it hid a
                // key; counted for the campaign.
                if self.is_shadow_cold(addr) {
                    self.note_shadow_scan_twin();
                }
                emit(hash, addr);
                emitted += 1;
            });
            cursor = crate::store::next_rev_cursor(cursor, mask);
            if cursor == 0 || emitted >= count {
                return cursor;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{WalkForm, WalkLatch};

    /// The end of a walk's references is where its latch answers the last one,
    /// on whichever side of the watermark the cut lies (ADR-0260 D2, D7).
    #[test]
    fn a_walks_references_end_at_the_lower_of_its_watermark_and_its_cut() {
        for (cut, watermark) in [(8, 5), (5, 5), (5, 8)] {
            let latch = WalkLatch { cut, watermark, image_addrs: &[2] };
            let last = (0..10).rev().find(|&addr| latch.form(addr) == WalkForm::Ref);
            let (last, end) = (last.expect("a reference"), latch.refs_end());
            assert_eq!(last + 1, end, "cut {cut}, watermark {watermark}");
        }
    }
}
