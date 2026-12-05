//! A bracket's scratch (ADR-0139 D10; ADR-0223 D10, D17): the pre- and
//! post-image entry sets, their sums, the write-set table and the death-side
//! buffers, one per store, reused across brackets.

use super::*;

/// Per-store bracket scratch (pre/post entry sets, the write-set
/// table) plus separate death-side buffers — a death hook may run
/// *inside* an open bracket (the gate's inline eviction) and must
/// not clobber the bracket's sets.
#[derive(Default)]
pub(super) struct MaintScratch {
    pub(super) bytes: Vec<u8>,
    pub(super) old: Vec<ScratchEntry>,
    pub(super) new: Vec<ScratchEntry>,
    pub(super) old_sums: PhaseSums,
    pub(super) new_sums: PhaseSums,
    pub(super) write_keys: Vec<WriteKey>,
    pub(super) write_key_bytes: Vec<u8>,
    /// True once `write_keys` is sorted by hash (wide sets only).
    pub(super) write_keys_sorted: bool,
    /// Bit `ord` set ⇒ the prune skipped both evaluations for that
    /// index this bracket (ADR-0139 D6).
    pub(super) prune_mask: u64,
    /// Bit `ord` set ⇒ the bracket can touch the index: the blast
    /// radius of every degrade that names "the participating set".
    /// Complete at open (ADR-0139 D12).
    pub(super) participating: u64,
    /// Bit `ord` set ⇔ that index's tree holds the open bracket's
    /// reservation (ADR-0139 D5), from its admit to the commit-half.
    pub(super) reserved: u64,
    /// The building index whose stop the bracket noted: out of the rest
    /// of it, parked at its end if a key changed (ADR-0223 D17).
    pub(super) noted: Option<Noted>,
    /// The bracket's builder while it takes part in it (ADR-0223 D17,
    /// D18): set at step 1, `None` after it leaves, in a replay and where
    /// the store has none.
    pub(super) build: Option<BuildShare>,
    pub(super) open: bool,
    pub(super) key_buf: IndexKeyBuf,
    pub(super) death_bytes: Vec<u8>,
    pub(super) death_entries: Vec<ScratchEntry>,
}

// The prune / participation / touched masks are `u64` bit sets
// indexed by attach ordinal: the node cap must fit the word (a bump
// past 64 would wrap the shifts in release).
const _: () = assert!(INDEXES_PER_NODE_MAX <= 64, "attach-block bitmasks are u64");

/// The most scratch a store holds between commands (ADR-0139 D10):
/// every buffer at its retention bound — the two encoded-key
/// buffers, the write-set table, the three entry sets.
pub(crate) const SCRATCH_RETAINED_MAX: u64 =
    (3 * SCRATCH_RETAIN_BYTES + 3 * SCRATCH_RETAIN_ENTRIES * size_of::<ScratchEntry>()) as u64;

/// Each half of the write-set table's one retention bound: past the
/// whole, the descriptors and the copied keys shrink to a half each.
const WRITE_SET_RETAIN_KEYS: usize = SCRATCH_RETAIN_BYTES / 2 / size_of::<WriteKey>();
const WRITE_SET_RETAIN_KEY_BYTES: usize = SCRATCH_RETAIN_BYTES / 2;

impl MaintScratch {
    pub(super) fn mark(&self) -> ScratchMark {
        ScratchMark { new: self.new.len(), bytes: self.bytes.len(), new_sums: self.new_sums }
    }

    /// The sums after a state's measure: what it pushed since `start`,
    /// its counted share gone with the state (ADR-0223 D15).
    pub(super) fn settle_sums(&mut self, start: ScratchMark) {
        self.new_sums = PhaseSums {
            entries: start.new_sums.entries + (self.new.len() - start.new),
            key_bytes: start.new_sums.key_bytes + (self.bytes.len() - start.bytes),
        };
    }

    /// The building index's stop is noted (ADR-0223 D17): it leaves the
    /// bracket's participating set; its rows were cut by the caller.
    pub(super) fn note(&mut self, noted: Noted) {
        debug_assert!(self.noted.is_none(), "one building index a store");
        self.participating &= !(1u64 << noted.ord);
        self.noted = Some(noted);
        self.build = None;
    }

    /// Where step 1's building pass begins: what its note cuts back to.
    pub(super) fn old_cut(&self) -> OldCut {
        OldCut { old: self.old.len(), bytes: self.bytes.len(), old_sums: self.old_sums }
    }

