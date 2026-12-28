//! Per-tier-file live-set counters (M4-S14, ADR-0058) — what compaction
//! needs to know about what is live where, kept **exact within a boot
//! life with zero scans**: dead bytes are attributed at the moment an
//! index slot repoints or deletes (the S06 hook — deaths always carry
//! their length, the caller's verified view), and chunks are charged to
//! their file as the flush files them (a chunk lands in exactly one
//! file — `TierFlush` seals *before* an overflowing range, never inside
//! one). All state is cell-local (L1); losing it loses no data — the
//! counters are a projection of index events (L2).
//!
//! Three attribution destinations, decided by two compares (ADR-0058
//! D2): a pre-life address lands in a **recovered** file (count + byte
//! lower bound), an address at or above the filed coverage buffers in
//! the **pending-span map** until its range files, and everything else
//! lands in a **this-life** file (byte-exact). Ring-top holes belong to
//! no file and never arrive here — gap seals close a file before the
//! hole, so files are hole-free and `live + dead = data_len` is a real
//! identity, not an approximation.
//!
//! Recovery (ADR-0058 D4 and A1): slot counts reconstruct exactly *during*
//! it: `replay_ref` increments on actual insert, `replay_displace`
//! decrements on actual removal. A recovered file is dead where no slot names
//! it, whatever its bytes say, so [`FileLiveSet::is_dead`] is sound at first
//! serve: it errs toward retention, never toward an unlink of a file in use.
//! The byte counters restore from the checkpoint's entries, which only ever
//! under-count dead. A record that replay takes has no length in the log, so
//! its file counts the shortest record there is for each: a floor that lets a
//! table under pressure see the file (A1.2). A file whose count is such a
//! bound is then read once, whole, and its dead bytes set (A1.4, [`measure`]).

mod measure;

use std::collections::BTreeMap;

use inf_foundation::LogicalAddr;
use inf_log::LiveSetFileEntry;
use inf_log::flush::TierFileMeta;

pub use measure::MeasureStats;
pub(crate) use measure::Measured;
use measure::{Measure, PassedOver};

/// The bytes of the shortest record there is: what one slot that replay took
/// proves dead, whatever its record's length was (ADR-0058 A1.2).
const SHORTEST_RECORD_BYTES: u64 = crate::record::HEADER_LEN as u64;

/// One tier file's live-set counters (ADR-0058 D1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileLiveSet {
    /// Tier file id (`tier-NNNNNN.itier`).
    pub id: u32,
    /// First logical address of the file's range.
    pub base: u64,
    /// Bytes filed so far (equals `TierFileMeta::data_len` once sealed;
    /// its footer's for a recovered file).
    pub data_len: u64,
    /// Bytes of records in `[base, base + data_len)` attributed dead at
    /// their repoint/delete moment. Exact when `byte_exact`; otherwise a
    /// lower bound (never an over-count — ADR-0058 D4).
    pub dead_bytes: u64,
    /// Bytes of the deaths a ticket's settle made under the walk that is out:
    /// `dead_bytes` takes them as it ends (ADR-0260 D9), so no live-set section
    /// holds one whose slot the same walk may have named.
    pub settled_bytes: u64,
    /// Index slots naming an address in this file's range. Maintained
    /// only for recovered files (this-life files answer by bytes);
    /// reconstructed exactly by recovery's ref-apply/displace-replay.
    pub live_count: u64,
    /// Slots of this file that the boot took with no length to charge: by a
    /// replayed marker, or by the settle of a reference (ADR-0174 D3 R3, R8).
    /// A 1 GiB file holds at most 2²⁷ records; past the integer it saturates,
    /// which only lowers the floor.
    taken: u32,
    /// Seeded from the boot catalog (true) vs created by this life's
    /// flush (false).
    pub recovered: bool,
    /// Whether `dead_bytes`, with the `settled_bytes` a walk holds back, is
    /// every dead byte of the file. So for a file of this life; for a recovered
    /// one where its entry said so and replay took no slot of it, or once it is
    /// measured or emptied (ADR-0058 A1.3, A1.4). Private: what an entry says of
    /// it is [`entry`](Self::entry)'s alone.
    byte_exact: bool,
    /// The measure asks nothing of the file for now (ADR-0058 A1.4).
    passed: PassedOver,
    /// The most recently **begun** checkpoint id at the last event that
    /// removed or repointed an index slot naming this file's range
    /// (M4-S15, ADR-0059 D3). A checkpoint whose id exceeds this stamp
    /// began after the last such removal, so its walk enumerated no slot
    /// naming this file and its `.ick` provably holds no reference into
    /// it — the "manifested-after-empty" half of the §3.1 deletion rule.
    pub unref_stamp: u64,
    /// Provisionally excluded from the manifest under construction
    /// (ADR-0059 D3): set by `retire_scan`, cleared by
    /// `abort_retirement` when the swap fails (the old unit still names
    /// the file), consumed by `commit_retirement` when it lands.
    pub retiring: bool,
    /// Copy-forward scanned the file and every live record left in it is too
    /// long to move under the settings in force: no scan moves one while they
    /// stand, so the file is no candidate. Their deaths empty it.
    pub kept: bool,
    /// Copy-forward scanned the file and left a live record in it that may not
    /// move yet: the last of them, by its hash and its address. The file is no
    /// candidate while that one is deferred, which the table is asked and no
    /// step has to tell: an empty file is all that a scan is for.
    pub deferred: Option<(u64, LogicalAddr)>,
    /// Bytes of the file's records that copy-forward moved to the tail in this
    /// life: a landing that takes the file gives back that much less.
    pub(crate) copied: u64,
    /// Those of `copied` that the file's landing gives back: all of them, or none
    /// once a scan left a live record behind, till another empties the file.
    coming: u64,
}

impl FileLiveSet {
    /// Whether the byte counters are exact, and no lower bound.
    #[must_use]
    pub fn is_byte_exact(&self) -> bool {
        self.byte_exact
    }

    /// Exact live bytes, when the byte counters are exact.
    #[must_use]
    pub fn live_bytes(&self) -> Option<u64> {
        self.byte_exact.then(|| self.copy_bytes())
    }

    /// What a copy of the file takes, at most: its bytes not counted dead. A
    /// corrupt image may count more dead than the file holds.
    pub(crate) fn copy_bytes(&self) -> u64 {
        self.data_len.saturating_sub(self.dead_bytes)
    }

    /// The §3.1 deletion precondition (`live(F) == 0`), sound in both
    /// arms (ADR-0058 A1.1): this-life files answer by exact bytes;
    /// recovered files answer by their slots, exact or not, so no error of a
    /// byte count frees a file that a slot names. Necessary, never
    /// sufficient — S15 additionally requires the manifested-after-empty
    /// checkpoint stamp and a drained read-pin count.
    #[must_use]
    pub fn is_dead(&self) -> bool {
        // The planted canary asks the bytes of an exact recovered file.
        let by_slots =
            self.recovered && !(cfg!(inf_canary_recovered_dead_by_bytes) && self.byte_exact);
        if by_slots { self.live_count == 0 } else { self.dead_bytes == self.data_len }
    }

