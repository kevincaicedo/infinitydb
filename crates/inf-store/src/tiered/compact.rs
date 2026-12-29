//! Copy-forward compaction (M4-S15, ADR-0059): MAINTAIN-slice
//! log-structured GC over the cold tier. Live records from the oldest
//! eligible file re-append at the tail (verbatim — they become hot again
//! only in address terms and re-age naturally), the index repoints,
//! deaths self-attribute through the S06/S14 hooks, and a fully-scanned
//! file finalizes its byte counters (the ADR-0058 obligation) on its way
//! into the D3 retirement pipeline — excluded from the next manifest,
//! detached after the swap lands, unlinked when the read pins drain.
//!
//! The store side never does I/O (§3.3): the plane asks
//! [`TieredTable::compaction_work`] for the next read, issues it through
//! the S08 path pre-classed `ReadClass::Maintain` (ADR-0055 D3 — the 3:1
//! deficit exists for this consumer), and feeds the verified bytes to
//! [`TieredTable::compaction_apply`]. Admission refusal ends the slice —
//! compaction runs inside the MAINTAIN round whose flush/release legs
//! resolve the tail-allocation wait, so it must participate only as an
//! allocator, never as a waiter (ADR-0059 D6; the ADR-0053 D4 wait graph
//! stays acyclic).

use inf_foundation::LogicalAddr;
use inf_log::flush::TierFlush;
use inf_log::fs::SegmentFs;

use super::landing::Found;
use super::{RecordLenMax, Relocated, TieredTable};
use crate::limits::REFUSED_COPY_PAYS_RATIO;
use crate::live_set::FileLiveSet;

/// Copy-forward configuration (ADR-0059 D1/D6; S19 exposes the reserved
/// `COMPACTION-DEAD-RATIO` / `COMPACTION-SLICE` keys later).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CompactionConfig {
    /// Dead-ratio trigger threshold, percent of `data_len` (default 50:
    /// below one-half dead, copy-forward moves more bytes than it
    /// reclaims).
    pub dead_ratio_pct: u8,
    /// Per-round budget across scan reads and relocations (default the
    /// ADR-0052 D4 MAINTAIN quantum). A single record larger than the
    /// budget still makes progress ([`CompactionApplied::need`] — the
    /// seal-slice minimum-progress rule).
    pub slice_bytes: u64,
}

impl Default for CompactionConfig {
    fn default() -> CompactionConfig {
        CompactionConfig { dead_ratio_pct: 50, slice_bytes: 1 << 20 }
    }
}

/// The in-flight scan cursor — one candidate at a time (bounded state).
#[derive(Copy, Clone, Debug)]
pub struct CompactCursor {
    /// The candidate file.
    file_id: u32,
    /// Next unscanned address (always a record boundary).
    next: u64,
    /// Exclusive end of the candidate's range (`base + data_len`).
    end: u64,
    /// The last live record skipped because it may not move yet (its hash and
    /// its address, [`Deferral`]): one blocks finalization at scan end — the
    /// file still holds live records by construction.
    deferred: Option<(u64, LogicalAddr)>,
    /// Live records too long to move so far: they block finalization as
    /// `deferred` does, and a scan that leaves only them is the file's last
    /// until the settings change.
    kept: u32,
    /// The bound of a move rose under the scan, past a record it had left as
    /// too long: the scan is made again.
    again: bool,
}

impl CompactCursor {
    /// The file under scan.
    pub(super) fn file(&self) -> u32 {
        self.file_id
    }

    /// The scan of the whole of `file`.
    fn of(file: &FileLiveSet) -> CompactCursor {
        CompactCursor {
            file_id: file.id,
            next: file.base,
            end: file.base + file.data_len,
            deferred: None,
            kept: 0,
            again: false,
        }
    }
}

/// Why a live cold record may not move yet ([`TieredTable::deferral`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum Deferral {
    /// It is a shadow ticket's cold address (ADR-0093 D6), until the ticket
    /// ends: relocated, it would be an unverified twin in RAM above the key's
    /// winner — the ADR-0085 D5 hazard.
    Ticket,
    /// Its origins are at the cap (ADR-0059 D9-2), until a covering swap
    /// drains the entry.
    Origins,
}

/// What the picker answers while no scan is under way (ADR-0063 D3).
#[derive(Copy, Clone, Debug)]
enum Pick {
    /// The file to copy forward now.
    Take(CompactCursor),
    /// Dead bytes stand that no copy may give back now, or may stand uncounted:
    /// they come with a checkpoint's landing, a shadow ticket's end, room on the
    /// device, the measure of their file or the head's way past it.
    Waits,
    /// No file that a copy or a landing could empty holds a dead byte within
    /// the pressure's [`Reach`].
    Nothing,
}

/// What the picker's pass finds that no copy gives back now.
#[derive(Copy, Clone, Default, Debug)]
struct Waits {
    /// Bytes of the emptied files, which their landing gives back.
    emptied: u64,
    /// The same, less what compaction copied out of them.
    emptied_net: u64,
    /// A file is left for a record at its cap of origins, till a landing.
    origins: bool,
    /// A file is left for a shadow ticket's cold record.
    ticket: bool,
    /// The dead bytes of a file are a lower bound that the measure will end.
    low: bool,
}

impl Waits {
    fn note(
        &mut self,
        f: &FileLiveSet,
        sealed: impl FnOnce() -> bool,
        left: impl FnOnce() -> Option<Deferral>,
    ) {
        if f.is_dead() && sealed() {
            self.emptied += f.data_len;
            self.emptied_net += f.data_len.saturating_sub(f.copied);
        }
        // The planted canary has the count of a file not measured for the truth.
        self.low |= f.awaits_measure() && !cfg!(inf_canary_low_called_nothing);
        match left() {
            Some(Deferral::Origins) => self.origins = true,
            Some(Deferral::Ticket) => self.ticket = true,
            None => {}
        }
    }
}

/// What the plane should do next for compaction.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CompactionWork {
    /// Cold-read `len` bytes of `file_id` starting at `addr`
    /// (`ReadClass::Maintain`), then call
    /// [`TieredTable::compaction_apply`] with the verified bytes.
    Read { file_id: u32, addr: LogicalAddr, len: u64 },
    /// The same read for the measure (ADR-0058 A1.4): then call
    /// [`TieredTable::measure_apply`] with the verified bytes, or
    /// [`TieredTable::measure_read_bad`] where they came back bad.
    Measure { file_id: u32, addr: LogicalAddr, len: u64 },
    /// No candidate under the current trigger arms, or none whose copy the
    /// disk has room for before a checkpoint lands (ADR-0063 D3). Under disk
    /// pressure the first is the `nothing_compactable` verdict S21 consumes —
    /// a zero-dead tier cannot be compacted into free space (L10: the
    /// blind spot is visible, not papered over).
    Idle,
}

/// What one [`TieredTable::compaction_apply`] call did (observability;
/// the storm/DST oracles assert against these).
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct CompactionApplied {
    /// Bytes of the chunk consumed (whole records; the scan cursor
    /// advanced exactly this far).
    pub consumed: u64,
    /// Records relocated to the tail (they were live).
    pub relocated: u32,
    /// Bytes relocated (== the `compaction_bytes` charged this call).
    pub relocated_bytes: u64,
    /// Bytes of records verified dead and skipped (never re-attributed —
    /// their deaths were counted at their repoint/delete moment).
    pub dead_skipped_bytes: u64,
    /// Live records skipped at the relocation-origin cap (ADR-0059 D9):
    /// they relocate after the next covering swap drains their entry.
    pub deferred: u32,
    /// Live records longer than the tail takes under the settings in force,
    /// left where they are: none moves while those stand.
    pub kept: u32,
    /// The tail window refused an allocation: the slice ends here, and the
    /// scan resumes at `consumed` once there is room (ADR-0059 D6, ADR-0257
    /// D4).
    pub stalled: bool,
    /// Nonzero when the next record is larger than the supplied chunk:
    /// the exact bytes a re-read must span (minimum-one-record
    /// progress — one oversized record may exceed the slice budget,
    /// bounded at one record).
    pub need: u64,
    /// The candidate's scan completed: its byte counters finalized
    /// (ADR-0059 D4) and it is ready for the retirement pipeline.
    pub file_scanned: bool,
    /// A checkpoint's walk began while the chunk was read: nothing was
    /// applied, and the scan stands at its cursor until the walk ends
    /// (ADR-0260 D8).
    pub walk_out: bool,
    /// The scan the chunk was read for is gone: [`TieredTable::retire_scan`]
    /// took its emptied file during the read. Nothing was applied.
    pub stale: bool,
}

impl CompactionApplied {
    /// Whether the reader asks for no further chunk of this scan now: the scan
    /// is over, its tail has no room, a walk holds it or its file is gone.
    #[must_use]
    pub const fn ends_chain(&self) -> bool {
        self.file_scanned || self.stalled || self.stale || self.walk_out
    }
}

/// Whether file `id` is in the sealed catalog, whose ids ascend: a search and
/// not a scan, since the picker asks it of every file it would take, at each
/// idle turn (ADR-0257 D4).
fn is_sealed<F: SegmentFs>(flush: &TierFlush<F>, id: u32) -> bool {
    let sealed = flush.sealed();
    let named = |at: u32| {
        #[cfg(test)]
        tests::SEALED_COMPARES.with(|compares| compares.set(compares.get() + 1));
        at.cmp(&id)
    };
    // The planted canary scans the catalog once a file.
    if cfg!(inf_canary_picker_scans_the_catalog) {
        return sealed.iter().any(|meta| named(meta.id).is_eq());
    }
    sealed.binary_search_by(|meta| named(meta.id)).is_ok()
}

/// What disk pressure lets the picker take beside the files it always may.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Reach {
    /// No other.
    Worth,
    /// Any file that holds a dead byte: 7/8 of the budget are used, or no byte
    /// more fits (ADR-0063 D3).
    AnyDead,
    /// A file whose dead bytes pay for its copy: the budget is short for a write
    /// that is remembered as refused, and by nothing else.
    Paying,
}

impl Reach {
    /// Whether the dead bytes of `f` are within it.
    fn holds(self, f: &FileLiveSet) -> bool {
        match self {
            Reach::Worth => false,
            Reach::AnyDead => f.dead_bytes > 0,
            Reach::Paying => {
                f.dead_bytes > 0 && f.dead_bytes * REFUSED_COPY_PAYS_RATIO >= f.data_len
            }
        }
    }
}

impl TieredTable {
    /// This table's copy-forward configuration.
    #[inline]
    #[must_use]
    pub fn compaction_config(&self) -> CompactionConfig {
        self.compact_cfg
    }

    /// Replaces the copy-forward configuration (tests/S19 wiring).
    ///
    /// # Panics
    /// Panics on a nonsense config — a ratio above 100 or an empty
    /// slice budget cannot express a policy.
    pub fn set_compaction_config(&mut self, cfg: CompactionConfig) {
        assert!(cfg.dead_ratio_pct <= 100, "dead ratio is a percentage");
        assert!(cfg.slice_bytes > 0, "empty compaction slice budget");
        self.compact_cfg = cfg;
    }