    /// The builder leaves the bracket (ADR-0223 D17), by its note or the
    /// hook's park, its rows of every write key cut; the one writer of
    /// `noted`. Each run first, so no run names a row past `old` (I7); then
    /// `old` back to where the build's rows began, its tail; then its staged
    /// rows by ordinal, since a range sorted by ordinal puts a holder's
    /// rows after them. A kept builder an `Over` parks stays in the
    /// participating set and unnoted: an `Over` is no measure of its own
    /// (D12), so *kept* stands (D18). Returns the ordinal whose tree share
    /// the caller closes; a second call does nothing.
    pub(super) fn build_leaves(&mut self, cause: StopCause) -> Option<usize> {
        let build = self.build.take()?;
        let ord = usize::from(build.ord);
        for wk in &self.write_keys {
            debug_assert!(wk.old[0].range().end <= build.cut.old, "a holder's row past the cut");
        }
        // The plant: the runs the building pass wrote are kept.
        if !cfg!(inf_canary_note_keeps_ranges) {
            for wk in &mut self.write_keys {
                wk.old[1] = OldRun::EMPTY;
            }
        }
        self.old.truncate(build.cut.old);
        self.old_sums = build.cut.old_sums;
        // Stage bytes may lie past the build's `old` bytes: they stay to the close.
        if self.new.is_empty() {
            self.bytes.truncate(build.cut.bytes);
        }
        for entry in &mut self.new {
            if entry.ord & ORD_DEAD != 0 || entry.ordinal() != ord {
                continue;
            }
            entry.ord |= ORD_DEAD;
            if build.sum == BuildSum::Held {
                self.new_sums.entries -= 1;
                self.new_sums.key_bytes -= usize::from(entry.len);
            }
        }
        let bit = 1u64 << ord;
        let share = (self.reserved & bit != 0).then_some(ord);
        self.reserved &= !bit;
        if build.sum == BuildSum::Held && cause == StopCause::Over {
            return share;
        }
        debug_assert!(self.noted.is_none(), "one building index a store");
        self.participating &= !bit;
        self.noted = Some(Noted { ord: build.ord, cause });
        share
    }

    /// The held share's growth (ADR-0223 D10): `need` past what `new` and
    /// `bytes` hold, its refusal the write's.
    pub(super) fn grow_held(&mut self, need: Span) -> Result<(), IdxMaintRefusal> {
        grow(&mut self.new, need.entries)?;
        grow(&mut self.bytes, need.key_bytes)
    }

    /// The build's share on top of the held one's: a stop, never the
    /// write's refusal, so only `verdict` answers it (ADR-0223 D10, D17).
    /// `point` stands in for the allocator's refusal, and fires only where
    /// the share needs capacity the bracket does not own.
    pub(super) fn grow_build(&mut self, spans: Spans, point: &'static str) -> Result<(), EvalStop> {
        let entries = spans.held.entries + spans.build.entries;
        let key_bytes = spans.held.key_bytes + spans.build.key_bytes;
        if owns(&self.new, entries) && owns(&self.bytes, key_bytes) {
            return Ok(());
        }
        if fault::fire(point) {
            return Err(EvalStop::Scratch);
        }
        let grown = grow(&mut self.new, entries).and_then(|()| grow(&mut self.bytes, key_bytes));
        grown.map_err(|_| EvalStop::Scratch)
    }

    /// Step 1's close: every run lies inside `old`.
    pub(super) fn debug_assert_runs_in_old(&self) {
        for wk in &self.write_keys {
            for run in wk.old {
                debug_assert!(run.range().end <= self.old.len(), "range past `old`");
            }
        }
    }

    pub(super) fn noted_mask(&self) -> u64 {
        self.noted.map_or(0, |noted| 1 << noted.ord)
    }

    /// A refused admit's stage leaves: nothing of `old` or of another
    /// stage lies past the mark, since its stage was the last pushed.
    pub(super) fn truncate(&mut self, mark: ScratchMark) {
        self.new.truncate(mark.new);
        self.bytes.truncate(mark.bytes);
        self.new_sums = mark.new_sums;
    }

    /// Capacity the write-set table holds — descriptors **and** the
    /// copied keys: ADR-0139 D10 bounds their sum, not each.
    pub(super) fn write_set_retained(&self) -> usize {
        self.write_keys.capacity() * size_of::<WriteKey>() + self.write_key_bytes.capacity()
    }