    /// What a checkpoint's section says of the file: what it holds, and whether
    /// the next life may start from `dead_bytes` as every dead byte of it
    /// (ADR-0058 A1.3). Not where the walk holds a settle's bytes back (ADR-0260
    /// D9), nor where the image has no reference to what lies in the file: at or
    /// past the end of the walk's references, `refs_end`, or at one of its
    /// `winners`, ascending. The next life has such a record at another address:
    /// its place here is dead then, and no marker tells it.
    pub(crate) fn entry(&self, refs_end: u64, winners: &[u64]) -> LiveSetFileEntry {
        let end = self.base + self.data_len;
        let above = end > refs_end && !cfg!(inf_canary_entry_exact_over_watermark);
        let winner = winners.get(winners.partition_point(|&at| at < self.base));
        let imaged =
            winner.is_some_and(|&at| at < end) && !cfg!(inf_canary_entry_exact_over_winner);
        let settled = self.settled_bytes > 0 && !cfg!(inf_canary_entry_exact_over_settled);
        // The planted canary says it of a fully dead file alone, so each boot
        // reads every other file again.
        let unsaid = cfg!(inf_canary_entry_low_for_ever) && self.dead_bytes != self.data_len;
        LiveSetFileEntry {
            file_id: self.id,
            data_len: self.data_len,
            dead_bytes: self.dead_bytes,
            byte_exact: self.byte_exact && !(above || imaged || settled || unsaid),
        }
    }

    /// `len` more dead bytes. Of a file of this life no more than it holds; of a
    /// recovered one a corrupt image may tell too many, and the count ends at
    /// its length.
    fn add_dead(&mut self, len: u64) {
        self.dead_bytes += len;
        if self.recovered {
            self.dead_bytes = self.dead_bytes.min(self.data_len);
        }
        debug_assert!(self.dead_bytes <= self.data_len, "dead exceeds file bytes");
    }

    /// Raises `dead_bytes` to what the slots taken prove (ADR-0058 A1.2). The
    /// greater of the two bounds and never their sum: the file's checkpoint
    /// entry may hold a death whose marker replay reads again. No true file
    /// holds more slots than its bytes allow; one a corrupt image describes may,
    /// so the floor ends at the file's length.
    fn raise_to_floor(&mut self) {
        // The planted canary leaves the floor out: a file that replay took
        // records from counts nothing dead, and no pressure finds it.
        if cfg!(inf_canary_replay_floor_left_out) {
            return;
        }
        let floor = (u64::from(self.taken) * SHORTEST_RECORD_BYTES).min(self.data_len);
        self.dead_bytes = self.dead_bytes.max(floor);
    }
}

/// One tiered namespace's live-set bookkeeping on one cell (L1).
pub struct LiveSet {
    /// Address-ordered (equivalently: id-ordered — both monotone in
    /// flush order). One entry per tier file. A file seals at a ring wrap or at
    /// 1 GiB at the latest; a stalled tail allocation or a shutdown seals it
    /// sooner. With no `DISK-BUDGET`, the default, nothing bounds the count at
    /// write; a manifest that names more than 2²⁰ files of one namespace is
    /// refused at decode. A death finds its file by address, a checkpoint
    /// entry by id: a binary search either way.
    files: Vec<FileLiveSet>,
    /// Dead spans at or above `coverage_end` — records that died before
    /// their range filed. Keyed by span start; non-overlapping (a record
    /// dies once); adjacent-merged on insert. L5 term: bounded by the
    /// un-filed region's record count, merged in practice because deaths
    /// cluster in allocation order (disclosed, ADR-0058 D2).
    pending: BTreeMap<u64, u64>,
    /// The sum of every file's [`coming`](FileLiveSet::coming): what a copy and its
    /// source both hold until a landing (ADR-0266 D2).
    coming_bytes: u64,
    /// The file that compaction took past the budget last, with its live bytes as
    /// it was taken, until it has left the disk (ADR-0266 D2).
    past: Option<(u32, u64)>,
    /// Exclusive end of filed coverage: this life's origin at boot,
    /// advanced by every filed chunk and every hole the flush crosses, so it is
    /// never below the flushed watermark. Addresses at or above it cannot be
    /// in any file yet.
    coverage_end: u64,
    /// The most recently begun checkpoint's id (M4-S15, ADR-0059 D3):
    /// the value slot-removal events stamp their file with. Seeded with
    /// the manifested id at recovery; advanced by `note_ckpt_begun` at
    /// every walk begin. Zero before the first checkpoint of a fresh
    /// namespace — every id compares above it, which is correct (no walk
    /// exists whose refs could name anything).
    ckpt_begun: u64,
    /// The scan of a recovered file whose count is a lower bound, one at a time
    /// (ADR-0058 A1.4). Its file is one that waits for it: a slot names it still.
    measure: Option<Measure>,
    /// The last look for a file to measure found none. None comes to wait for
    /// one in a life but by a landing, which offers those passed over again.
    measured_all: bool,
    /// Bytes that the measures of this life read and counted, and the scans that
    /// did not agree with their file's slots.
    measured_bytes: u64,
    disagreed: u64,
    /// File ids [`restore_entry`](Self::restore_entry) read: the witness that an entry's
    /// file is searched for, never walked to (test-only; shipped code pays nothing).
    #[cfg(test)]
    id_reads: u64,
}

impl LiveSet {
    /// A fresh namespace's (empty) live set.
    #[must_use]
    pub fn new(life_origin: u64) -> LiveSet {
        LiveSet {
            files: Vec::new(),
            pending: BTreeMap::new(),
            coming_bytes: 0,
            past: None,
            coverage_end: life_origin,
            ckpt_begun: 0,
            measure: None,
            measured_all: false,
            measured_bytes: 0,
            disagreed: 0,
            #[cfg(test)]
            id_reads: 0,
        }
    }

    /// Seeds the recovered files from the manifested catalog (ADR-0058
    /// D4): counts start at zero and reconstruct during recovery; byte
    /// counters start at the sound floor and restore under the D5 rules
    /// when a live-set checkpoint section arrives. `boot_ckpt_id` is the
    /// manifested checkpoint's id — every recovered file's unref stamp
    /// starts there (ADR-0059 D3), so the first post-boot checkpoint
    /// (whose id is strictly higher) can already cover a file the replay
    /// left empty.
    ///
    /// # Panics
    /// Panics when the catalog is not ascending/non-overlapping or
    /// reaches past the new life's origin — manifest-decode invariants
    /// fed back, so a violation is a caller bug.
    pub fn seed_recovered(
        &mut self,
        catalog: &[TierFileMeta],
        life_origin: u64,
        boot_ckpt_id: u64,
    ) {
        assert!(self.files.is_empty(), "seed with files present");
        assert!(self.pending.is_empty(), "seed with pending files");
        for meta in catalog {
            let base = meta.base.to_raw();
            if let Some(last) = self.files.last() {
                assert!(base >= last.base + last.data_len, "catalog ranges must not overlap");
                debug_assert!(meta.id > last.id, "catalog ids ascend with their ranges");
            }
            assert!(base + meta.data_len <= life_origin, "a manifested file inside the new life");
            self.files.push(FileLiveSet {
                id: meta.id,
                base,
                data_len: meta.data_len,
                dead_bytes: 0,
                settled_bytes: 0,
                live_count: 0,
                taken: 0,
                recovered: true,
                byte_exact: false,
                passed: PassedOver::No,
                unref_stamp: boot_ckpt_id,
                retiring: false,
                kept: false,
                deferred: None,
                copied: 0,
                coming: 0,
            });
        }
        self.coverage_end = life_origin;
        self.ckpt_begun = boot_ckpt_id;
    }