    /// The next unit of compaction work, bounded by `max_bytes`
    /// (ADR-0059 D1/D2). Picks a candidate when none is in flight:
    /// sealed, fully cold (`end ≤ head`), not retiring, not already
    /// dead — lowest base first among files at or above the dead-ratio
    /// threshold; under `pressure`, the highest dead ratio with any
    /// dead bytes at all, or, for a write that is only remembered as
    /// refused, with an eighth of them. Recovered files observed empty by count
    /// finalize here without a scan (ADR-0059 D4 — zero I/O). The measure
    /// reads by the same chain, in the turns that are its own.
    pub fn compaction_work<F: SegmentFs>(
        &mut self,
        flush: &TierFlush<F>,
        pressure: bool,
        max_bytes: u64,
    ) -> CompactionWork {
        assert!(max_bytes > 0, "empty compaction read budget");
        // Compaction pauses while a walk is out (ADR-0260 D8): the copy
        // would lie above the walk's cut and is in no log, so a checkpoint
        // that had not named the record yet would lose its key. Deferral is
        // bounded by the walk, the same debt release accepts.
        if self.move_right().is_none() {
            // The planted canary measures on under the walk.
            let measures = cfg!(inf_canary_measure_ends_under_walk);
            let idle = CompactionWork::Idle;
            return if measures { self.take_turn(idle, max_bytes) } else { idle };
        }
        let copy = self.copy_work(flush, pressure, max_bytes);
        self.take_turn(copy, max_bytes)
    }

    /// Compaction's own next read.
    fn copy_work<F: SegmentFs>(
        &mut self,
        flush: &TierFlush<F>,
        pressure: bool,
        max_bytes: u64,
    ) -> CompactionWork {
        if self.compact.is_none() {
            match self.pick_candidate(flush, pressure) {
                Pick::Take(cursor) => self.compact = Some(cursor),
                // The planted canary forgets the refused write here too: below
                // the 7/8 nothing then asks for the bytes that wait.
                Pick::Waits if cfg!(inf_canary_idle_forgets_refusal) => {
                    self.disk_admit.forget_refused();
                }
                Pick::Waits => {}
                // ADR-0063 D5: pressure asked for space and no eligible file
                // has a dead byte within its reach — the counted
                // `nothing_compactable` alarm (walk-pin deferral above
                // deliberately does not count, nor do dead bytes that wait:
                // those are bounded pauses, not blind spots). Nothing is left
                // to give, so a refused write asks for no more: the next
                // refusal asks again.
                Pick::Nothing if pressure => {
                    self.compact_idle_pressure += 1;
                    self.disk_admit.forget_refused();
                }
                Pick::Nothing => {}
            }
        } else if pressure {
            // The scan ends no other file's wait for a landing, and one that
            // stands for want of room at the tail may last.
            let mut waits = Waits::default();
            let files = self.live.files().iter();
            files.for_each(|f| waits.note(f, || is_sealed(flush, f.id), || None));
            self.note_waits(waits, false);
        }
        let Some(cur) = self.compact else { return CompactionWork::Idle };
        // Its record was read once and found no room: nothing is read again
        // before there is some (ADR-0257 D4).
        if self.move_waiting() {
            return CompactionWork::Idle;
        }
        debug_assert!(cur.next < cur.end, "a finished cursor must not persist");
        let len = (cur.end - cur.next).min(max_bytes);
        CompactionWork::Read {
            file_id: cur.file_id,
            addr: LogicalAddr::from_raw(cur.next).expect("scan cursor is 48-bit"),
            len,
        }
    }

    /// Applies one cold-read chunk of the current candidate (ADR-0059
    /// D2): walks whole records, verifies liveness by the exact
    /// `(hash, addr)` pair, relocates live records verbatim, and skips
    /// dead ones. The chunk must start exactly at the scan cursor; one
    /// whose scan a retirement ended during the read is `stale`, and one
    /// that comes back under a checkpoint's walk is read again after it.
    ///
    /// # Panics
    /// Panics when the chunk does not start at the cursor (plane bug —
    /// the cursor is this module's own vocabulary fed back, one read at a
    /// time), and when record framing overruns the file's range
    /// (CRC-verified bytes cannot legally do this).
    pub fn compaction_apply(
        &mut self,
        file_id: u32,
        chunk_addr: LogicalAddr,
        bytes: &[u8],
    ) -> CompactionApplied {
        let Some(mut cur) = self.compact else {
            return CompactionApplied { stale: true, ..CompactionApplied::default() };
        };
        assert_eq!(cur.file_id, file_id, "chunk for a different candidate");
        assert_eq!(cur.next, chunk_addr.to_raw(), "chunk must start at the scan cursor");
        let remaining = usize::try_from(cur.end - cur.next).expect("file range fits usize");
        let window = bytes.len().min(remaining);
        let mut applied = CompactionApplied::default();
        let mut off = 0usize;
        while off + TieredTable::RECORD_HEADER_LEN <= window {
            // Asked before the record is looked at. No walk begins within
            // this call, so it is the first record's answer or nobody's: the
            // cursor stands where it was.
            let Some(right) = self.move_right() else {
                applied.walk_out = true;
                break;
            };
            let len = crate::record::encoded_len_from_header(&bytes[off..]);
            assert!(
                cur.next + (off + len) as u64 <= cur.end,
                "record framing overruns the file range"
            );
            if off + len > window {
                // The record does not fit this chunk: ask for exactly it
                // (minimum-one-record progress; bounded at one record).
                applied.need = len as u64;
                break;
            }
            let image = &bytes[off..off + len];
            let parts = TieredTable::decode_record(image);
            debug_assert_eq!(parts.encoded_len, len, "image framing agrees with its header");
            let hash = self.hash_key(parts.key);
            let old = LogicalAddr::from_raw(cur.next + off as u64).expect("in-range address");
            // Exact-pair liveness (ADR-0058 D6 discipline): within one
            // life this cannot alias — addresses are monotonic and
            // `life_origin` bounds every recovered file's end, so a
            // matching slot names exactly this record.
            if self.index.contains_pair(hash, old) {
                // A deferred record blocks finalization, never soundness.
                if let Some(cause) = self.deferral(hash, old) {
                    if cause == Deferral::Ticket {
                        self.note_shadow_compaction_deferred();
                    }
                    cur.deferred = Some((hash, old));
                    applied.deferred += 1;
                    off += len;
                    continue;
                }
                let new_addr = match self.relocate(image, right) {
                    Relocated::Placed(addr) => addr,
                    Relocated::Wait(need) => {
                        self.move_waits(hash, old, need);
                        applied.stalled = true;
                        break;
                    }
                    Relocated::Long => {
                        applied.kept += 1;
                        off += len;
                        continue;
                    }
                };
                // Chain the origin forward (D9-2): the address every
                // un-superseded checkpoint may ref joins the new
                // placement's entry, stamped with the latest begun
                // walk id for the covering-swap drop rule.
                let mut origins =
                    self.reloc_origins.remove(&(hash, old.to_raw())).unwrap_or_default();
                origins.push((old.to_raw(), self.live.ckpt_begun()));
                self.reloc_origins.insert((hash, new_addr.to_raw()), origins);
                self.index.replace(hash, old, new_addr);
                // References move with the verbatim copy (M4-S17,
                // ADR-0061 D4): the map entry relocates *before*
                // `note_death`, which then finds nothing at `old` — the
                // refcount never dips or spikes across a relocation, and
                // blob bytes never flow through compaction.
                if image[0] >> 4 == crate::record::TypeTag::StringExtent as u8 {
                    // Canary: the reference stays at the old address, and its
                    // death there frees the extent the copy names.
                    let moved = cfg!(inf_canary_extent_ref_stays)
                        || self.extents.relocate(old.to_raw(), new_addr.to_raw());
                    debug_assert!(moved, "an extent record's address is always mapped");
                }
                self.note_death(old, len as u64);
                self.note_compaction_bytes(len as u64);
                applied.relocated += 1;
                applied.relocated_bytes += len as u64;
            } else {
                // Dead — skip, never attribute (the death was counted at
                // its repoint/delete moment; re-attributing here is the
                // double-count ADR-0058 D4 forbids).
                applied.dead_skipped_bytes += len as u64;
            }
            off += len;
        }
        applied.consumed = off as u64;
        self.live.note_copied(cur.file_id, applied.relocated_bytes);
        let next = cur.next + applied.consumed;
        let kept = cur.kept + applied.kept;
        if next == cur.end && !applied.stalled {
            // Finalize only a provably-empty file (ADR-0059 D4): a
            // deferred record is still live, so the scan just ends, and
            // the file re-offers once that record is let go: at once, it
            // would be read at every turn. One that holds
            // only kept records has nothing left to move: offered again, as
            // the lowest base it would starve every file above it.
            if let Some(record) = cur.deferred {
                self.live.note_left(cur.file_id);
                self.live.note_deferred(cur.file_id, record);
            } else if cur.again {
                self.live.note_left(cur.file_id);
                // Neither mark: the next turn offers it.
            } else if kept > 0 {
                self.live.note_left(cur.file_id);
                self.live.note_kept(cur.file_id);
            } else {
                self.live.finalize_scanned(cur.file_id);
                applied.file_scanned = true;
            }
            self.compact = None;
        } else {
            self.compact = Some(CompactCursor { next, kept, ..cur });
        }
        if applied.consumed > 0 || applied.stalled {
            self.space.note_compact_slice();
        }
        applied
    }

    /// The demotion settings moved, and the bound of a move from `before` with
    /// them. A move that waits asks again, whatever moved: a wider window has
    /// room under the same bound. Where the bound rose, a file left for its
    /// long records alone is a candidate again, and so is the one under scan
    /// once its scan ends; under the same bound or a lower one, what was too
    /// long still is.
    pub(super) fn demotion_moved(&mut self, before: RecordLenMax) {
        self.end_move_wait();
        if self.record_len_max <= before {
            return;
        }
        self.live.clear_kept();
        if let Some(cur) = &mut self.compact {
            cur.again |= core::mem::take(&mut cur.kept) > 0;
        }
    }

    /// Marks retirable files for the manifest under construction
    /// (ADR-0059 D3 phase 1): `is_dead` ∧ unref-stamped before
    /// checkpoint `ckpt_id` began ∧ present in the sealed catalog (the
    /// active file is never excluded — the flush is still appending to
    /// it). Call between the walk's end and `tier_manifest`. Returns how
    /// many files newly entered the retiring state.
    pub fn retire_scan<F: SegmentFs>(&mut self, ckpt_id: u64, flush: &TierFlush<F>) -> u32 {
        let marked = self.live.retire_scan(ckpt_id, |id| is_sealed(flush, id));
        // A mid-scan candidate that emptied under foreground deaths can
        // retire out from under its own scan — abandon the cursor (the
        // file needs no further copying by definition of `is_dead`).
        if let Some(cur) = self.compact
            && self.live.is_retiring(cur.file_id)
        {
            self.end_move_wait();
            self.compact = None;
        }
        marked
    }