    /// Capacity held by every scratch buffer (the L5 fold).
    pub(super) fn retained_bytes(&self) -> u64 {
        let entries = |v: &Vec<ScratchEntry>| (v.capacity() * size_of::<ScratchEntry>()) as u64;
        (self.bytes.capacity() + self.death_bytes.capacity() + self.write_key_bytes.capacity())
            as u64
            + entries(&self.old)
            + entries(&self.new)
            + entries(&self.death_entries)
            + (self.write_keys.capacity() * size_of::<WriteKey>()) as u64
    }

    /// Fills the death-side buffers with `root`'s encoded keys for
    /// `entry`, sorted — one ref per document, so dedup is byte
    /// equality on the run — charged to the dying state's `meter`.
    /// `Err` = the document cannot be evaluated whole (the meter, the
    /// match cap, a cap's sum, scratch growth): it cannot leave the index
    /// whole either, and the caller stops the index (ADR-0223 D15).
    pub(super) fn collect_death_keys(
        &mut self,
        index: &mut Measured<'_>,
        meter: &mut StateMeter,
        hash: u64,
        (root, limits): (MatchValue<'_>, &EvalLimits),
    ) -> Result<(), EvalStop> {
        self.death_bytes.clear();
        self.death_entries.clear();
        let MaintScratch { death_bytes, death_entries, key_buf, .. } = self;
        let (mut sums, caps) = (PhaseSums::default(), MaintLimits::SHIPPED);
        eval_keys(index, meter, root, limits, key_buf, Skips::Counted, |encoded| {
            push_entry((death_bytes, death_entries), (&mut sums, &caps), encoded, 0, hash)
        })?;
        let bytes = &self.death_bytes;
        self.death_entries.sort_unstable_by(|a, b| a.key_in(bytes).cmp(b.key_in(bytes)));
        Ok(())
    }

    /// Notes one write-set key: the hash and — for a key that can
    /// name a record — its bytes (≤ 255 B, one `memcpy`).
    pub(super) fn note_write_key(
        &mut self,
        hash: u64,
        key: &[u8],
    ) -> Result<usize, IdxMaintRefusal> {
        let named = key.len() <= MAX_KEY_LEN;
        grow(&mut self.write_keys, 1)?;
        // In range: ≤ 1 × the request's own argv bytes.
        let key_off = self.write_key_bytes.len() as u32;
        if named {
            grow(&mut self.write_key_bytes, key.len())?;
            self.write_key_bytes.extend_from_slice(key);
        }
        self.write_keys.push(WriteKey {
            hash,
            key_off,
            new_start: 0,
            new_end: 0,
            charged: 0,
            old: [OldRun::EMPTY; 2],
            // In range: a named key is at most `MAX_KEY_LEN` bytes.
            key_len: if named { key.len() as u8 } else { 0 },
            named,
            admit: AdmitState::Unadmitted,
            died: false,
        });
        Ok(self.write_keys.len() - 1)
    }

    pub(super) fn write_key_bytes_of(&self, wk: &WriteKey) -> &[u8] {
        &self.write_key_bytes[wk.key_off as usize..wk.key_off as usize + wk.key_len as usize]
    }

    /// Where the write-set keys sharing `hash` start: the whole
    /// table up to `WRITE_SET_LINEAR_MAX` keys (the sort costs more
    /// than it saves there), the sorted run beyond it.
    pub(super) fn hash_run_start(&self, hash: u64) -> usize {
        if self.write_keys_sorted {
            self.write_keys.partition_point(|wk| wk.hash < hash)
        } else {
            0
        }
    }

    /// The first slot that noted `key`, by full key; the hash is only
    /// the prefilter (ADR-0139 D4).
    pub(super) fn slot_of(&self, hash: u64, key: &[u8]) -> Option<usize> {
        let start = self.hash_run_start(hash);
        for (slot, wk) in self.write_keys.iter().enumerate().skip(start) {
            if wk.hash != hash {
                if self.write_keys_sorted {
                    break;
                }
                continue;
            }
            if wk.named && self.write_key_bytes_of(wk) == key {
                return Some(slot);
            }
        }
        None
    }

    /// The entries and key bytes of `range` in `list`.
    pub(super) fn span(list: &[ScratchEntry], range: core::ops::Range<usize>) -> (usize, usize) {
        let range = &list[range];
        (range.len(), range.iter().map(|e| usize::from(e.len)).sum())
    }

    /// The entries and key bytes of both of `wk`'s `old` runs.
    pub(super) fn old_span(&self, wk: &WriteKey) -> (usize, usize) {
        let [holders, building] = wk.old.map(|run| MaintScratch::span(&self.old, run.range()));
        (holders.0 + building.0, holders.1 + building.1)
    }

    /// Adds to `ins`, per attach ordinal, the distinct entries of `slot`'s
    /// image stage that its pre-image does not hold: the inserts its diff
    /// can make. Both ranges are sorted in place by `(ordinal, key)`; the
    /// commit-half sorts the whole sets again, and nothing reads a range's
    /// order before it. A forgotten pre-image entry left the tree at its
    /// death, so its key counts as an insert.
    pub(super) fn image_inserts(&mut self, slot: usize, ins: &mut [u32; INDEXES_PER_NODE_MAX]) {
        let wk = self.write_keys[slot];
        let MaintScratch { bytes, old, new, .. } = self;
        let order = |e: &ScratchEntry| (e.ord & ORD_MASK, e.key_in(bytes));
        for run in wk.old {
            old[run.range()].sort_unstable_by(|a, b| order(a).cmp(&order(b)));
        }
        let new = &mut new[wk.new_start as usize..wk.new_end as usize];
        new.sort_unstable_by(|a, b| order(a).cmp(&order(b)));
        // The two runs hold disjoint ordinals: an entry is held where either
        // holds it.
        let held_in = |run: OldRun| old[run.range()].iter().filter(|e| e.ord & ORD_DEAD == 0);
        let mut held = wk.old.map(|run| held_in(run).peekable());
        let mut previous = None;
        for entry in new.iter().filter(|e| e.ord & ORD_DEAD == 0) {
            let at = order(entry);
            if previous == Some(at) {
                continue;
            }
            previous = Some(at);
            let mut is_held = false;
            for run in &mut held {
                while run.next_if(|e| order(e) < at).is_some() {}
                is_held |= run.peek().is_some_and(|e| order(e) == at);
            }
            if !is_held {
                ins[entry.ordinal()] += 1;
            }
        }
    }

    /// Write-set membership by **full key**; the hash is only the
    /// prefilter (ADR-0139 D4).
    pub(super) fn write_set_hit(&self, hash: u64, key: &[u8]) -> WriteSetHit {
        let mut hit = WriteSetHit::Miss;
        for wk in &self.write_keys[self.hash_run_start(hash)..] {
            if wk.hash != hash {
                if self.write_keys_sorted {
                    break;
                }
                continue;
            }
            if cfg!(inf_canary_cover_by_hash) {
                return WriteSetHit::Key;
            }
            if wk.named && self.write_key_bytes_of(wk) == key {
                return WriteSetHit::Key;
            }
            hit = WriteSetHit::HashOnly;
        }
        hit
    }

    /// The gate-death forget (ADR-0139 D4): marks dead **every**
    /// `old` range whose key equals the dying key (`MSET k v k v`
    /// has two). O(the hash run + that key's entries).
    pub(super) fn forget_old_of(&mut self, hash: u64, key: &[u8]) {
        let start = self.hash_run_start(hash);
        let MaintScratch { write_keys, write_key_bytes, write_keys_sorted, old, .. } = self;
        for wk in &write_keys[start..] {
            if wk.hash != hash {
                if *write_keys_sorted {
                    break;
                }
                continue;
            }
            let bytes = &write_key_bytes[wk.key_off as usize..][..wk.key_len as usize];
            let same_key = wk.named && bytes == key;
            if !same_key && !cfg!(inf_canary_cover_by_hash) {
                continue;
            }
            // The plant: the holders' run alone is marked.
            let runs = if cfg!(inf_canary_forget_one_range) { &wk.old[..1] } else { &wk.old[..] };
            for &run in runs {
                for entry in &mut old[run.range()] {
                    entry.ord |= ORD_DEAD;
                }
            }
        }
    }

    /// Every write key equal to the dying `key` died covered.
    pub(super) fn mark_died(&mut self, hash: u64, key: &[u8]) {
        let start = self.hash_run_start(hash);
        let MaintScratch { write_keys, write_key_bytes, write_keys_sorted, .. } = self;
        for wk in &mut write_keys[start..] {
            if wk.hash != hash {
                if *write_keys_sorted {
                    break;
                }
                continue;
            }
            let bytes = &write_key_bytes[wk.key_off as usize..][..wk.key_len as usize];
            if wk.named && bytes == key {
                wk.died = true;
            }
        }
    }

    /// Bracket close: shrinks any bracket buffer a pathological
    /// document grew past the retention bound (ADR-0139 D10) — a
    /// capacity compare per buffer on the common path, a
    /// reallocation only past it. The caller cleared them first: a
    /// buffer never shrinks below its length.
    pub(super) fn shrink_bracket(&mut self) {
        shrink_past(&mut self.bytes, SCRATCH_RETAIN_BYTES);
        shrink_past(&mut self.old, SCRATCH_RETAIN_ENTRIES);
        shrink_past(&mut self.new, SCRATCH_RETAIN_ENTRIES);
        // The plant: each half capped at the whole bound, as if the
        // table were two buffers.
        if cfg!(inf_canary_write_set_split_cap) {
            shrink_past(&mut self.write_key_bytes, SCRATCH_RETAIN_BYTES);
            shrink_past(&mut self.write_keys, SCRATCH_RETAIN_ENTRIES);
        } else if self.write_set_retained() > SCRATCH_RETAIN_BYTES {
            shrink_past(&mut self.write_keys, WRITE_SET_RETAIN_KEYS);
            shrink_past(&mut self.write_key_bytes, WRITE_SET_RETAIN_KEY_BYTES);
        }
    }

    /// Death-side close — every exit of the death hook and of a
    /// backfill insert: empties the death buffers, then shrinks
    /// them. It touches nothing else: a hook can run inside an open
    /// bracket (the gate's eviction), whose sets are live and whose
    /// `new`-side reservation is capacity the commit-half owns.
    pub(super) fn release_death(&mut self) {
        // The plant: a buffer never shrinks below its length.
        if !cfg!(inf_canary_death_scratch_kept) {
            self.death_bytes.clear();
            self.death_entries.clear();
        }
        shrink_past(&mut self.death_bytes, SCRATCH_RETAIN_BYTES);
        shrink_past(&mut self.death_entries, SCRATCH_RETAIN_ENTRIES);
    }
}

/// Where the bracket's scratch stood before an admit staged: a refusal
/// truncates back to it, since the stage was the last thing pushed.
#[derive(Copy, Clone)]
pub(super) struct ScratchMark {
    pub(super) new: usize,
    pub(super) bytes: usize,
    pub(super) new_sums: PhaseSums,
}

/// `old`, `bytes` and the pre-image sums where step 1's building pass began.
#[derive(Copy, Clone)]
pub(super) struct OldCut {
    pub(super) old: usize,
    pub(super) bytes: usize,
    pub(super) old_sums: PhaseSums,
}

/// A share's live rows: what a bound checks and a growth owns.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Span {
    pub(super) entries: usize,
    pub(super) key_bytes: usize,
}