    /// Restores one serialized byte-counter entry (ADR-0058 D5 as ADR-0247
    /// A1 has it; ADR-0174 R11). The entry applies only to a **recovered**
    /// file: an id this boot's own flush created (a demotion during image
    /// load reusing a dead-life id the unit did not name) restores nothing,
    /// since a file this boot wrote is byte-exact and no checkpoint entry
    /// writes its counters.
    ///
    /// The file may be longer than its entry: a walk writes the entry of a
    /// file still active, the pipeline files on, and the commit seals it
    /// whole. Every byte past the entry was filed after the walk's begin,
    /// so it lies at or above the walk's watermark: no ref of the image
    /// names it, replay appends its record again elsewhere, and it is dead
    /// from this life on. The entry's own deaths stand, so the sum is a
    /// lower bound and never an over-count. An entry longer than its file
    /// is no entry of this file and restores nothing, as does one naming no
    /// catalog file (a file the unit did not name).
    pub fn restore_entry(&mut self, entry: &LiveSetFileEntry) {
        // The planted canary breaks ADR-0174 R11: the `recovered` test
        // skipped, so an entry naming a boot file overwrites its counters.
        let unguarded = cfg!(inf_canary_replay_restore_unguarded);
        let found = self.files.binary_search_by_key(&entry.file_id, |file| {
            #[cfg(test)]
            {
                self.id_reads += 1;
            }
            file.id
        });
        let Ok(at) = found else { return };
        let file = &mut self.files[at];
        if !(file.recovered || unguarded) {
            return;
        }
        let Some(past_entry) = file.data_len.checked_sub(entry.data_len) else {
            return;
        };
        // The planted canary breaks ADR-0247 A1: an entry restores only onto
        // a file of its own length.
        if cfg!(inf_canary_live_entry_equal_only) && past_entry > 0 {
            return;
        }
        debug_assert!(entry.dead_bytes <= entry.data_len, "decoder audits dead ≤ len");
        file.dead_bytes = entry.dead_bytes + past_entry;
        // What replay takes has no length, in this order or the other. The
        // planted canary calls the count exact all the same.
        let whole = file.taken == 0 || cfg!(inf_canary_taken_called_exact);
        file.byte_exact = entry.byte_exact && whole;
        file.raise_to_floor();
    }

    /// Charges one filed chunk to its file (the `flush_slice` Records
    /// arm): extends the file's length and drains pending dead spans the
    /// chunk now covers. A span straddling the chunk end splits — legal,
    /// because a merged span is a union of whole records and a chunk end
    /// is a record boundary between two of them.
    ///
    /// # Panics
    /// Panics when the chunk is not contiguous with the file (mirrors
    /// `TierFlush::append_range`'s own contiguity contract).
    pub fn note_filed(&mut self, id: u32, base: u64, chunk_addr: u64, chunk_len: u64) {
        assert!(chunk_len > 0, "empty filed chunk");
        assert!(chunk_addr >= self.coverage_end, "chunk below filed coverage");
        match self.files.last_mut() {
            Some(last) if last.id == id => {
                assert_eq!(last.base + last.data_len, chunk_addr, "filed chunks are contiguous");
                last.data_len += chunk_len;
            }
            _ => {
                debug_assert!(
                    self.files.last().is_none_or(|last| id > last.id),
                    "file ids ascend in flush order"
                );
                assert_eq!(base, chunk_addr, "a new file starts at its first chunk");
                self.files.push(FileLiveSet {
                    id,
                    base,
                    data_len: chunk_len,
                    dead_bytes: 0,
                    settled_bytes: 0,
                    live_count: 0,
                    taken: 0,
                    recovered: false,
                    byte_exact: true,
                    passed: PassedOver::No,
                    unref_stamp: self.ckpt_begun,
                    retiring: false,
                    kept: false,
                    deferred: None,
                    copied: 0,
                    coming: 0,
                });
            }
        }
        self.coverage_end = chunk_addr + chunk_len;
        let drained = self.drain_pending_below(self.coverage_end);
        if drained > 0 {
            self.files.last_mut().expect("filed above").add_dead(drained);
        }
    }

    /// The flush crossed the hole that ends at `to`: no file holds its bytes and
    /// none will, so the next chunk begins behind it.
    pub(crate) fn note_gap_crossed(&mut self, to: u64) {
        debug_assert!(to > self.coverage_end, "a hole below the filed end");
        self.coverage_end = to;
    }

    /// Attributes one record death at the S06 hook moment (ADR-0058 D2).
    /// The routing: not-yet-filed addresses buffer as pending spans;
    /// filed addresses charge their containing file — and a recovered
    /// file's slot count decrements alongside (the death removed exactly
    /// one index slot naming this range).
    pub fn note_dead(&mut self, addr: u64, len: u64) {
        assert!(len > 0, "empty death");
        if addr >= self.coverage_end {
            self.insert_pending(addr, len);
            return;
        }
        if let Some(file) = self.note_slot_gone(addr, len) {
            file.add_dead(len);
        }
    }

    /// [`note_dead`](Self::note_dead) of a cold twin whose ticket settles while
    /// a checkpoint's walk is out: the slot's count and the file's stamp now, the
    /// bytes as the walk ends (ADR-0260 D9). No log record tells the next life
    /// of a settle, so one whose walk named the twin first settles it again and
    /// charges the bytes itself. No walk names an address that has not filed by
    /// reference, so such a death is [`note_dead`](Self::note_dead)'s.
    pub fn note_settled_under_walk(&mut self, addr: u64, len: u64) {
        if addr >= self.coverage_end {
            self.note_dead(addr, len);
        } else if let Some(file) = self.note_slot_gone(addr, len) {
            file.settled_bytes += len;
        }
    }

    /// The walk ended, landed or not: what settled under it is dead bytes now.
    pub fn end_walk(&mut self) {
        for file in &mut self.files {
            let settled = std::mem::take(&mut file.settled_bytes);
            file.add_dead(settled);
        }
    }

    /// One slot that named the filed record at `addr` is gone: its file, the
    /// slot uncounted where slots are counted, stamped, and the scan of the file
    /// told, which may be past the record (ADR-0058 A1.4).
    fn note_slot_gone(&mut self, addr: u64, len: u64) -> Option<&mut FileLiveSet> {
        let ckpt_begun = self.ckpt_begun;
        let Some(file) = self.position_of(addr, len).and_then(|at| self.files.get_mut(at)) else {
            // A death inside a ring-top hole or below the first
            // manifested file has no record to die — a caller bug, not
            // an operating condition.
            debug_assert!(false, "death at {addr} outside every file range");
            return None;
        };
        if file.recovered {
            debug_assert!(file.live_count > 0, "death in a file with no counted slots");
            file.live_count = file.live_count.saturating_sub(1);
            Measure::note_slot_gone(&mut self.measure, file, addr, len);
        }
        // The death removed/repointed an index slot naming this file —
        // stamp it (ADR-0059 D3). Drained pending spans deliberately do
        // not stamp: no walk can ever have emitted a ref into a range
        // that filed after its record died (the slot was image-class for
        // every walk that saw it).
        file.unref_stamp = ckpt_begun;
        Some(file)
    }