    /// The swap landed (ADR-0059 D3 phase 3): retiring files leave the
    /// live set, and relocation origins the landed checkpoint provably
    /// does not reference drain from the D9 map (same stamp rule). Call
    /// on **every** landed swap, retirements or not. The returned ids
    /// drive `TierFlush::detach_sealed` and the pin-gated unlink at the
    /// plane layer (`ColdReads::inflight_on` is runtime state this
    /// crate never sees).
    pub fn commit_retirement(&mut self) -> Vec<u32> {
        let landed = self.live.ckpt_begun();
        self.found = None;
        self.reloc_origins.retain(|_, origins| {
            #[cfg(test)]
            tests::DRAIN_VISITS.with(|visits| visits.set(visits.get() + 1));
            origins.retain(|&(_, stamp)| stamp >= landed);
            !origins.is_empty()
        });
        let room =
            |table: &TieredTable| table.disk_sums(table.disk_admit.used).room_for_rewrites(false);
        let before = cfg!(debug_assertions).then(|| room(self));
        self.disk_admit.note_given_up(self.live.retiring_bytes());
        let ids = self.live.commit_retirement();
        // Whatever the sums read of a file, a landing takes no part of it off one
        // before the other.
        debug_assert!(
            before.is_none_or(|before| room(self) >= before)
                || cfg!(inf_canary_landing_ends_the_file),
            "a landing took room from the rewrites"
        );
        debug_assert!(
            self.compact.is_none_or(|cur| !ids.contains(&cur.file_id)),
            "retire_scan already abandoned a retiring candidate's cursor"
        );
        ids
    }

    /// The swap failed as a counted abort (ADR-0059 D3 phase 4): the
    /// old unit still names every retiring file — the marks clear and
    /// the files are re-offered at the next publication.
    pub fn abort_retirement(&mut self) {
        self.live.abort_retirement();
    }

    /// Keys of the relocation-origin map (tests only): one per record
    /// relocated since the covering swap that drains it.
    #[cfg(test)]
    pub(crate) fn reloc_origin_keys(&self) -> usize {
        self.reloc_origins.len()
    }

    /// The cold floor (ADR-0059 D5): the lowest surviving tier file's
    /// base — no live address exists below it. The endurance AC's "head
    /// advances" is this coordinate strictly increasing.
    #[inline]
    #[must_use]
    pub fn cold_floor(&self) -> u64 {
        self.live.cold_floor()
    }

    /// Candidate selection: which files, in which order, is ADR-0059 D1's.
    /// When one may be taken is ADR-0063 D3's: its live bytes are copied
    /// before a landing gives its own back, so the first is taken whose copy
    /// the budget holds. Where none fits and nothing on the disk waits for a
    /// landing, one is taken past the budget, or the table would stand still:
    /// it ends emptied, and the next waits for it.
    fn pick_candidate<F: SegmentFs>(&mut self, flush: &TierFlush<F>, pressure: bool) -> Pick {
        self.finalize_empty_files();
        let head = self.space.head().to_raw();
        let pct = u64::from(self.compact_cfg.dead_ratio_pct);
        let worth = |f: &FileLiveSet| f.dead_bytes * 100 >= f.data_len * pct;
        let reach = self.reach(pressure);
        // The index and the catalog are asked last, of a file that passes all
        // the rest.
        let wanted = |f: &FileLiveSet| {
            (worth(f) || reach.holds(f))
                && !(f.kept || f.is_dead())
                && self.left_for(f).is_none()
                && is_sealed(flush, f.id)
        };
        let below_head = |f: &FileLiveSet| f.base + f.data_len <= head;
        let candidate = |f: &FileLiveSet| below_head(f) && wanted(f);
        // Worth a copy, lowest base first (files are address-ordered); then,
        // under pressure, the highest dead ratio, the lowest base of two alike.
        let ahead = |f: &FileLiveSet, of: &FileLiveSet| match (worth(f), worth(of)) {
            (false, false) => f.dead_bytes * of.data_len > of.dead_bytes * f.data_len,
            (_, of) => !of,
        };
        let projected = self.disk_projected();

        // One pass over the files: what waits, whether one is a candidate, and
        // the first whose copy fits.
        let mut waits = Waits::default();
        let (mut any, mut fitting) = (false, None::<&FileLiveSet>);
        // One that would be taken ends above the head, which follows the flush while
        // the disk is pressed (ADR-0053 D1) and so comes past it.
        let mut in_memory = false;
        for f in self.live.files() {
            waits.note(f, || is_sealed(flush, f.id), || self.left_for(f));
            if wanted(f) {
                if below_head(f) {
                    any = true;
                    if self.copy_fits(f, projected) && fitting.is_none_or(|of| ahead(f, of)) {
                        fitting = Some(f);
                    }
                } else {
                    // The planted canary calls a file that the budget holds in memory nothing.
                    in_memory |= !cfg!(inf_canary_file_in_memory_called_nothing);
                }
            }
        }

        let waiting = waits.emptied > 0 || self.disk_admit.unlinking() > 0;
        // The planted canary takes one past the budget beside a file that a
        // landing gives back, so each landing finds one more file copied.
        let beside = !cfg!(inf_canary_pick_past_fit_beside_emptied) && (waiting || waits.origins);
        let taken = if self.disk_admit.device_full {
            // A copy needs room the device has not got.
            None
        } else if fitting.is_some() || beside {
            fitting
        } else if cfg!(inf_canary_pick_never_past_fit) || !any {
            // The planted canary never takes one past it, and stands still.
            None
        } else {
            // A ticket's cold record stays where it is, and its file with it:
            // copied past the budget, it would give nothing back.
            let held = self.files_with_tickets();
            let free = |f: &&FileLiveSet| candidate(f) && held.binary_search(&f.id).is_err();
            let files = self.live.files().iter().filter(free);
            files.reduce(|first, f| if ahead(f, first) { f } else { first })
        };
        // A commit seals the open file that a walk's reference may name, and none
        // names a byte above the walk's watermark (ADR-0247 D3): one that begins
        // there no landing brings within reach. The planted canary asks for one.
        let short = pressure && taken.is_none() && !in_memory;
        let open = if short { self.open_with_dead(flush, reach) } else { None };
        let flushed = self.space.flushed().to_raw();
        let unclaimed =
            open.filter(|&(base, _)| base >= flushed && !cfg!(inf_canary_unclaimed_file_asked));
        let landing = short && (waits.origins || (open.is_some() && unclaimed.is_none()));
        let past = taken.filter(|_| fitting.is_none()).map(|f| (f.id, f.copy_bytes()));
        let pick = match taken {
            Some(f) => Pick::Take(CompactCursor::of(f)),
            None if any || waiting || landing || unclaimed.is_some() => Pick::Waits,
            None if waits.ticket || waits.low || in_memory => Pick::Waits,
            None => self.pick_region(pressure),
        };
        // Its end is what a refused write needs, once no landing gives it bytes:
        // the flush seals the file for the need (ADR-0257 D4).
        let asks = self.disk_admit.refused() && !waiting && !landing;
        if let Some((_, end)) = unclaimed.filter(|_| asks) {
            self.leave_need(end);
        }
        if let Some((id, live)) = past {
            self.live.note_past(id, live);
        }
        self.note_waits(waits, landing);
        pick
    }

    /// Whether the disk budget holds what a copy of `f` adds to `projected`. The
    /// planted canary takes the first candidate whatever its copy adds.
    fn copy_fits(&self, f: &FileLiveSet, projected: Option<u64>) -> bool {
        cfg!(inf_canary_pick_ignores_budget)
            || projected
                .is_none_or(|used| used.saturating_add(f.copy_bytes()) <= self.disk_budget_bytes)
    }

    /// The picker's answer where no file and no landing gives a byte. An extent's
    /// unlink comes by itself. What died in the region comes with the region's
    /// seal, which a refused write alone asks for, by its need at the tail
    /// (ADR-0266 D6): the flush and the file's seal follow. No alarm beside either.
    fn pick_region(&mut self, pressure: bool) -> Pick {
        if self.extents.unlinks_owed() {
            return Pick::Waits;
        }
        // The planted canary leaves the region's dead bytes to a client's next
        // write, which is refused for them.
        if pressure && self.the_regions_dead_would_do() && !cfg!(inf_canary_region_never_cut) {
            self.leave_need(self.space.tail());
            return Pick::Waits;
        }
        if self.region_dead > 0 { Pick::Waits } else { Pick::Nothing }
    }

    /// What the picker may take under this `pressure`. A copy goes to the tail and
    /// moves the mutable region off its oldest records: for a few dead bytes that
    /// costs more than it gives, since the hot keys are then below the region and
    /// each write to one needs bytes where it needed none.
    fn reach(&self, pressure: bool) -> Reach {
        // A refused rewrite stands at the higher line: any dead byte is worth it.
        let refusal_alone = self.disk_admit.refused_add > 0
            && self.disk_admit.refused_rewrite == 0
            && !self.pressed_at(self.disk_admit.used)
            && self.disk_full().is_none();
        match pressure {
            false => Reach::Worth,
            // The planted canary copies a whole file for one dead byte.
            true if refusal_alone && !cfg!(inf_canary_refusal_takes_thin_files) => Reach::Paying,
            true => Reach::AnyDead,
        }
    }

    /// Where the last file that is not sealed yet and holds dead bytes within
    /// `reach` begins, and where its records end. Files are filed in order, so
    /// the last ones alone are not sealed.
    fn open_with_dead<F: SegmentFs>(
        &self,
        flush: &TierFlush<F>,
        reach: Reach,
    ) -> Option<(u64, LogicalAddr)> {
        let files = self.live.files().iter().rev();
        let mut open = files.take_while(|f| !is_sealed(flush, f.id)).filter(|f| reach.holds(f));
        let end = |f: &FileLiveSet| LogicalAddr::from_raw(f.base + f.data_len);
        open.next().map(|f| (f.base, end(f).expect("a filed address is 48-bit")))
    }

    /// What a pass over the files found that waits, for `INFO` and for the
    /// landing that is owed; whether one brings dead bytes within `reach`.
    fn note_waits(&mut self, waits: Waits, reach: bool) {
        self.disk_admit.waiting = self.disk_admit.unlinking() + waits.emptied;
        let (emptied, emptied_net) = (waits.emptied > 0, waits.emptied_net);
        self.found = Some(Found { emptied, emptied_net, reach });
    }

    /// Finalizes the recovered files observed empty by count: they need no
    /// scan, and their byte counters heal to exact on sight (bounded by the
    /// file count; control-plane work protecting an O(1) verdict). The picker's
    /// first step, so no scan is under way.
    fn finalize_empty_files(&mut self) {
        let empty = |f: &&FileLiveSet| f.is_dead() && !f.retiring && f.live_bytes() != Some(0);
        let heal: Vec<u32> = self.live.files().iter().filter(empty).map(|f| f.id).collect();
        for id in heal {
            self.live.finalize_scanned(id);
        }
        debug_assert!(
            self.live.coming_bytes() <= self.live.emptied_copies(),
            "no scan is under way, and bytes are awaited of a file that is not empty"
        );
    }

    /// Why the live record of `hash` at the cold `addr` may not move yet,
    /// `None` where it may. The one place that is decided: a move asks it, a
    /// promotion, and the picker of the record that a scan left, so whatever
    /// ends a deferral offers the file again, and nobody has to say that it
    /// did.
    pub(super) fn deferral(&self, hash: u64, addr: LogicalAddr) -> Option<Deferral> {
        if self.is_shadow_cold(addr) {
            return Some(Deferral::Ticket);
        }
        let chained = self.reloc_origins.get(&(hash, addr.to_raw()));
        let full = chained.is_some_and(|origins| origins.len() >= super::RELOC_ORIGIN_CAP);
        full.then_some(Deferral::Origins)
    }