/// Rows split by share (ADR-0223 D10): the held roles' and a never-kept
/// builder's. No method sums the two: the held are checked alone.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Spans {
    pub(super) held: Span,
    pub(super) build: Span,
}

/// The bracket's builder (ADR-0223 D17, D18), in either role: what its
/// exits from the bracket cut, and whose sum its rows stand on.
#[derive(Copy, Clone)]
pub(super) struct BuildShare {
    pub(super) ord: u8,
    pub(super) cut: OldCut,
    pub(super) sum: BuildSum,
}

/// Whose sum a builder's staged rows stand on.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum BuildSum {
    /// A never-kept builder (`Role::Building`): a sum of its own, checked
    /// on `new_sums` plus it, so the holders' never hold its rows.
    Apart(PhaseSums),
    /// A kept builder (`Role::KeptBuilding`): `new_sums`, with the
    /// holders', as its stop at step 4 refuses (D18).
    Held,
}

impl BuildShare {
    /// The share of the builder at `ord` in `role`, its rows beginning at
    /// `cut`.
    pub(super) fn of(ord: usize, role: Role, cut: OldCut) -> BuildShare {
        let sum = match role {
            Role::KeptBuilding => BuildSum::Held,
            Role::Building => BuildSum::Apart(PhaseSums::default()),
            Role::Holder | Role::KeptCounted => {
                debug_assert!(false, "a {role:?} index is no builder");
                BuildSum::Held
            }
        };
        // In range: an attach ordinal is below 64.
        BuildShare { ord: ord as u8, cut, sum }
    }
}