    /// Counts one applied checkpoint reference into its containing
    /// recovered file (recovery only — ADR-0058 D4; the caller's
    /// `(hash, addr)` idempotency guard already collapsed duplicates).
    /// Answers false, and counts nothing, where no file holds `addr`: a gap
    /// between the named files, so the checkpoint and the unit disagree.
    #[must_use]
    pub fn note_ref(&mut self, addr: u64) -> bool {
        let Some(file) = self.file_containing_mut(addr, 1) else { return false };
        debug_assert!(file.recovered, "refs name pre-life addresses only");
        file.live_count += 1;
        true
    }

    /// Uncounts one displaced pre-life slot (recovery replay —
    /// ADR-0058 D4; the caller verified the removal actually happened) and
    /// keeps the file's dead bytes at the floor its slots give (A1.2).
    pub fn note_displaced(&mut self, addr: u64) {
        let ckpt_begun = self.ckpt_begun;
        let Some(file) = self.file_containing_mut(addr, 1) else {
            debug_assert!(false, "displacement at {addr} outside every manifested file");
            return;
        };
        debug_assert!(file.live_count > 0, "displacement in a file with no counted slots");
        file.live_count = file.live_count.saturating_sub(1);
        file.unref_stamp = ckpt_begun;
        file.taken = file.taken.saturating_add(1);
        file.byte_exact &= cfg!(inf_canary_taken_called_exact);
        // The planted canary adds the shortest record a slot to what the
        // entry holds: a death told by both is counted twice.
        if cfg!(inf_canary_replay_floor_adds) {
            file.dead_bytes += SHORTEST_RECORD_BYTES;
        }
        file.raise_to_floor();
    }

    /// The per-file counters, address-ordered (S15's trigger input; the
    /// walk driver serializes these — `.ick` tag 0x04).
    #[must_use]
    pub fn files(&self) -> &[FileLiveSet] {
        &self.files
    }

    /// Pending (not-yet-filed) dead spans — observability for the L5
    /// disclosure; drains to zero whenever the flush catches up.
    #[must_use]
    pub fn pending_spans(&self) -> usize {
        self.pending.len()
    }

    /// Total pending dead bytes (the un-filed share of the space's
    /// per-life dead-byte aggregate).
    #[must_use]
    pub fn pending_dead_bytes(&self) -> u64 {
        self.pending.values().sum()
    }

    // ---- copy-forward retirement (M4-S15, ADR-0059) ----

    /// Records that checkpoint `ckpt_id` has begun its walk — the value
    /// subsequent slot-removals stamp their file with (D3). Ids never
    /// decrease (a retried publication may reuse the same id — its walk
    /// began later, but the equal stamp still blocks retirement at that
    /// id, which errs toward retention).
    pub fn note_ckpt_begun(&mut self, ckpt_id: u64) {
        debug_assert!(ckpt_id >= self.ckpt_begun, "checkpoint ids are monotone");
        self.ckpt_begun = ckpt_id;
    }

    /// Finalizes a file copy-forward has fully scanned (the ADR-0058
    /// obligation, discharged per ADR-0059 D4): every record was
    /// verified dead or relocated out, so `dead == len` is a theorem:
    /// asserted for a file of this life, assigned for a recovered one, whose
    /// count may be low though its entry called it exact (A1.3).
    ///
    /// # Panics
    /// Panics when the file is unknown or provably not empty — the scan
    /// completing with a live slot still naming the file is a programmer
    /// error, not an operating condition.
    pub fn finalize_scanned(&mut self, id: u32) {
        let file = self.files.iter_mut().find(|f| f.id == id).expect("finalize of unknown file");
        assert!(!file.retiring, "finalize of a retiring file");
        self.coming_bytes += file.copied - file.coming;
        file.coming = file.copied;
        if file.recovered {
            assert_eq!(file.live_count, 0, "scan complete but slots still name the file");
            file.dead_bytes = file.data_len;
            file.byte_exact = true;
        } else {
            assert_eq!(file.dead_bytes, file.data_len, "scan complete but bytes still live");
        }
    }

    /// Marks a scanned file whose remaining live records are too long to
    /// move ([`FileLiveSet::kept`]).
    pub(crate) fn note_kept(&mut self, id: u32) {
        for file in self.files.iter_mut().filter(|file| file.id == id) {
            file.kept = true;
        }
    }

    /// Marks a file whose scan left the deferred `record`, a hash and an
    /// address ([`FileLiveSet::deferred`]).
    pub(crate) fn note_deferred(&mut self, id: u32, record: (u64, LogicalAddr)) {
        for file in self.files.iter_mut().filter(|file| file.id == id) {
            file.deferred = Some(record);
        }
    }

    /// Counts `bytes` of file `id`'s records moved to the tail
    /// ([`FileLiveSet::copied`]).
    pub(crate) fn note_copied(&mut self, id: u32, bytes: u64) {
        if let Ok(at) = self.files.binary_search_by_key(&id, |file| file.id) {
            self.files[at].copied += bytes;
            self.files[at].coming += bytes;
            self.coming_bytes += bytes;
        }
    }

    /// The scan of file `id` left a live record behind, so no landing gives its
    /// bytes back yet: a rewrite let in on them would stand above the budget for as
    /// long as the record stays.
    pub(crate) fn note_left(&mut self, id: u32) {
        if let Ok(at) = self.files.binary_search_by_key(&id, |file| file.id) {
            self.coming_bytes -= std::mem::take(&mut self.files[at].coming);
        }
    }

    /// Bytes that a copy and its source both hold until a landing (ADR-0266 D2).
    #[must_use]
    pub(crate) fn coming_bytes(&self) -> u64 {
        self.coming_bytes
    }

    /// What was copied out of the files that hold nothing alive any more.
    pub(crate) fn emptied_copies(&self) -> u64 {
        self.files.iter().filter(|file| file.is_dead()).map(|file| file.copied).sum()
    }

    /// Compaction takes file `id` though the budget does not hold its `live` bytes.
    pub(crate) fn note_past(&mut self, id: u32, live: u64) {
        self.past = Some((id, live.max(self.past_bytes())));
    }

    /// The bytes of the files that the landing under way gives up.
    pub(crate) fn retiring_bytes(&self) -> u64 {
        self.files.iter().filter(|file| file.retiring).map(|file| file.data_len).sum()
    }

    /// Every file that a landing gave up has left the disk: what was taken past
    /// the budget stands above it no more, unless its file waits for a landing yet.
    pub(crate) fn note_unlinked(&mut self) {
        let files = &self.files;
        self.past = self.past.filter(|(id, _)| files.binary_search_by_key(id, |f| f.id).is_ok());
    }