    /// Why the record that the last scan of `file` left deferred still is,
    /// `None` where it no longer is one: until it goes the file cannot be
    /// emptied, whatever else moves.
    fn left_for(&self, file: &FileLiveSet) -> Option<Deferral> {
        let (hash, addr) = file.deferred?;
        self.index.contains_pair(hash, addr).then(|| self.deferral(hash, addr))?
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::cell::Cell;

    use inf_foundation::{KeyHasher, LogicalAddr};
    use inf_log::flush::TierFileMeta;
    use inf_log::fs::mem::MemFs;
    use inf_log::tier::SealReason;
    use inf_log::{LiveSetFileEntry, NsId, TierFlush, TierFlushConfig, TierIoMode};

    use super::{CompactionConfig, CompactionWork, TieredTable};
    use crate::address_space::AddressSpaceConfig;
    use crate::demote::DemotionConfig;
    use crate::instance::InstanceIssuer;
    use crate::record::{RecordKind, RecordSpec};
    use crate::tiered::TierFileBytes;

    pub(in crate::tiered) const PAGE: u64 = 4 << 10;

    thread_local! {
        /// Origin-map entries the covering swap's drain visited on this
        /// thread: the work of the swap's step, which a step must bound.
        pub(super) static DRAIN_VISITS: Cell<u64> = const { Cell::new(0) };
        /// Entries of the sealed catalog that a file's lookup compared on
        /// this thread.
        pub(super) static SEALED_COMPARES: Cell<u64> = const { Cell::new(0) };
    }

    /// One cold record: its key's hash, its address below the life origin
    /// and its image, as a verified cold read fetches it.
    pub(in crate::tiered) struct Cold {
        pub(in crate::tiered) hash: u64,
        pub(in crate::tiered) addr: LogicalAddr,
        pub(in crate::tiered) image: Vec<u8>,
    }

    /// Tier files of these lengths, end to end from address zero, sealed by an
    /// earlier life.
    fn recovered_files(lens: &[u64]) -> Vec<TierFileMeta> {
        let mut end = 0;
        (0..)
            .zip(lens)
            .map(|(id, &data_len)| {
                let base = LogicalAddr::from_raw(end).expect("48-bit");
                end += data_len;
                let path = format!("tier-{id:06}.itier").into();
                TierFileMeta { id, base, data_len, reason: SealReason::Capacity, path }
            })
            .collect()
    }

    /// A table at `budget` whose recovered tier file holds `records`
    /// one-byte strings back to back below the life origin, each indexed as
    /// the boot's checkpoint refs it.
    fn cold_table(budget: u64, records: u32) -> (TieredTable, Vec<Cold>) {
        cold_table_of(budget, &[&vec![1; records as usize]])
    }

    /// [`cold_table`] of one tier file a slice of `files`, one string a length
    /// in it. The checkpoint counted each file whole, so the measure is owed
    /// none (ADR-0058 A1.3).
    fn cold_table_of(budget: u64, files: &[&[usize]]) -> (TieredTable, Vec<Cold>) {
        let (mut table, cold) = cold_table_missing(budget, files, |_| false);
        let lens: Vec<(u32, u64)> =
            table.live_set().files().iter().map(|f| (f.id, f.data_len)).collect();
        for (file_id, data_len) in lens {
            let entry = LiveSetFileEntry { file_id, data_len, dead_bytes: 0, byte_exact: true };
            table.restore_live_entry(&entry);
        }
        (table, cold)
    }

    /// The same files with no entry of the checkpoint for any, which names no
    /// `missing` record, by its place among them all: dead bytes that nothing
    /// tells the boot of.
    pub(in crate::tiered) fn cold_table_missing(
        budget: u64,
        files: &[&[usize]],
        missing: impl Fn(usize) -> bool,
    ) -> (TieredTable, Vec<Cold>) {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let images: Vec<Vec<u8>> = (0..)
            .zip(files.concat())
            .map(|(index, len): (u32, usize)| {
                let key = format!("key-{index:06}");
                let spec = RecordSpec {
                    key: key.as_bytes(),
                    value: &vec![b'v'; len],
                    version: 1,
                    expire_at_ms: None,
                    kind: RecordKind::String { raw: true },
                };
                let mut image = vec![0; spec.encoded_len()];
                spec.write(&mut image);
                image
            })
            .collect();
        let cold_bytes: u64 = images.iter().map(|image| image.len() as u64).sum();
        let demote = DemotionConfig::for_budget(budget, PAGE);
        let config = AddressSpaceConfig {
            reserve_bytes: demote.ring_reserve_bytes().expect("a valid budget"),
            page_bytes: PAGE as usize,
            life_origin: LogicalAddr::from_raw(cold_bytes.next_multiple_of(PAGE)).expect("48-bit"),
        };
        let mut table = TieredTable::new(
            config,
            demote,
            images.len(),
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .expect("the ring reserves");
        let mut records = images.iter().map(|image| image.len() as u64);
        let lens: Vec<u64> =
            files.iter().map(|values| records.by_ref().take(values.len()).sum()).collect();
        table.seed_recovered_files(&recovered_files(&lens), 0);
        let mut at = 0;
        let cold = images
            .into_iter()
            .enumerate()
            .map(|(index, image)| {
                let hash = table.hash_key(TieredTable::decode_record(&image).key);
                let addr = LogicalAddr::from_raw(at).expect("48-bit");
                at += image.len() as u64;
                if !missing(index) {
                    table.replay_ref(hash, addr);
                }
                Cold { hash, addr, image }
            })
            .collect();
        (table, cold)
    }

    /// Offers each record twice, as two verified cold reads of its key: the
    /// second touch promotes it. Returns the promotions.
    fn promote_each(table: &mut TieredTable, cold: &[Cold]) -> usize {
        cold.iter()
            .filter(|record| {
                let first = table.try_promote(record.hash, record.addr, &record.image);
                first || table.try_promote(record.hash, record.addr, &record.image)
            })
            .count()
    }

    /// The origin map gains one key per record relocated since its covering
    /// swap, and nothing bounds the keys: 2,049 promotions at a 4 MiB
    /// `MEM-BUDGET` with no checkpoint leave 2,049, past the 2,048 keys of
    /// the band a 4 MiB table takes.
    #[test]
    #[ignore = "the relocation-origin map has no key cap, so each relocation since the covering \
                swap adds a key; red until the map takes the band of its table's budget, 2,048 \
                keys at 4 MiB, and a relocation past it defers, counted"]
    fn relocations_past_the_band_leave_the_origin_map_at_its_cap() {
        const BAND_KEYS: usize = 2_048;
        let (mut table, cold) = cold_table(4 << 20, 2_049);
        let promoted = promote_each(&mut table, &cold);
        assert!(promoted >= BAND_KEYS, "engagement: {promoted} of 2,049 records promoted");
        let keys = table.reloc_origin_keys();
        assert!(
            keys <= BAND_KEYS,
            "{keys} origin keys after {promoted} promotions with no covering swap: the map has \
             no key cap; the 4 MiB band holds {BAND_KEYS}"
        );
    }

    /// The covering swap drains the origin map in its commit step, one pass
    /// over every key: after 10^5 relocations a single `commit_retirement`
    /// visits 10^5 entries. A step visits at most 4,096 and leaves the rest
    /// to later turns. The table takes a 64 MiB budget, whose band holds
    /// more keys than one step may visit.
    #[test]
    #[ignore = "the covering swap drains the relocation-origin map in one pass over every key, \
                O(keys) in one step; red until the drain is a sliced sweep of at most 4,096 \
                entries a turn"]
    fn one_swap_step_visits_a_bounded_slice_of_the_origin_map() {
        const STEP_VISITS_MAX: u64 = 4_096;
        let (mut table, cold) = cold_table(64 << 20, 100_000);
        let promoted = promote_each(&mut table, &cold);
        let keys = table.reloc_origin_keys();
        assert!(
            keys as u64 > STEP_VISITS_MAX,
            "engagement: {keys} keys after {promoted} promotions"
        );
        let before = DRAIN_VISITS.with(Cell::get);
        let _retired = table.commit_retirement();
        let visits = DRAIN_VISITS.with(Cell::get) - before;
        assert!(
            visits <= STEP_VISITS_MAX,
            "one covering swap's step visited {visits} of {keys} origin entries; a step visits at \
             most {STEP_VISITS_MAX}"
        );
    }

    /// The pipeline that holds [`recovered_files`] as sealed ones: what a
    /// candidate is picked from.
    pub(in crate::tiered) fn recovered_flush(lens: &[u64]) -> TierFlush<MemFs> {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let config = TierFlushConfig {
            shard_dir: "/shard-0/ns-16".into(),
            cell: 0,
            ns: NsId(16),
            mode: TierIoMode::Buffered,
            file_capacity: 1 << 30,
            slice_bytes: PAGE,
            record_len_max: PAGE,
        };
        let next = u32::try_from(lens.len()).expect("fits");
        TierFlush::with_catalog(MemFs::new(), config, next, recovered_files(lens), &census)
    }

    /// A cold record longer than half the ring, which a boot under a lowered
    /// `MEM-BUDGET` leaves in its tier file: a read never promotes it, one of
    /// exactly half still moves, and the record keeps its address.
    #[test]
    fn a_cold_record_above_half_the_ring_is_not_promoted() {
        let half = 2 * PAGE as usize;
        let around = half - cold_table(3 * PAGE, 1).1[0].image.len() + 1;
        let (mut table, cold) = cold_table_of(3 * PAGE, &[&[around, around + 1]]);
        assert_eq!((table.record_len_max().bytes(), cold[0].image.len()), (half as u64, half));
        assert_eq!(promote_each(&mut table, &cold[1..]), 0);
        let skips = table.promotion_counters();
        assert_eq!((skips.skip_long, skips.skip_window), (1, 0), "a skip counted as its own");
        assert!(table.contains_pair(cold[1].hash, cold[1].addr), "the record stands where it was");
        assert_eq!(promote_each(&mut table, &cold[..1]), 1, "half the ring is placed");
    }

    /// Copy-forward meets the same record: it moves the file's others, leaves
    /// that one, and does not offer the file again while the record lives. Its
    /// death empties the file.
    #[test]
    fn copy_forward_leaves_a_record_above_half_the_ring_and_goes_on() {
        let (mut table, cold) = cold_table_of(3 * PAGE, &[&[1, 3 * PAGE as usize, 1]]);
        let bytes: Vec<u8> = cold.iter().flat_map(|record| record.image.clone()).collect();
        let len = bytes.len() as u64;
        let flush = recovered_flush(&[len]);
        table.set_compaction_config(CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 20 });

        let whole = CompactionWork::Read { file_id: 0, addr: LogicalAddr::ZERO, len };
        assert_eq!(table.compaction_work(&flush, false, 1 << 20), whole);
        let applied = table.compaction_apply(0, LogicalAddr::ZERO, &bytes);
        assert_eq!((applied.relocated, applied.kept, applied.consumed), (2, 1, len));
        assert!(!applied.file_scanned && !applied.stalled, "{applied:?}");
        assert!(table.contains_pair(cold[1].hash, cold[1].addr), "the record stands where it was");
        for pressure in [false, true] {
            let next = table.compaction_work(&flush, pressure, 1 << 20);
            assert_eq!(next, CompactionWork::Idle, "nothing in the file can move in this life");
        }

        table.delete(cold[1].hash, cold[1].addr, cold[1].image.len());
        assert_eq!(table.compaction_work(&flush, false, 1 << 20), CompactionWork::Idle);
        assert!(table.live_set().files()[0].is_dead(), "the file is the retirement's");
        assert_eq!(table.live_set().kept_files(), 0, "no long record holds it any more");
    }

    /// The bound of a move follows `MEM-BUDGET` without a restart: the ring
    /// stands, the window under the lowered budget need not hold what half the
    /// ring does, and a move that waits for it reads the record every turn.
    /// The budget raised again offers the file again, a scan under way too.
    #[test]
    fn a_move_asks_half_the_ring_of_the_budget_in_force() {
        let raised = DemotionConfig::for_budget(7 * PAGE, PAGE);
        let lowered = DemotionConfig::for_budget(3 * PAGE, PAGE);
        let (mut table, cold) = cold_table_of(7 * PAGE, &[&[1, 3 * PAGE as usize, 1]]);
        let bytes: Vec<u8> = cold.iter().flat_map(|record| record.image.clone()).collect();
        let (len, last) = (bytes.len() as u64, cold[2].addr);
        let flush = recovered_flush(&[len]);
        table.set_compaction_config(CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 20 });

        table.set_demotion(lowered).expect("a budget inside the ring");
        assert_eq!(promote_each(&mut table, &cold[1..2]), 0, "a read moves none either");
        let whole = CompactionWork::Read { file_id: 0, addr: LogicalAddr::ZERO, len };
        assert_eq!(table.compaction_work(&flush, false, 1 << 20), whole);
        let applied = table.compaction_apply(0, LogicalAddr::ZERO, &bytes);
        assert_eq!((applied.relocated, applied.kept, applied.stalled), (2, 1, false));
        assert_eq!(table.compaction_work(&flush, false, 1 << 20), CompactionWork::Idle);

        table.set_demotion(raised).expect("the ring's own budget");
        assert_eq!(table.compaction_work(&flush, false, 1 << 20), whole, "the file is offered");
        table.set_demotion(lowered).expect("a budget inside the ring");
        let front = usize::try_from(last.to_raw()).expect("fits");
        assert_eq!(table.compaction_apply(0, LogicalAddr::ZERO, &bytes[..front]).kept, 1);
        table.set_demotion(raised).expect("raised during the scan");
        assert_eq!(table.compaction_apply(0, last, &bytes[front..]).consumed, len - last.to_raw());
        assert_eq!(table.compaction_work(&flush, false, 1 << 20), whole, "and offered once more");
        // A scan that has kept nothing owes no second one.
        table.set_demotion(lowered).expect("a budget inside the ring");
        table.set_demotion(raised).expect("raised before the scan keeps a record");
        let applied = table.compaction_apply(0, LogicalAddr::ZERO, &bytes);
        assert_eq!((applied.relocated, applied.file_scanned), (1, true));
        let file = &table.live_set().files()[0];
        assert_eq!((file.dead_bytes, file.live_count), (file.data_len, 0), "its counts are final");
    }

    /// A scan that is to be made again leaves a record behind, whatever it copied:
    /// no landing gives those bytes back, and no rewrite is let in on them
    /// (ADR-0266 D2).
    #[test]
    fn a_scan_to_be_made_again_has_no_bytes_coming() {
        let (mut table, cold) = cold_table_of(7 * PAGE, &[&[1, 3 * PAGE as usize, 1]]);
        let bytes: Vec<u8> = cold.iter().flat_map(|record| record.image.clone()).collect();
        let flush = recovered_flush(&[bytes.len() as u64]);
        table.set_compaction_config(CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 20 });
        table.set_demotion(DemotionConfig::for_budget(3 * PAGE, PAGE)).expect("lowered");
        let work = table.compaction_work(&flush, false, 1 << 20);
        assert!(matches!(work, CompactionWork::Read { .. }), "engagement: {work:?}");
        let last = cold[2].addr;
        let (front, back) = bytes.split_at(usize::try_from(last.to_raw()).expect("fits"));
        assert_eq!(table.compaction_apply(0, LogicalAddr::ZERO, front).kept, 1);
        let copied = cold[0].image.len() as u64;
        assert_eq!(table.live_set().coming_bytes(), copied, "under way");
        table.set_demotion(DemotionConfig::for_budget(7 * PAGE, PAGE)).expect("raised");
        assert_eq!(table.compaction_apply(0, last, back).relocated, 1);
        assert_eq!(table.live_set().kept_files(), 0, "VACUOUS: nothing is to be made again");
        assert_eq!(table.live_set().coming_bytes(), 0, "PROMISED: what no landing gives back");
    }

    /// The bound alone decides which record is long, so a change of a setting
    /// that leaves it, or lowers it, moves no kept record: the file is not read
    /// again, and the operator still reads it as kept. A longer bound offers it.
    #[test]
    fn a_kept_file_is_offered_again_by_a_longer_bound_alone() {
        let budget = |pages: u64| DemotionConfig::for_budget(pages * PAGE, PAGE);
        let (mut table, cold) = cold_table_of(15 * PAGE, &[&[5 * PAGE as usize]]);
        let len = cold[0].image.len() as u64;
        let flush = recovered_flush(&[len]);
        table.set_compaction_config(CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 20 });
        table.set_demotion(budget(7)).expect("a budget inside the ring");
        let whole = CompactionWork::Read { file_id: 0, addr: LogicalAddr::ZERO, len };
        assert_eq!(table.compaction_work(&flush, false, 1 << 20), whole);
        assert_eq!(table.compaction_apply(0, LogicalAddr::ZERO, &cold[0].image).kept, 1);

        let same = DemotionConfig { mutable_permille: 1, ..budget(7) };
        for (what, demote) in [("same", same), ("a page less", budget(6)), ("half", budget(3))] {
            table.set_demotion(demote).expect("a budget inside the ring");
            assert_eq!(
                table.compaction_work(&flush, false, 1 << 20),
                CompactionWork::Idle,
                "{what}"
            );
            assert_eq!(table.live_set().kept_files(), 1, "{what}");
        }
        table.set_demotion(budget(15)).expect("the ring's own budget");
        assert_eq!(table.compaction_work(&flush, false, 1 << 20), whole, "it can move now");
    }

    /// The scan of one file takes many slices: what an early one left is
    /// still there at the last, which finds nothing long itself.
    #[test]
    fn a_long_record_of_an_early_slice_keeps_the_file_at_the_last() {
        let (mut table, cold) = cold_table_of(3 * PAGE, &[&[3 * PAGE as usize, 1, 1]]);
        let len: u64 = cold.iter().map(|record| record.image.len() as u64).sum();
        let flush = recovered_flush(&[len]);
        table.set_compaction_config(CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 20 });
        let first = table.compaction_work(&flush, false, 1 << 20);
        assert!(matches!(first, CompactionWork::Read { .. }), "engagement: {first:?}");
        for (record, kept) in cold.iter().zip([1, 0, 0]) {
            let applied = table.compaction_apply(0, record.addr, &record.image);
            assert_eq!((applied.kept, applied.file_scanned), (kept, false), "{}", record.addr);
        }
        assert!(table.contains_pair(cold[0].hash, cold[0].addr), "the record stands where it was");
        assert_eq!(table.live_set().kept_files(), 1);
        assert_eq!(table.compaction_work(&flush, false, 1 << 20), CompactionWork::Idle);
    }

    /// A 400 KiB record that a 1 MiB ring places, met by a life whose ring is
    /// 256 KiB: copy-forward moves the record beside it, and that one stays
    /// where it lies (ADR-0257 D1). A record of the bound itself moves in
    /// both, and one a byte longer than it in the first alone.
    #[test]
    fn copy_forward_in_a_quarter_of_the_ring_leaves_a_record_of_400_kib() {
        let overhead = cold_table(3 * PAGE, 1).1[0].image.len() - 1;
        let half = 128 << 10;
        let files: [&[usize]; 1] = [&[400 << 10, half - overhead, half + 1 - overhead]];
        for (ring, relocated, kept) in [(1u64 << 20, 3, 0u32), (1 << 18, 1, 2)] {
            let (mut table, cold) = cold_table_of(ring - PAGE, &files);
            assert_eq!(table.space().ring_bytes(), ring);
            let lens = [&cold[1], &cold[2]].map(|record| record.image.len());
            assert_eq!(lens, [half, half + 1]);
            let bytes: Vec<u8> = cold.iter().flat_map(|record| record.image.clone()).collect();
            let len = bytes.len() as u64;
            let config = CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 20 };
            table.set_compaction_config(config);
            let whole = CompactionWork::Read { file_id: 0, addr: LogicalAddr::ZERO, len };
            assert_eq!(table.compaction_work(&recovered_flush(&[len]), false, 1 << 20), whole);
            let applied = table.compaction_apply(0, LogicalAddr::ZERO, &bytes);
            assert_eq!((applied.relocated, applied.kept), (relocated, kept), "a {ring}-byte ring");
            assert!(!applied.stalled, "{applied:?}");
            assert_eq!(table.live_set().kept_files(), usize::from(kept > 0));
            for record in &cold {
                let stands = table.contains_pair(record.hash, record.addr);
                assert_eq!(stands, record.image.len() > half && kept > 0, "{}", record.addr);
            }
            assert_eq!(promote_each(&mut table, &cold), 0, "a read moves none of them either");
            assert_eq!(
                table.promotion_counters().skip_long,
                u64::from(kept),
                "each of them counted"
            );
        }
    }

    /// A namespace whose every write waited for a page holds a file a page
    /// (ADR-0257 D4). Its picker runs at each idle turn of the cell, beside
    /// every other namespace's: with nothing to move it asks the catalog of
    /// no file, and under pressure it searches it once for each file that has
    /// dead bytes, all of them here.
    #[test]
    fn the_picker_searches_the_catalog_of_ten_thousand_files() {
        const FILES: usize = 10_000;
        let files: Vec<&[usize]> = vec![&[1, 1, 1]; FILES];
        let (mut table, cold) = cold_table_of(63 * PAGE, &files);
        let len = 3 * cold[0].image.len() as u64;
        let flush = recovered_flush(&vec![len; FILES]);
        for record in cold.iter().step_by(3) {
            table.delete(record.hash, record.addr, record.image.len());
        }
        let turn = |table: &mut TieredTable, pressure: bool| {
            let before = SEALED_COMPARES.with(Cell::get);
            let work = table.compaction_work(&flush, pressure, len);
            (work, SEALED_COMPARES.with(Cell::get) - before)
        };
        assert_eq!(
            turn(&mut table, false),
            (CompactionWork::Idle, 0),
            "a third dead is below half"
        );
        let (work, compares) = turn(&mut table, true);
        assert!(matches!(work, CompactionWork::Read { .. }), "engagement: {work:?}");
        // One compare a halving, and the last one.
        let most = FILES as u64 * u64::from(FILES.ilog2() + 2);
        assert!(compares <= most, "{compares} compares in a turn over {FILES} files, not {most}");
    }

    /// A scan that left a deferred record is made again once something may have
    /// ended the deferral, here the covering swap, and not at the next turn: a
    /// file is read once, beside a long record too, and does not hide the file
    /// above it.
    #[test]
    fn a_file_left_for_a_deferral_is_read_once_a_covering_swap() {
        for (beside, kept) in [(1, 0), (3 * PAGE as usize, 1)] {
            let (mut table, cold) = cold_table_of(3 * PAGE, &[&[1, beside], &[1]]);
            let lens = [&cold[..2], &cold[2..]]
                .map(|file| file.iter().map(|record| record.image.len() as u64).sum());
            let bytes: Vec<u8> = cold.iter().flat_map(|record| record.image.clone()).collect();
            let flush = recovered_flush(&lens);
            let every = CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 20 };
            table.set_compaction_config(every);
            let deferred = (cold[0].hash, cold[0].addr.to_raw());
            table.reloc_origins.insert(deferred, vec![(1, 1), (2, 1), (3, 1)]);

            let reads = |table: &mut TieredTable| {
                let mut reads = Vec::new();
                for turn in 0..200 {
                    if let CompactionWork::Read { file_id, addr, len } =
                        table.compaction_work(&flush, turn % 2 == 1, 1 << 20)
                    {
                        reads.push(file_id);
                        let at = usize::try_from(addr.to_raw()).expect("fits");
                        table.compaction_apply(file_id, addr, &bytes[at..at + len as usize]);
                    }
                }
                reads
            };
            assert_eq!(reads(&mut table), [0, 1], "an idle cell reads each file once");
            // The file above is emptied, and waits for a landing under pressure.
            assert_eq!(table.compact_idle_pressure(), 0, "full of live data?");
            assert!(table.contains_pair(cold[0].hash, cold[0].addr), "VACUOUS: nothing deferred");
            table.begin_ckpt_walk(2);
            table.end_ckpt_walk();
            assert_eq!(table.commit_retirement(), [], "the swap drains the record's origins");
            assert_eq!(reads(&mut table), [0], "and its file is read again, once");
            assert!(!table.contains_pair(cold[0].hash, cold[0].addr), "the record moved");
            assert_eq!(table.live_set().kept_files(), kept);
        }
    }

    /// A file left for a deferred record is read again once that one is let
    /// go, in whatever way, and by nothing else: here its origins are drained,
    /// then it dies with its origins still listed. The file above, left for a
    /// record of its own, is read once.
    #[test]
    fn a_file_is_offered_again_by_the_record_it_was_left_for() {
        let (mut table, cold) = cold_table_of(3 * PAGE, &[&[1, 1, 1], &[1]]);
        let lens = [&cold[..3], &cold[3..]]
            .map(|file| file.iter().map(|record| record.image.len() as u64).sum());
        let bytes: Vec<u8> = cold.iter().flat_map(|record| record.image.clone()).collect();
        let flush = recovered_flush(&lens);
        table.set_compaction_config(CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 20 });
        for record in &cold {
            let full = vec![(0, 1); crate::tiered::RELOC_ORIGIN_CAP];
            table.reloc_origins.insert((record.hash, record.addr.to_raw()), full);
        }
        let reads = |table: &mut TieredTable, pressure: bool| {
            let mut reads = Vec::new();
            for _ in 0..10 {
                if let CompactionWork::Read { file_id, addr, len } =
                    table.compaction_work(&flush, pressure, 1 << 20)
                {
                    let at = usize::try_from(addr.to_raw()).expect("fits");
                    let chunk = &bytes[at..at + len as usize];
                    let applied = table.compaction_apply(file_id, addr, chunk);
                    reads.push((file_id, applied.relocated, applied.deferred));
                }
            }
            reads
        };
        assert_eq!(reads(&mut table, false), [(0, 0, 3), (1, 0, 1)]);
        table.reloc_origins.remove(&(cold[2].hash, cold[2].addr.to_raw()));
        assert_eq!(reads(&mut table, false), [(0, 1, 2)], "its last record moves");
        table.delete(cold[1].hash, cold[1].addr, cold[1].image.len());
        assert_eq!(reads(&mut table, true), [(0, 0, 1)], "a dead record holds its file");
        // The alarm is for a namespace short of disk with nothing to move: not
        // for an idle turn, a file under scan, or dead bytes that wait.
        assert_eq!(table.compact_idle_pressure(), 0);
    }

    /// The disk budget of the rows below, far above what their files hold.
    const BUDGET: u64 = 1 << 20;

    /// A cell's turns over [`cold_table_of`]'s files, `records` strings of one
    /// length each: `used` is what its plane says the tier files hold.
    struct Turns {
        table: TieredTable,
        cold: Vec<Cold>,
        flush: TierFlush<MemFs>,
        bytes: Vec<u8>,
        used: TierFileBytes,
    }

    impl Turns {
        /// `files` of four records, of which each names the first so many dead.
        fn over(files: &[usize]) -> Turns {
            Turns::of(4, files)
        }

        /// The same of files of `records` each.
        fn of(records: usize, files: &[usize]) -> Turns {
            let shape = vec![1; records];
            let shape: Vec<&[usize]> = vec![&shape; files.len()];
            let (mut table, cold) = cold_table_of(63 * PAGE, &shape);
            for (file, &dead) in cold.chunks(records).zip(files) {
                for record in &file[..dead] {
                    table.delete(record.hash, record.addr, record.image.len());
                }
            }
            table.set_disk_budget(BUDGET);
            let bytes = cold.iter().flat_map(|record| record.image.clone()).collect();
            let len = records as u64 * cold[0].image.len() as u64;
            let flush = recovered_flush(&vec![len; files.len()]);
            Turns { table, cold, flush, bytes, used: TierFileBytes::standing(BUDGET) }
        }

        fn record(&self) -> u64 {
            self.cold[0].image.len() as u64
        }

        /// One turn under pressure: the file it read whole, if any.
        fn turn(&mut self) -> Option<u32> {
            self.table.refresh_disk_admission(self.used);
            let work = self.table.compaction_work(&self.flush, true, 1 << 20);
            let CompactionWork::Read { file_id, addr, len } = work else { return None };
            let at = usize::try_from(addr.to_raw()).expect("fits");
            let chunk = &self.bytes[at..at + len as usize];
            assert_eq!(self.table.compaction_apply(file_id, addr, chunk).consumed, len);
            Some(file_id)
        }

        /// Ten turns with nothing to take, none of them for want of a dead byte.
        fn waits(&mut self) -> bool {
            let before = self.table.compact_idle_pressure();
            (0..10).all(|_| self.turn().is_none()) && self.table.compact_idle_pressure() == before
        }

        /// A checkpoint begun now lands. Returns the files it retired.
        fn land(&mut self, ckpt: u64) -> Vec<u32> {
            self.table.begin_ckpt_walk(ckpt);
            self.table.end_ckpt_walk();
            self.table.retire_scan(ckpt, &self.flush);
            let ids = self.table.commit_retirement();
            for &id in &ids {
                self.flush.detach_sealed(id).expect("a retired file is sealed");
            }
            ids
        }
    }

    /// A file is taken where its live bytes fit what the budget leaves, to the
    /// byte, in the order of its arm (ADR-0063 D3): the lowest at least half
    /// dead, the next where that one is too long, one below half after both.
    /// With no budget, or no usage known, any fits.
    #[test]
    fn a_file_is_taken_where_the_budget_holds_its_live_bytes() {
        // One, two, three and four of four records are live.
        let files = [1, 2, 3, 4];
        let taken = |room: u64| {
            let mut turns = Turns::over(&files);
            turns.used.used = BUDGET - room;
            turns.turn()
        };
        let record = Turns::over(&files).record();
        let half = [2 * record, 2 * record - 1, record, record - 1].map(taken);
        assert_eq!(half, [Some(1), Some(2), Some(2), None], "UNFIT: a copy the budget cannot hold");
        // What is still to be flushed goes to the disk too, ahead of the copy.
        let beside_unflushed = |short: u64| {
            let mut turns = Turns::over(&files);
            let hash = turns.table.hash_key(b"hot");
            turns.table.insert(b"hot", b"value", hash).expect("no usage is known yet");
            let space = turns.table.space();
            let unflushed = space.tail().to_raw() - space.flushed().to_raw();
            assert!(unflushed > 0, "VACUOUS: nothing is unflushed");
            turns.used.used = BUDGET - 2 * record - unflushed + short;
            turns.turn()
        };
        assert_eq!([0, 1].map(beside_unflushed), [Some(1), Some(2)], "UNFLUSHED: not counted");
        // Below half dead nothing is left to choose but the first file.
        let mut last = Turns::over(&[1, 4]);
        last.used.used = BUDGET - 3 * record;
        assert_eq!(last.turn(), Some(0));
        let mut unbounded = Turns::over(&files);
        unbounded.table.set_disk_budget(0);
        assert_eq!(unbounded.turn(), Some(1), "no budget");
        let mut unknown = Turns::over(&files);
        let work = unknown.table.compaction_work(&unknown.flush, true, 1 << 20);
        assert!(matches!(work, CompactionWork::Read { file_id: 1, .. }), "no usage yet: {work:?}");
    }

    /// Below half dead the file that holds the most dead for its length is
    /// taken, the lowest of two alike, whether the budget holds its copy or one
    /// is taken past it.
    #[test]
    fn below_half_dead_the_highest_ratio_is_taken() {
        for used in [0, BUDGET] {
            let mut turns = Turns::of(10, &[2, 4, 3, 4]);
            turns.used.used = used;
            assert_eq!(turns.turn(), Some(1), "at {used} bytes");
        }
    }

    /// Where no copy fits and nothing on the disk waits for a landing, one file
    /// is taken past the budget and no second beside it, until the landing
    /// gave its bytes back and the unlink is done (ADR-0063 D3).
    #[test]
    fn one_file_a_landing_is_taken_past_the_budget() {
        let mut turns = Turns::over(&[2, 2, 2]);
        let len = 4 * turns.record();
        for file in 0..3 {
            assert_eq!(turns.turn(), Some(file), "STANDSTILL: nothing fits and nothing waits");
            assert!(
                turns.waits(),
                "BESIDE: a file is emptied, and the next was taken past the budget"
            );
            assert_eq!(turns.table.disk_waiting_bytes(), len);
            assert_eq!(turns.land(u64::from(file) + 1), [file]);
            // Its job is out: the bytes are on the disk, and no file names them.
            turns.used.unlinking = len;
            assert!(turns.waits(), "UNLINK: a file's unlink is out, and the next was taken");
            assert_eq!(turns.table.disk_waiting_bytes(), len);
            turns.used.unlinking = 0;
        }
        assert_eq!((turns.turn(), turns.table.disk_waiting_bytes()), (None, 0));
        assert_eq!(turns.table.compact_idle_pressure(), 1, "nothing dead is left: the alarm");
    }

    /// A landing gives an emptied file up, and its bytes leave the disk at its unlink,
    /// some turns later. The rewrites' room falls at neither step, whichever half of
    /// their line binds (ADR-0266 D2): what a copy and its source both hold, or the disk's
    /// top beside a file taken past the budget. New settings between two turns read the
    /// same.
    #[test]
    fn no_room_of_the_rewrites_is_lost_between_a_landing_and_the_unlink() {
        // A file of 40 records, half of them dead, by the budget in records.
        for (what, budget, past) in [("a copy that fits", 64, 0), ("one past the budget", 52, 20)] {
            let mut turns = Turns::of(40, &[20]);
            let (record, len) = (turns.record(), 40 * turns.record());
            turns.used.used = len;
            turns.table.set_disk_budget(budget * record);
            assert_eq!(turns.turn(), Some(0), "VACUOUS: {what}: no copy");
            assert_eq!(turns.table.live.past_bytes(), past * record, "VACUOUS: {what}");
            let room = |table: &TieredTable| {
                table.disk_admit.headroom.expect("a budget") + table.disk_admit.rewrites_further
            };
            turns.table.refresh_disk_admission(turns.used);
            let copied = room(&turns.table);
            assert_eq!(turns.land(1), [0]);
            turns.table.set_disk_budget(budget * record);
            let landed = room(&turns.table);
            turns.used.unlinking = len;
            turns.table.refresh_disk_admission(turns.used);
            let unlinking = room(&turns.table);
            turns.used = TierFileBytes::standing(turns.used.used - len);
            turns.table.refresh_disk_admission(turns.used);
            let rooms = [copied, landed, unlinking, room(&turns.table)];
            assert!(rooms.is_sorted(), "READ TWICE: {what}: the file on its way out: {rooms:?}");
            assert_eq!(landed, unlinking, "{what}: the cell counts what the landing gave up");
            assert_eq!(turns.table.live.past_bytes(), 0, "{what}: the file has left the disk");
        }
    }

    /// A file that a scan left for a record at its cap of origins waits for a
    /// landing too: beside it none is taken past the budget.
    #[test]
    fn a_file_left_for_its_origins_waits_as_an_emptied_one_does() {
        let mut turns = Turns::over(&[2, 2]);
        let (hash, addr) = (turns.cold[2].hash, turns.cold[2].addr.to_raw());
        turns.table.reloc_origins.insert((hash, addr), vec![(1, 1), (2, 1), (3, 1)]);
        assert_eq!(turns.turn(), Some(0));
        assert!(turns.table.contains_pair(hash, turns.cold[2].addr), "VACUOUS: nothing deferred");
        assert!(turns.waits(), "BESIDE: a file waits for its origins, and the next was taken");
        assert_eq!(turns.land(2), [], "the swap drains the record's origins");
        assert_eq!([turns.turn(), turns.turn()], [Some(0), None], "and its file is emptied");
    }

    /// Such a file alone on the disk: what is dead in it comes with a landing, so the
    /// owner is not told that nothing is left to give.
    #[test]
    fn beside_a_file_left_for_its_origins_alone_no_alarm_is_raised() {
        let mut turns = Turns::over(&[2]);
        let (hash, addr) = (turns.cold[2].hash, turns.cold[2].addr.to_raw());
        turns.table.reloc_origins.insert((hash, addr), vec![(1, 1), (2, 1), (3, 1)]);
        assert_eq!(turns.turn(), Some(0));
        assert!(turns.waits(), "ALARM: a landing brings the dead bytes of the file");
    }

    /// Two files, each left for a ticket's record: neither has bytes coming, whichever
    /// was read last (ADR-0266 D2).
    #[test]
    fn no_file_that_a_scan_left_has_bytes_coming() {
        let mut turns = Turns::over(&[2, 2]);
        turns.ticket(2);
        turns.ticket(6);
        turns.used.used = BUDGET / 2;
        for file in 0..2 {
            assert_eq!(turns.turn(), Some(file));
            let left = &turns.cold[file as usize * 4 + 2];
            assert!(turns.table.contains_pair(left.hash, left.addr), "VACUOUS: no record left");
            assert_eq!(turns.table.live.coming_bytes(), 0, "PROMISED: what file {file} holds yet");
        }
    }

    /// A file that holds an open ticket's cold record would stay on the disk
    /// after its copy, so past the budget it is passed over; within it, it is
    /// taken in its order.
    #[test]
    fn a_file_under_a_ticket_is_not_taken_past_the_budget() {
        let mut turns = Turns::over(&[2, 2]);
        turns.ticket(2);
        assert_eq!(turns.turn(), Some(1), "TICKET: the file under it was taken past the budget");
        assert_eq!(turns.land(1), [1]);
        assert!(turns.waits(), "TICKET: the file under it was taken past the budget");
        turns.used.used = BUDGET / 2;
        assert_eq!(turns.turn(), Some(0), "within it the first is taken");

        // Two tickets, the first of which holds the file above.
        let mut turns = Turns::over(&[2, 2, 2]);
        turns.ticket(7);
        turns.ticket(2);
        assert_eq!(turns.turn(), Some(2), "TICKET: a file under one was taken past the budget");
    }

    /// A file left for a ticket's record alone waits for the ticket's end: it is
    /// no table with nothing dead, and the owner is not told so.
    #[test]
    fn a_file_left_for_a_ticket_waits_for_the_tickets_end() {
        let mut turns = Turns::over(&[2]);
        turns.ticket(2);
        turns.used.used = BUDGET / 2;
        assert_eq!(turns.turn(), Some(0));
        assert!(turns.table.contains_pair(turns.cold[2].hash, turns.cold[2].addr), "VACUOUS");
        assert!(turns.waits(), "ALARM: a file left for a ticket holds dead bytes");
    }

    impl Turns {
        /// The cold record `at` is an open ticket's: its key's winner is new.
        fn ticket(&mut self, at: usize) {
            let (hash, cold) = (self.cold[at].hash, self.cold[at].addr);
            self.table.set_disk_budget(0);
            let key = TieredTable::decode_record(&self.cold[at].image).key.to_vec();
            let winner = self.table.insert(&key, b"new", hash).expect("room");
            self.table.set_disk_budget(BUDGET);
            self.table.register_shadow(hash, cold, winner);
        }

        /// A write that the budget refuses.
        fn refuse_a_write(&mut self) {
            self.table.refresh_disk_admission(self.used);
            let hash = self.table.hash_key(b"refused");
            let refused = self.table.insert(b"refused", b"value", hash);
            assert!(refused.is_err(), "VACUOUS: a write was let in at the budget");
        }

        /// A write that the budget refuses, and the turn after it.
        fn refuse(&mut self) {
            self.refuse_a_write();
            assert_eq!(self.turn(), None);
        }

        /// The last file is the open one, which no seal has reached.
        fn open_last(&mut self) {
            let files = self.cold.len() / 4;
            self.flush = recovered_flush(&vec![4 * self.record(); files - 1]);
        }

        /// What a landing gives: a write stands refused, and reach alone.
        fn owed(&self) -> Option<(bool, bool)> {
            self.table.landing_owed().map(|owed| (owed.refused(), owed.reach_alone()))
        }
    }

    /// Under disk pressure a landing is owed for a file of which nothing is
    /// left alive, from the pass that finds it until the landing that takes it
    /// (ADR-0236 A2.1). It gives back what the file holds less what was copied
    /// out of it.
    #[test]
    fn a_landing_is_owed_for_an_emptied_file_until_it_lands() {
        for (dead, copied) in [(4, 0), (1, 3)] {
            let mut turns = Turns::over(&[dead]);
            let len = 4 * turns.record();
            let taken = (copied > 0).then_some(0);
            assert_eq!((turns.owed(), turns.turn()), (None, taken));
            assert!(turns.waits(), "{copied} records copied: the file waits");
            assert_eq!(turns.owed(), Some((false, false)), "with no write refused");
            assert_eq!(turns.table.emptied_net_bytes(), len - copied * turns.record());
            turns.refuse();
            assert_eq!(turns.owed(), Some((true, false)));
            assert_eq!(turns.land(1), [0]);
            assert_eq!((turns.owed(), turns.table.emptied_net_bytes()), (None, 0), "it landed");
            turns.used.unlinking = len;
            assert!(turns.waits(), "its unlink is out");
            assert_eq!(turns.owed(), None, "which no landing speeds up");
        }
        let mut turns = Turns::over(&[4]);
        turns.used.used = BUDGET / 8 * 7 - 1;
        assert_eq!((turns.turn(), turns.owed()), (None, None), "below pressure");
        turns.used.used += 1;
        assert_eq!((turns.turn(), turns.owed()), (None, Some((false, false))), "at it");
    }

    /// A file that dies while another is under scan is owed its landing before
    /// that scan ends: one that stands for want of room at the tail may last.
    #[test]
    fn a_landing_is_owed_for_a_file_that_dies_during_a_scan() {
        let mut turns = Turns::over(&[2, 0]);
        turns.table.refresh_disk_admission(turns.used);
        let scan = |turns: &mut Turns| {
            let work = turns.table.compaction_work(&turns.flush, true, 1);
            assert!(matches!(work, CompactionWork::Read { file_id: 0, .. }), "{work:?}");
        };
        scan(&mut turns);
        assert_eq!(turns.owed(), None);
        let hash = turns.table.hash_key(b"refused");
        turns.table.refresh_disk_admission(TierFileBytes::standing(BUDGET));
        assert!(turns.table.insert(b"refused", b"value", hash).is_err());
        scan(&mut turns);
        assert_eq!(turns.owed(), None, "the scan is what the refused write waits for");
        for record in &turns.cold[4..] {
            turns.table.delete(record.hash, record.addr, record.image.len());
        }
        scan(&mut turns);
        assert_eq!(turns.owed(), Some((true, false)), "file 1 waits beside the scan of file 0");
        let len = 4 * turns.record();
        assert_eq!([turns.table.disk_waiting_bytes(), turns.table.emptied_net_bytes()], [len; 2]);
    }

    /// The open file, of which nothing is left alive either, leaves the disk at
    /// no landing before its seal: it is no emptied file, whether the picker
    /// passes over the files or a scan is out.
    #[test]
    fn an_open_file_of_which_nothing_is_alive_is_not_emptied() {
        for files in [&[4, 4][..], &[2, 4, 4]] {
            let mut turns = Turns::over(files);
            turns.used.used = BUDGET / 8 * 7;
            turns.open_last();
            turns.table.refresh_disk_admission(turns.used);
            let work = turns.table.compaction_work(&turns.flush, true, 1);
            assert_eq!(work == CompactionWork::Idle, files.len() == 2, "{work:?}");
            assert_eq!(turns.table.disk_waiting_bytes(), 4 * turns.record(), "OPEN: {files:?}");
        }
    }

    /// What was copied is charged to the file it was copied out of: a landing
    /// gives back the rest of each.
    #[test]
    fn what_a_landing_gives_is_net_of_each_files_own_copies() {
        let mut turns = Turns::over(&[1, 2]);
        turns.used.used = BUDGET / 8 * 7;
        assert_eq!([turns.turn(), turns.turn(), turns.turn()], [Some(1), Some(0), None]);
        assert_eq!(turns.table.emptied_net_bytes(), (1 + 2) * turns.record());
    }

    /// A file that a boot found without a slot holds nothing alive, though no
    /// byte count says so: its count heals at the picker's pass, with no read,
    /// and not while a landing takes the file.
    #[test]
    fn a_recovered_file_without_a_slot_is_whole_dead_at_the_first_pass() {
        let boot = || {
            let mut turns = Turns::over(&[0, 0, 0]);
            for at in (0..4).chain(8..12) {
                let Cold { hash, addr, .. } = turns.cold[at];
                turns.table.replay_displace(hash, addr);
            }
            turns
        };
        let dead = |turns: &Turns| {
            let files = turns.table.live_set().files().iter();
            files.map(|file| file.dead_bytes).collect::<Vec<_>>()
        };
        let mut turns = boot();
        let len = 4 * turns.record();
        assert_eq!(dead(&turns), [32, 0, 32], "VACUOUS: the counts are the floor's");
        assert_eq!(turns.turn(), None);
        assert_eq!(dead(&turns), [len, 0, len], "one pass");
        assert!(turns.waits(), "both wait for a landing");

        let mut landing = boot();
        landing.table.begin_ckpt_walk(1);
        landing.table.end_ckpt_walk();
        assert_eq!(landing.table.retire_scan(1, &landing.flush), 2);
        assert_eq!(landing.turn(), None);
        assert_eq!(landing.table.commit_retirement(), [0, 2]);
    }

    /// A table whose every record is alive is owed nothing, though it refuses
    /// writes: a landing would image the cell and give nothing back.
    #[test]
    fn a_table_all_live_is_owed_no_landing_whatever_it_refuses() {
        let mut turns = Turns::over(&[0, 0]);
        turns.refuse_a_write();
        assert_eq!(turns.owed(), None, "FOR NOTHING: a landing for a refusal alone");
        assert_eq!((turns.turn(), turns.owed()), (None, None), "nor once the files were looked at");
        assert_eq!(turns.table.compact_idle_pressure(), 1, "the owner is told");
    }

    /// The open file's dead bytes come within compaction's reach at the
    /// landing that seals it, so they are owed one where a write stands refused
    /// and no sealed file is left to take.
    #[test]
    fn the_open_files_dead_bytes_are_owed_a_landing_once_nothing_else_is_left() {
        let mut turns = Turns::over(&[1, 2]);
        turns.open_last();
        turns.used.used = BUDGET;
        turns.refuse_a_write();
        assert_eq!((turns.turn(), turns.owed()), (Some(0), None), "a sealed file is taken first");
        assert_eq!((turns.turn(), turns.owed()), (None, Some((true, false))), "then it waits");
        assert_eq!(turns.land(1), [0]);
        assert!(turns.waits(), "the open file has a dead byte");
        assert_eq!(turns.owed(), Some((true, true)), "OPEN FILE: its dead bytes are not asked for");
        turns.table.disk_admit.forget_refused();
        assert_eq!(turns.owed(), None, "with no write refused the next one's bytes seal it");

        let mut live = Turns::over(&[0, 0]);
        live.open_last();
        live.refuse();
        assert_eq!(live.owed(), None, "an open file with nothing dead");

        // The sealed file below is left for records too long to move: no
        // landing brings its dead bytes nearer.
        for open in [false, true] {
            let mut kept = Turns::over(&[2, 0]);
            if open {
                kept.open_last();
            }
            kept.table.live.note_kept(0);
            kept.refuse();
            assert_eq!(kept.owed(), None, "KEPT: owed a landing, the last file open {open}");
        }
    }

    /// Where dead bytes are on their way no owner is told of a table full of live
    /// data, and the region with its hot keys is not cut: an extent's come with its
    /// unlink, an open file's with the landing that seals it, the region's own with
    /// the region (ADR-0266 D6).
    #[test]
    fn dead_bytes_on_their_way_raise_no_alarm_and_cut_no_region() {
        for (what, open, extent) in
            [("the region's", 0, false), ("an extent's", 0, true), ("an open file's", 1, false)]
        {
            let mut turns = Turns::over(&[0, open]);
            let hash = turns.table.hash_key(b"hot");
            let at = turns.table.insert(b"hot", b"value", hash).expect("no usage is known yet");
            turns.table.delete(hash, at, turns.table.record(at).encoded_len);
            if open > 0 {
                turns.open_last();
            }
            if extent {
                turns.table.extents.register(1, 7, 5_000);
                turns.table.extents.note_death(1);
            }
            turns.refuse_a_write();
            // A rewrite of 40 bytes, whose room is taken by the region's 16 dead ones
            // beside another's alone.
            let line = crate::limits::disk_rewrites_line_bytes(BUDGET);
            let beside = turns.table.disk_admit.used - BUDGET;
            let left = if open + usize::from(extent) > 0 { 40 } else { 0 };
            turns.used.used = line - beside - left;
            turns.table.disk_admit.forget_refused();
            turns.table.disk_admit.refused_rewrite = 40;
            assert!(turns.waits(), "ALARM beside {what}");
            assert_eq!(turns.table.the_regions_dead_would_do(), what != "the region's", "{what}");
            assert_eq!(turns.table.need_counters().left, 0, "CUT beside {what}");
        }
    }

    /// A refused rewrite stands at the higher line, where any dead byte is worth a
    /// copy; an add below the pressure's mark waits for a file that pays.
    #[test]
    fn a_refused_rewrite_takes_a_file_that_a_refused_add_leaves() {
        let taken = |rewrite| {
            let mut turns = Turns::of(16, &[1]);
            turns.used.used = BUDGET / 4 * 3;
            turns.table.refresh_disk_admission(turns.used);
            turns.table.disk_admit.refused_add = BUDGET / 100 * 22;
            turns.table.disk_admit.refused_rewrite = rewrite;
            turns.table.refresh_disk_admission(turns.used);
            let waits =
                (turns.table.disk_admit.refused_add, turns.table.disk_admit.refused_rewrite);
            assert_eq!(waits, (BUDGET / 100 * 22, rewrite), "VACUOUS: one is forgotten");
            turns.turn()
        };
        assert_eq!([0, BUDGET / 4].map(taken), [None, Some(0)]);
    }

    /// Pressure is seven eighths of the budget, or more; without one there is
    /// none.
    #[test]
    fn a_table_with_no_budget_is_under_no_pressure() {
        let mut turns = Turns::over(&[0]);
        let at = |turns: &Turns, used| turns.table.disk_pressure(used);
        assert!(at(&turns, BUDGET / 8 * 7) && !at(&turns, BUDGET / 8 * 7 - 1));
        turns.table.set_disk_budget(0);
        assert!(!at(&turns, 0) && !at(&turns, u64::from(u32::MAX)));
    }

    /// So are the dead bytes of a file left for a record at its cap of origins,
    /// which a landing drops.
    #[test]
    fn a_file_left_for_its_origins_is_owed_the_landing_that_drops_them() {
        let mut turns = Turns::over(&[2]);
        let (hash, addr) = (turns.cold[2].hash, turns.cold[2].addr.to_raw());
        turns.table.reloc_origins.insert((hash, addr), vec![(1, 1), (2, 1), (3, 1)]);
        assert_eq!((turns.turn(), turns.turn()), (Some(0), None));
        assert_eq!(turns.owed(), None, "no write is refused");
        turns.refuse();
        assert_eq!(turns.owed(), Some((true, true)), "ORIGINS: the file is not asked for");
        assert_eq!(turns.land(2), [], "the swap drains the record's origins");
        assert_eq!((turns.turn(), turns.turn()), (Some(0), None), "and its file is emptied");
        assert_eq!(turns.owed(), Some((true, false)));
    }

    /// Beside a write that is only remembered as refused, a file left for its
    /// origins or for a ticket is waited for, whatever is dead of it; then an
    /// eighth decides, as of any other. A scan lets no dead byte live again, so a
    /// file that paid once pays then too. One that 7/8 of the budget had it take
    /// for less does not, and no second landing is owed for it.
    #[test]
    fn an_eighth_decides_of_a_file_left_behind_once_its_wait_ends() {
        const SMALL: u64 = 100_000;
        // Of ten records: how many are dead, and whether the rest hold a ticket
        // each or are at their cap of origins.
        for (dead, ticket) in [(2, false), (2, true), (1, false)] {
            let mut turns = Turns::of(10, &[dead]);
            for at in dead..10 {
                let (hash, addr) = (turns.cold[at].hash, turns.cold[at].addr.to_raw());
                if ticket {
                    turns.ticket(at);
                } else {
                    let full = vec![(1, 1), (2, 1), (3, 1)];
                    turns.table.reloc_origins.insert((hash, addr), full);
                }
            }
            turns.table.set_disk_budget(SMALL);
            turns.used.used = SMALL / 8 * 7;
            assert_eq!(turns.turn(), Some(0), "at the mark any dead byte is taken");
            turns.used.used -= 500;
            turns.table.refresh_disk_admission(turns.used);
            let hash = turns.table.hash_key(b"refused");
            let taken = turns.table.insert(b"refused", &[b'v'; 8_000], hash);
            assert!(taken.is_err(), "VACUOUS: the write is let in");
            assert!(turns.waits(), "FORGOTTEN: {dead} dead, beside a file that is waited for");
            assert_eq!(turns.table.disk_full(), None, "VACUOUS: no byte fits");
            assert_eq!(turns.owed(), (!ticket).then_some((true, true)), "{dead} dead");
            if ticket {
                for at in dead..10 {
                    let Cold { hash, addr, image } = &turns.cold[at];
                    turns.table.resolve_shadow(*hash, *addr, image);
                }
            } else {
                assert_eq!(turns.land(2), [], "the swap drains the records' origins");
            }
            let pays = dead == 2;
            assert_eq!(turns.turn(), (pays && !ticket).then_some(0), "{dead} dead");
            assert_eq!(turns.table.compact_idle_pressure(), u64::from(!pays), "{dead} dead");
            let presses = turns.table.compaction_pressure(turns.used.used);
            assert_eq!(presses, pays, "{dead} dead: the write is remembered while a file pays");
            assert!(!pays || turns.waits(), "{dead} dead: the file is emptied");
            assert_eq!(turns.owed(), pays.then_some((true, false)), "{dead} dead");
        }
    }

    /// While the device's refusal stands no file is taken, whatever the budget:
    /// a copy needs room the device has not got.
    #[test]
    fn no_file_is_taken_while_the_devices_refusal_stands() {
        for budget in [0, BUDGET] {
            let mut turns = Turns::over(&[2]);
            turns.table.set_disk_budget(budget);
            turns.used.used = 0;
            turns.table.note_flush_device_full();
            assert!(turns.waits(), "taken with no room for its copy");
            turns.table.disk_admit.device_full = false;
            assert_eq!(turns.turn(), Some(0));
        }
    }

    /// The mark is the scanned file's own: the file above is offered next, and
    /// then neither.
    #[test]
    fn a_file_left_for_its_long_records_does_not_hide_the_next() {
        let long = 3 * PAGE as usize;
        let (mut table, cold) = cold_table_of(3 * PAGE, &[&[long], &[long]]);
        let len = cold[0].image.len() as u64;
        let flush = recovered_flush(&[len, len]);
        table.set_compaction_config(CompactionConfig { dead_ratio_pct: 0, slice_bytes: 1 << 20 });
        for (file_id, record) in (0..).zip(&cold) {
            let whole = CompactionWork::Read { file_id, addr: record.addr, len };
            assert_eq!(table.compaction_work(&flush, false, 1 << 20), whole);
            assert_eq!(table.compaction_apply(file_id, record.addr, &record.image).kept, 1);
            assert_eq!(table.live_set().kept_files(), file_id as usize + 1, "counted once a file");
        }
        assert_eq!(table.compaction_work(&flush, false, 1 << 20), CompactionWork::Idle);
    }
}