    /// The live bytes of the file taken past the budget, 0 once it has left the disk.
    #[must_use]
    pub(crate) fn past_bytes(&self) -> u64 {
        self.past.map_or(0, |(_, live)| live)
    }

    /// What is still to be copied of file `id`, at most: its live bytes.
    #[must_use]
    pub(crate) fn left_to_copy(&self, id: u32) -> u64 {
        let at = self.files.binary_search_by_key(&id, |file| file.id);
        at.map_or(0, |at| self.files[at].copy_bytes())
    }

    /// Where the bytes that a file holds end, or the hole behind them that the flush
    /// has crossed: at or above it none has filed.
    #[must_use]
    pub fn filed_end(&self) -> u64 {
        self.coverage_end
    }

    /// Record bytes alive in all the files. One pass over them.
    #[must_use]
    pub(crate) fn filed_live_bytes(&self) -> u64 {
        self.files.iter().map(FileLiveSet::copy_bytes).sum()
    }

    /// Dead bytes in `[from, to)`, no file's yet: each span is looked at once, and
    /// one that crosses an edge counts by its part.
    #[must_use]
    pub(crate) fn pending_dead_in(&self, from: u64, to: u64) -> u64 {
        let first = self.pending.range(..from).next_back().map_or(from, |(&at, _)| at);
        let spans = self.pending.range(first..to);
        spans.map(|(&at, &len)| (at + len).min(to).saturating_sub(at.max(from))).sum()
    }

    /// Clears every [`kept`](FileLiveSet::kept) mark: the bound rose.
    pub(crate) fn clear_kept(&mut self) {
        for file in &mut self.files {
            file.kept = false;
        }
    }

    /// How many files a long record holds: tier files that carry the
    /// [`kept`](FileLiveSet::kept) mark and are not yet empty. One pass over
    /// the table, for `INFO`.
    #[must_use]
    pub fn kept_files(&self) -> usize {
        self.files.iter().filter(|file| file.kept && !file.is_dead()).count()
    }

    /// Marks retirable files as retiring for the manifest under
    /// construction (D3 phase 1): `is_dead` ∧ stamped before checkpoint
    /// `ckpt_id` began ∧ accepted by `eligible` (the caller's sealed-file
    /// check — the live set cannot see the flush catalog). Returns how
    /// many files newly entered the retiring state.
    pub fn retire_scan(&mut self, ckpt_id: u64, eligible: impl Fn(u32) -> bool) -> u32 {
        debug_assert!(ckpt_id >= self.ckpt_begun, "retire against a stale checkpoint id");
        let mut marked = 0u32;
        for file in &mut self.files {
            if !file.retiring && file.is_dead() && file.unref_stamp < ckpt_id && eligible(file.id) {
                file.retiring = true;
                marked += 1;
            }
        }
        marked
    }

    /// Whether a file is provisionally excluded from the manifest under
    /// construction (the `tier_manifest` skip predicate).
    #[must_use]
    pub fn is_retiring(&self, id: u32) -> bool {
        self.files.iter().any(|f| f.id == id && f.retiring)
    }

    /// The swap landed (D3 phase 3): retiring files leave the table —
    /// they are no longer trigger input, and the returned ids drive the
    /// catalog detach + the pin-gated unlink at the plane layer. A file that
    /// the measure passed over for its bad reads is offered to it again.
    pub fn commit_retirement(&mut self) -> Vec<u32> {
        self.offer_passed_over();
        let mut ids = Vec::new();
        let coming = &mut self.coming_bytes;
        self.files.retain(|file| {
            if file.retiring {
                ids.push(file.id);
                *coming -= file.coming;
            }
            !file.retiring
        });
        // The planted canary has the file's bytes off the disk at its landing.
        if cfg!(inf_canary_landing_ends_the_file) {
            self.note_unlinked();
        }
        ids
    }

    /// The swap failed as a counted abort (D3 phase 4): the old unit —
    /// which still names every retiring file — stays authoritative, so
    /// the marks clear and the files are re-offered at the next
    /// publication. Nothing was unlinked, nothing else mutated.
    pub fn abort_retirement(&mut self) {
        for file in &mut self.files {
            file.retiring = false;
        }
    }

    /// The cold floor (ADR-0059 D5): the lowest surviving file's base —
    /// no live address exists below it. Derived, never stored: the file
    /// table is the single source of truth, and the §3.2 watermark
    /// vocabulary stays four entries. Equals the filed-coverage end when
    /// no files survive (an empty tier's floor is wherever filing would
    /// resume).
    #[must_use]
    pub fn cold_floor(&self) -> u64 {
        self.files.first().map_or(self.coverage_end, |f| f.base)
    }

    /// The latest begun checkpoint id (the D3 stamp source; the D9
    /// origin map's drop threshold at a landed swap).
    #[must_use]
    pub(crate) fn ckpt_begun(&self) -> u64 {
        self.ckpt_begun
    }

    // ---- internals ----

    /// The file that holds the address `addr`, a binary search.
    pub(crate) fn file_containing(&self, addr: u64) -> Option<&FileLiveSet> {
        let idx = self.files.partition_point(|f| f.base + f.data_len <= addr);
        self.files.get(idx).filter(|f| f.base <= addr)
    }

    fn file_containing_mut(&mut self, addr: u64, len: u64) -> Option<&mut FileLiveSet> {
        let at = self.position_of(addr, len)?;
        self.files.get_mut(at)
    }

    /// Where the file of `[addr, addr + len)` is in the table.
    fn position_of(&self, addr: u64, len: u64) -> Option<usize> {
        let at = self.files.partition_point(|f| f.base + f.data_len <= addr);
        let file = self.files.get(at)?;
        // Whole-record containment: records never span files (§3.2 tier
        // format v1), so a straddling range is a caller bug.
        (addr >= file.base && addr + len <= file.base + file.data_len).then_some(at)
    }

    /// Inserts a dead span, merging with an adjacent predecessor and/or
    /// successor (spans never overlap — a record dies exactly once).
    fn insert_pending(&mut self, addr: u64, len: u64) {
        debug_assert!(
            self.pending.range(..=addr).next_back().is_none_or(|(&p, &pl)| p + pl <= addr),
            "overlapping dead spans (double death)"
        );
        debug_assert!(
            self.pending.range(addr..addr + len).next().is_none(),
            "overlapping dead spans (double death)"
        );
        let mut start = addr;
        let mut end = addr + len;
        if let Some((&p, &pl)) = self.pending.range(..addr).next_back()
            && p + pl == addr
        {
            self.pending.remove(&p);
            start = p;
        }
        if let Some(&sl) = self.pending.get(&end) {
            self.pending.remove(&end);
            end += sl;
        }
        self.pending.insert(start, end - start);
    }

    /// Removes and sums pending span bytes strictly below `end`,
    /// splitting a span that crosses it.
    fn drain_pending_below(&mut self, end: u64) -> u64 {
        let mut drained = 0u64;
        while let Some((&start, &len)) = self.pending.first_key_value() {
            if start >= end {
                break;
            }
            self.pending.remove(&start);
            if start + len <= end {
                drained += len;
            } else {
                drained += end - start;
                self.pending.insert(end, start + len - end);
                break;
            }
        }
        drained
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use inf_foundation::LogicalAddr;
    use inf_log::tier::SealReason;

    use super::*;

    fn meta(id: u32, base: u64, len: u64) -> TierFileMeta {
        TierFileMeta {
            id,
            base: LogicalAddr::from_raw(base).expect("48-bit"),
            data_len: len,
            reason: SealReason::Capacity,
            path: PathBuf::from(format!("tier-{id:06}.itier")),
        }
    }

    /// A twin not filed is in no walk's references: settled under one it
    /// waits for its file as any death does, and is charged as that files.
    #[test]
    fn a_settle_ahead_of_its_file_is_charged_at_the_filing() {
        let mut live = LiveSet::new(0);
        live.note_settled_under_walk(100, 50);
        assert_eq!(live.pending_dead_bytes(), 50);
        live.note_filed(0, 0, 0, 450);
        assert_eq!((live.files()[0].dead_bytes, live.pending_dead_bytes()), (50, 0));
    }

    /// Filing charges chunks to files, drains pending spans (splitting
    /// at chunk ends), and keeps `dead ≤ len` per file.
    #[test]
    fn filing_drains_pending_spans_with_splits() {
        let mut live = LiveSet::new(0);
        // Deaths before anything filed: three spans, two adjacent (merge).
        live.note_dead(100, 50);
        live.note_dead(150, 30); // merges with [100,150)
        live.note_dead(400, 100);
        assert_eq!(live.pending_spans(), 2);
        assert_eq!(live.pending_dead_bytes(), 180);
        // File 0 covers [0, 450): drains the merged span whole and
        // splits [400, 500) at the chunk end.
        live.note_filed(0, 0, 0, 450);
        assert_eq!(live.files()[0].dead_bytes, 80 + 50);
        assert_eq!(live.pending_dead_bytes(), 50, "the split remainder stays pending");
        // The next chunk (same file) drains the remainder.
        live.note_filed(0, 0, 450, 150);
        assert_eq!(live.files()[0].dead_bytes, 180);
        assert_eq!(live.pending_spans(), 0);
        assert_eq!(live.files()[0].data_len, 600);
        assert!(live.files()[0].byte_exact);
        // A death at a filed address charges the file directly.
        live.note_dead(200, 100);
        assert_eq!(live.files()[0].dead_bytes, 280);
        // A second file after a gap (hole): base = its first chunk.
        live.note_filed(1, 1000, 1000, 200);
        assert_eq!(live.files().len(), 2);
        assert_eq!(live.files()[1].base, 1000);
        // Fully-dead this-life file: the deletion predicate flips.
        live.note_dead(1000, 200);
        assert!(live.files()[1].is_dead());
        assert!(!live.files()[0].is_dead());
        assert_eq!(live.files()[0].live_bytes(), Some(600 - 280));
    }

    /// Deaths that touch are one span, which may lie over both ends of what is
    /// asked: each end takes its part, and no span is missed for beginning ahead of
    /// the first.
    #[test]
    fn the_dead_bytes_of_a_range_take_a_span_by_its_part() {
        let mut live = LiveSet::new(0);
        for at in [100, 150, 200] {
            live.note_dead(at, 50);
        }
        live.note_dead(400, 10);
        assert_eq!(live.pending_spans(), 2, "VACUOUS: no span crosses an edge");
        let asked = [(120, 230), (0, 100), (0, 101), (249, 400), (250, 401), (0, u64::MAX)];
        let dead = asked.map(|(from, to)| live.pending_dead_in(from, to));
        assert_eq!(dead, [110, 0, 1, 1, 1, 160]);
    }

    /// What a copy and its source both hold is on its way back once the scan leaves
    /// no record behind. One that does gives nothing back at a landing, whatever it
    /// copied, until a later scan empties the file: then all that was copied counts
    /// (ADR-0266 D2).
    #[test]
    fn a_scan_that_leaves_a_record_has_no_bytes_coming() {
        let mut live = LiveSet::new(0);
        live.note_filed(0, 0, 0, 400);
        live.note_dead(0, 100);
        live.note_copied(0, 100);
        assert_eq!(live.coming_bytes(), 100, "under way");
        live.note_left(0);
        assert_eq!(live.coming_bytes(), 0, "PROMISED: what no landing gives back");
        live.note_copied(0, 50);
        assert_eq!(live.coming_bytes(), 50);
        live.note_dead(100, 300);
        live.finalize_scanned(0);
        assert_eq!(live.coming_bytes(), 150, "all that both hold");
        // One left behind keeps its copy on the disk beside the next taken past.
        live.note_past(0, 500);
        live.note_past(1, 300);
        assert_eq!(live.past_bytes(), 500);
        // A landing gives back what its own files hold.
        live.files[0].retiring = true;
        assert_eq!(live.commit_retirement(), [0]);
        assert_eq!((live.coming_bytes(), live.past_bytes()), (0, 500));
    }

    /// Recovered files count slots: refs in, displacements/deaths out;
    /// bytes restore only under the D5 length-match rule.
    #[test]
    fn recovered_files_count_slots_and_clamp_restores() {
        let mut live = LiveSet::new(10_000);
        live.seed_recovered(&[meta(0, 0, 4096), meta(1, 4096, 2048)], 10_000, 7);
        // Restore: file 0 matches its own length; file 1's entry is
        // longer than the file, so it is no entry of it → floor.
        live.restore_entry(&LiveSetFileEntry {
            file_id: 0,
            data_len: 4096,
            dead_bytes: 1000,
            byte_exact: true,
        });
        live.restore_entry(&LiveSetFileEntry {
            file_id: 1,
            data_len: 3000,
            dead_bytes: 2900,
            byte_exact: true,
        });
        // An entry for a file the manifest never named: ignored.
        live.restore_entry(&LiveSetFileEntry {
            file_id: 9,
            data_len: 64,
            dead_bytes: 0,
            byte_exact: true,
        });
        assert_eq!(live.files()[0].dead_bytes, 1000);
        assert!(live.files()[0].byte_exact, "the entry said every dead byte");
        assert_eq!(live.files()[1].dead_bytes, 0, "an entry longer than its file is the floor");
        // Counts: three refs into file 0, one into file 1.
        for addr in [0, 512, 2048, 4096] {
            assert!(live.note_ref(addr), "a named file holds {addr}");
        }
        assert_eq!(live.files()[0].live_count, 3);
        assert_eq!(live.files()[1].live_count, 1);
        // Replay displaces one; a post-recovery cold death takes another.
        live.note_displaced(512);
        assert!(!live.files()[0].byte_exact, "TAKEN: the record's length is not known");
        live.restore_entry(&LiveSetFileEntry {
            file_id: 0,
            data_len: 4096,
            dead_bytes: 1000,
            byte_exact: true,
        });
        assert!(!live.files()[0].byte_exact, "TAKEN: nor by an entry that comes after it");
        live.note_dead(0, 96);
        assert_eq!(live.files()[0].live_count, 1);
        assert_eq!(live.files()[0].dead_bytes, 1096);
        assert!(!live.files()[0].is_dead(), "one counted slot keeps it alive");
        live.note_dead(2048, 128);
        assert!(live.files()[0].is_dead(), "count-dead, even though bytes are a lower bound");
        assert!(!live.files()[1].is_dead());
    }

    /// The ADR-0059 D3 retirement lifecycle: stamps gate on the covering
    /// checkpoint, aborts roll back, commits remove — and the cold floor
    /// advances only when the lowest file actually leaves.
    #[test]
    fn retirement_gates_on_the_covering_checkpoint_stamp() {
        let mut live = LiveSet::new(0);
        live.note_filed(0, 0, 0, 400);
        live.note_filed(1, 400, 400, 300);
        assert_eq!(live.cold_floor(), 0);
        // Checkpoint 1 begins; file 0 empties during its walk — the
        // stamp equals the in-flight id, so checkpoint 1 cannot cover it.
        live.note_ckpt_begun(1);
        live.note_dead(0, 400);
        assert!(live.files()[0].is_dead());
        assert_eq!(live.retire_scan(1, |_| true), 0, "emptied mid-walk: not coverable by 1");
        // Checkpoint 2 began after the last removal: retirable now.
        live.note_ckpt_begun(2);
        assert_eq!(live.retire_scan(2, |_| true), 1);
        assert!(live.is_retiring(0));
        // The swap fails: the mark rolls back, nothing else changed.
        live.abort_retirement();
        assert!(!live.is_retiring(0));
        assert_eq!(live.files().len(), 2);
        // Re-offered and landed at the next publication.
        assert_eq!(live.retire_scan(2, |_| true), 1);
        assert_eq!(live.commit_retirement(), vec![0]);
        assert_eq!(live.files().len(), 1);
        assert_eq!(live.cold_floor(), 400, "the floor advanced over the retired file");
        // The sealed-eligibility hook is honored (an unsealed file —
        // e.g. the active one — never retires even when dead).
        live.note_dead(400, 300);
        live.note_ckpt_begun(3);
        assert_eq!(live.retire_scan(3, |_| false), 0);
    }

    /// The ADR-0059 D4 finalization: a fully-scanned recovered file's
    /// lower bound heals to exact; a byte-exact file asserts instead.
    #[test]
    fn finalize_scanned_heals_the_recovered_lower_bound() {
        let mut live = LiveSet::new(10_000);
        live.seed_recovered(&[meta(0, 0, 4096)], 10_000, 3);
        assert!(live.note_ref(0) && live.note_ref(1024), "a named file holds each");
        // Copy-forward relocates both live records (deaths route here),
        // leaving the byte counters a lower bound (0 restored + 2 exact).
        live.note_dead(0, 512);
        live.note_dead(1024, 512);
        assert!(live.files()[0].is_dead());
        assert!(!live.files()[0].byte_exact);
        assert_eq!(live.files()[0].dead_bytes, 1024, "a lower bound before finalization");
        live.finalize_scanned(0);
        let file = &live.files()[0];
        assert!(file.byte_exact);
        assert_eq!(file.dead_bytes, file.data_len);
        assert_eq!(file.live_bytes(), Some(0));
    }

    /// An entry that says every byte is dead restores just that.
    #[test]
    fn fully_dead_files_restore_byte_exact() {
        let mut live = LiveSet::new(1 << 20);
        live.seed_recovered(&[meta(3, 0, 512)], 1 << 20, 7);
        live.restore_entry(&LiveSetFileEntry {
            file_id: 3,
            data_len: 512,
            dead_bytes: 512,
            byte_exact: true,
        });
        let file = &live.files()[0];
        assert!(file.byte_exact && file.is_dead());
        assert_eq!(file.live_bytes(), Some(0));
    }

    /// ADR-0058 A1.2: a slot that replay takes has no length, so its file
    /// counts the shortest record for it. The entry may hold the same death, in
    /// either order: the greater stands and never the sum. A death with its
    /// length adds to either; a file nobody took from keeps its entry.
    #[test]
    fn a_slot_that_replay_took_counts_the_shortest_record() {
        const TAKEN: u64 = 3;
        const FLOOR: u64 = TAKEN * SHORTEST_RECORD_BYTES;
        for entry_dead in [0, FLOOR - 1, FLOOR, FLOOR + 1] {
            for entry_first in [true, false] {
                let mut live = LiveSet::new(8192);
                live.seed_recovered(&[meta(0, 0, 4096), meta(1, 4096, 4096)], 8192, 7);
                for at in 0..=TAKEN {
                    assert!(live.note_ref(at * 512) && live.note_ref(4096 + at * 512));
                }
                let entry = LiveSetFileEntry {
                    file_id: 0,
                    data_len: 4096,
                    dead_bytes: entry_dead,
                    byte_exact: false,
                };
                if entry_first {
                    live.restore_entry(&entry);
                }
                for at in 0..TAKEN {
                    live.note_displaced(at * 512);
                }
                if !entry_first {
                    assert_eq!(live.files()[0].dead_bytes, FLOOR, "with no entry yet");
                    live.restore_entry(&entry);
                }
                let taken = entry_dead.max(FLOOR);
                assert_eq!(live.files()[0].dead_bytes, taken, "entry {entry_dead}, {entry_first}");
                assert_eq!(live.files()[1].dead_bytes, 0, "nobody took from it");
                assert!(!live.files()[0].is_dead(), "a slot names it still");
                live.note_dead(TAKEN * 512, 200);
                assert_eq!(live.files()[0].dead_bytes, taken + 200, "its length is known");
            }
        }
    }

    /// A corrupt image names places inside records, so replay takes more slots
    /// than the file has room for: the floor ends at the file's length.
    #[test]
    fn a_floor_ends_at_its_files_length() {
        let mut live = LiveSet::new(4096);
        live.seed_recovered(&[meta(0, 0, 3 * SHORTEST_RECORD_BYTES - 1)], 4096, 7);
        for addr in 0..4 {
            assert!(live.note_ref(addr), "a named file holds {addr}");
        }
        for (taken, floor) in [(1, 8), (2, 16), (3, 23), (4, 23)] {
            live.note_displaced(taken - 1);
            assert_eq!(live.files()[0].dead_bytes, floor, "{taken} slots taken");
        }
    }

    /// ADR-0247 A1: a file sealed longer than its entry restores the
    /// entry's deaths and every byte past the entry, which is dead: the count is
    /// exact where the entry's was (ADR-0058 A1.3).
    #[test]
    fn a_file_longer_than_its_entry_restores_the_entry_and_the_bytes_past_it() {
        let mut live = LiveSet::new(1 << 20);
        live.seed_recovered(
            &[meta(0, 0, 4096), meta(1, 4096, 2048), meta(2, 6144, 1024)],
            1 << 20,
            7,
        );
        live.restore_entry(&LiveSetFileEntry {
            file_id: 0,
            data_len: 3000,
            dead_bytes: 1000,
            byte_exact: true,
        });
        live.restore_entry(&LiveSetFileEntry {
            file_id: 1,
            data_len: 512,
            dead_bytes: 512,
            byte_exact: true,
        });
        live.restore_entry(&LiveSetFileEntry {
            file_id: 2,
            data_len: 1024,
            dead_bytes: 1024,
            byte_exact: false,
        });
        assert!(live.note_ref(64), "a named file holds it");
        let partly = &live.files()[0];
        assert_eq!(partly.dead_bytes, 1000 + (4096 - 3000));
        assert!(partly.byte_exact && !partly.is_dead(), "no byte is dead that is not counted");
        let wholly = &live.files()[1];
        assert_eq!(wholly.dead_bytes, 2048);
        assert!(wholly.byte_exact && wholly.is_dead(), "nothing live below the entry's end");
        assert!(!live.files()[2].byte_exact, "an entry that was a bound restores a bound");
    }

    /// An address lies in the file whose range holds it, its first byte and its
    /// last, and in none between two files that a landing left apart.
    #[test]
    fn an_address_lies_in_one_file_or_in_none() {
        let mut live = LiveSet::new(10_000);
        live.seed_recovered(&[meta(3, 100, 50), meta(4, 150, 50), meta(9, 400, 1)], 10_000, 1);
        for (addr, file) in [
            (99, None),
            (100, Some(3)),
            (149, Some(3)),
            (150, Some(4)),
            (199, Some(4)),
            (200, None),
            (399, None),
            (400, Some(9)),
            (401, None),
        ] {
            assert_eq!(live.file_containing(addr).map(|f| f.id), file, "{addr}");
        }
        for ((addr, len), file) in [((149, 1), Some(0)), ((150, 50), Some(1)), ((150, 51), None)] {
            assert_eq!(live.position_of(addr, len), file, "a record of {len} bytes at {addr}");
        }
    }

    /// A scan of a file of this life leaves none of its bytes alive: they are
    /// exact, and one that lives is not called dead for the scan's end.
    #[test]
    #[should_panic(expected = "scan complete but bytes still live")]
    fn a_scanned_file_of_this_life_with_a_live_byte_is_not_finalized() {
        let mut live = LiveSet::new(0);
        live.note_filed(0, 0, 0, 100);
        live.note_dead(0, 99);
        live.finalize_scanned(0);
    }

    /// What an entry says of a file is what the next life may take for every dead
    /// byte of it (ADR-0058 A1.3): not where the count is a bound, where a walk
    /// holds a settle's bytes back, where the file ends past the end of the
    /// walk's references, or where one of the walk's winners lies in it.
    #[test]
    fn an_entry_calls_a_count_exact_where_the_walk_left_no_death_out() {
        let mut live = LiveSet::new(1 << 20);
        live.seed_recovered(&[meta(0, 0, 100)], 1 << 20, 1);
        live.note_filed(1, 1 << 20, 1 << 20, 100);
        live.note_dead(1 << 20, 40);
        let [low, own] = live.files() else { panic!("two files") };
        assert!(!low.entry(u64::MAX, &[]).byte_exact, "a bound");
        let (base, end) = (own.base, own.base + own.data_len);
        let said = |refs_end: u64, winners: &[u64]| {
            let entry = own.entry(refs_end, winners);
            assert_eq!((entry.file_id, entry.data_len, entry.dead_bytes), (1, 100, 40));
            entry.byte_exact
        };
        assert!(said(end, &[]) && said(end, &[0, base - 1, end, end + 1]));
        assert!(!said(end - 1, &[]), "WATERMARK: nothing refers to what lies above it");
        for winner in [base, end - 1] {
            assert!(!said(end, &[0, winner, end]), "WINNER: the walk images the one at {winner}");
        }
        // The same of a recovered file, once its count is whole.
        let whole =
            LiveSetFileEntry { file_id: 0, data_len: 100, dead_bytes: 40, byte_exact: true };
        live.restore_entry(&whole);
        assert!(live.note_ref(40) && live.note_ref(50), "it holds both");
        for (file, base) in [(0, 0), (1, 1 << 20)] {
            let entry = |live: &LiveSet| live.files()[file].entry(end, &[]);
            assert!(entry(&live).byte_exact, "file {file}");
            live.note_settled_under_walk(base + 40, 10);
            let held = entry(&live);
            assert!(!held.byte_exact, "SETTLED: ten bytes of file {file} are held back");
            assert_eq!(held.dead_bytes, 40, "file {file}");
            live.end_walk();
            let entry = entry(&live);
            assert!(entry.byte_exact && entry.dead_bytes == 50, "the walk is over: {entry:?}");
        }
    }

    /// No byte count frees a recovered file that a slot names: here an image
    /// says every byte is dead, or more, beside a record that lives.
    #[test]
    fn an_image_that_counts_too_much_frees_no_file_that_a_slot_names() {
        let mut live = LiveSet::new(4096);
        live.seed_recovered(&[meta(0, 0, 4096)], 4096, 1);
        assert!(live.note_ref(64) && live.note_ref(512), "the file holds both");
        let entry =
            LiveSetFileEntry { file_id: 0, data_len: 4000, dead_bytes: 4000, byte_exact: true };
        live.restore_entry(&entry);
        live.note_dead(64, 200);
        let file = &live.files()[0];
        assert_eq!((file.dead_bytes, file.live_bytes()), (4096, Some(0)), "it ends at the file's");
        assert!(!file.is_dead(), "FREED: a slot names a record of the file");
        live.note_ckpt_begun(2);
        assert_eq!(live.retire_scan(2, |_| true), 0);
        live.note_dead(512, 200);
        assert!(live.files()[0].is_dead());
    }

    /// A live-set entry finds its file by its id, the files' order: 10⁴ entries over 10⁴ files
    /// read at most 15 ids each (a walk reads 5·10⁷ in all). An entry for an id between two
    /// files' restores nothing.
    #[test]
    fn an_entry_finds_its_file_by_its_id() {
        const FILES: u32 = 10_000;
        const LENGTH_BYTES: u64 = 4096;
        // Even ids: every odd one lies between two files'.
        let catalog: Vec<TierFileMeta> =
            (0..FILES).map(|at| meta(2 * at, u64::from(at) * LENGTH_BYTES, LENGTH_BYTES)).collect();
        let end = u64::from(FILES) * LENGTH_BYTES;
        let mut live = LiveSet::new(end);
        live.seed_recovered(&catalog, end, 7);
        let entry = |file_id: u32| LiveSetFileEntry {
            file_id,
            data_len: LENGTH_BYTES,
            dead_bytes: u64::from(file_id) % LENGTH_BYTES,
            byte_exact: false,
        };
        let mut most = 0;
        for meta in &catalog {
            let before = live.id_reads;
            live.restore_entry(&entry(meta.id));
            most = most.max(live.id_reads - before);
        }
        for file in live.files() {
            assert_eq!(file.dead_bytes, u64::from(file.id) % LENGTH_BYTES, "file {}", file.id);
        }
        let reads = live.id_reads;
        assert!(most <= 15, "an entry read {most} files' ids, {reads} in all");
        let before = live.files().to_vec();
        live.restore_entry(&entry(FILES + 1));
        assert_eq!(live.files(), before, "an id between two files' names neither");
    }
}
