//! The catalog writer's index half (ADR-0216 D2, D4, D20, ADR-0215 D3):
//! the declaration deltas an index DDL program sends under its ticket, the
//! counters it reserves from, the readiness deltas cell 0 sends in batches,
//! the hint the writer derives on the readiness board, and the payload's
//! index section, the book.
//!
//! | Step | Event | Effect |
//! |---|---|---|
//! | idle | a refused declaration delta | counted and answered; nothing else moves |
//! | idle | a batch that applies no readiness delta | counted; nothing else moves |
//! | idle | an accepted delta, or a batch that applies one | the book moves |
//! | moved | the `META` swap returns | counters, then slot and word, then every hint |
//! | moved | the swap fails | the host's fail-stop: nothing names what is not durable |
//!
//! The last two rows are `CatalogWriter::commit`, in the `commit` module,
//! the one tail of every acceptance the writer swaps for, namespace
//! requests included: its three cut points stop the writer before the
//! swap, after it and after the answer, as a power cut would.

use std::borrow::Cow;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64};
// denylist-allow: the control inbox's receiver (ADR-0015 D3), read by its one host alone.
use std::sync::mpsc;

use inf_store::ddl::{
    self, AnswerSlot, DdlVerdict, IndexDeclared, IndexRebuilt, IndexRefusal, IndexRetired,
    IndexVerdict, Requested,
};
use inf_store::limits::{INDEX_GENERATIONS_EXHAUSTED, INDEX_IDS_EXHAUSTED};
use inf_store::{
    IndexBook, IndexCatalog, IndexDeclaration, IndexDelta, IndexId, IndexPair, IndexRebuild,
    Readiness, ReadinessDelta,
};
use inf_wire::{Domain, Refusal};

use super::{
    CatalogWriter, ControlHandle, ControlMsg, DdlGauges, DdlTicket, INDEX_SLOTS, IndexBoard,
    Ordering,
};
use crate::limits::READINESS_PAIRS_PER_SWAP_MAX;

/// A declaration delta and the writer half of its answer slot: one index
/// DDL program's step 3, sent under its ticket and awaited (ADR-0216 D3).
pub(crate) struct IndexRequest {
    delta: IndexDelta,
    slot: AnswerSlot<IndexRefusal>,
}

/// The writer's two index counters as the handle shows them (ADR-0216 D4):
/// stored by the writer alone, from its book, at the boot and after the
/// swap of each accepted delta, so a value is read outside the writer only
/// once a durable payload carries the counter past it. A program reads them
/// under its ticket; no other code moves them.
pub(super) struct IndexCounters {
    id: AtomicU32,
    generation: AtomicU64,
}

impl IndexCounters {
    /// Both at 0 until the writer's boot publishes its book's, before any
    /// cell exists.
    pub(super) const fn new() -> IndexCounters {
        IndexCounters { id: AtomicU32::new(0), generation: AtomicU64::new(0) }
    }

    pub(super) fn publish(&self, section: &IndexCatalog) {
        self.id.store(section.next_id, Ordering::Release);
        self.generation.store(section.next_generation, Ordering::Release);
    }
}

/// An index id one `CREATE` reserved under the DDL ticket (ADR-0216 D4): the
/// counter's next value, not moved. Made only by
/// [`DdlTicket::reserve_index_id`]; dropped, it changes nothing, so a
/// program refused before its delta spends no id. Not `Clone`, and it
/// borrows its ticket, so it cannot outlive the program that holds it.
#[derive(Debug)]
pub struct IndexIdReservation<'t> {
    id: IndexId,
    ticket: PhantomData<&'t DdlTicket>,
}

impl IndexIdReservation<'_> {
    /// The reserved id.
    #[must_use]
    pub fn id(&self) -> IndexId {
        self.id
    }
}

/// An index generation one `CREATE` or `REBUILD` reserved under the DDL
/// ticket (ADR-0216 D4), as [`IndexIdReservation`] holds an id.
#[derive(Debug)]
pub struct IndexGenerationReservation<'t> {
    generation: u64,
    ticket: PhantomData<&'t DdlTicket>,
}

impl IndexGenerationReservation<'_> {
    /// The reserved generation.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl DdlTicket {
    /// Reserves the next index id for this program's `CREATE`, moving
    /// nothing (ADR-0216 D4): the writer moves the counter past it only
    /// when it accepts that `Create`. One program holds the ticket, so the
    /// value read is the next one the writer will accept; the previous
    /// program's acceptance is ordered before it by that program's read of
    /// its answer and its ticket's release.
    ///
    /// # Errors
    /// `IdentityExhausted(Index)` once the last id, `u32::MAX − 1`, is
    /// declared: before any fan, for the data directory's life.
    pub fn reserve_index_id(&self) -> Result<IndexIdReservation<'_>, Refusal> {
        let next = self.handle.index_counters.id.load(Ordering::Acquire);
        if next == INDEX_IDS_EXHAUSTED {
            return Err(Refusal::IdentityExhausted(Domain::Index));
        }
        Ok(IndexIdReservation { id: IndexId(next), ticket: PhantomData })
    }

    /// Reserves the next index generation for this program's `CREATE` or
    /// `REBUILD`, as [`reserve_index_id`](Self::reserve_index_id) reserves
    /// an id.
    ///
    /// # Errors
    /// `IdentityExhausted(Index)` once the last generation, `u64::MAX − 1`,
    /// is declared.
    pub fn reserve_index_generation(&self) -> Result<IndexGenerationReservation<'_>, Refusal> {
        let next = self.handle.index_counters.generation.load(Ordering::Acquire);
        if next == INDEX_GENERATIONS_EXHAUSTED {
            return Err(Refusal::IdentityExhausted(Domain::Index));
        }
        Ok(IndexGenerationReservation { generation: next, ticket: PhantomData })
    }
}

impl ControlHandle {
    /// Stores `next` as the index generation counter a program reads under
    /// the ticket, answering the value it replaced: a test host's entry to
    /// the spent counter, [`INDEX_GENERATIONS_EXHAUSTED`], its last value,
    /// which a data directory reaches only once its last generation is
    /// declared. The writer's next accepted delta stores its book's value
    /// over it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_index_generation_counter(&self, next: u64) -> u64 {
        self.index_counters.generation.swap(next, Ordering::AcqRel)
    }

    /// Asks the writer to declare `declaration` (ADR-0216 D3 step 3); the
    /// token reads the answer. The two reservations prove the program holds
    /// the ticket and that neither counter is spent; they do not bind the
    /// pair. The writer's `NotNext` is the one check of the pair: it
    /// accepts only the counters' next, so a declaration built from other
    /// values is refused.
    #[must_use]
    pub fn request_index_create(
        &self,
        declaration: IndexDeclaration,
        id: IndexIdReservation<'_>,
        generation: IndexGenerationReservation<'_>,
    ) -> Requested<IndexDeclared> {
        let IndexIdReservation { id, .. } = id;
        let IndexGenerationReservation { generation, .. } = generation;
        let pair = declaration.pair();
        debug_assert_eq!((pair.id, pair.generation), (id, generation), "a pair not reserved");
        let (slot, requested) = ddl::answer_slot(pair);
        self.send_index(IndexDelta::Create(declaration), slot);
        requested
    }

    /// Asks the writer to retire the record of exactly `pair`, under the
    /// ticket `ticket` proves the program holds (ADR-0216 D3: every delta
    /// under the ticket).
    #[must_use]
    pub fn request_index_retire(
        &self,
        ticket: &DdlTicket,
        pair: IndexPair,
    ) -> Requested<IndexRetired> {
        debug_assert!(std::ptr::eq(&*ticket.handle, self), "the ticket is this node's");
        let (slot, requested) = ddl::answer_slot(pair);
        self.send_index(IndexDelta::Retire(pair), slot);
        requested
    }

    /// Asks the writer to move the record of exactly `pair` to the
    /// generation `generation` holds, `Backfilling`.
    #[must_use]
    pub fn request_index_rebuild(
        &self,
        pair: IndexPair,
        generation: IndexGenerationReservation<'_>,
    ) -> Requested<IndexRebuilt> {
        let rebuild =
            IndexRebuild { id: pair.id, old: pair.generation, new: generation.generation };
        let (slot, requested) = ddl::answer_slot(rebuild);
        self.send_index(IndexDelta::Rebuild(rebuild), slot);
        requested
    }

    /// The one send of every declaration delta: a blocking send, as every
    /// catalog request's, counted once sent.
    pub(super) fn send_index(&self, delta: IndexDelta, slot: AnswerSlot<IndexRefusal>) {
        self.sender.post(ControlMsg::Index(IndexRequest { delta, slot }));
        self.requests_sent.fetch_add(1, Ordering::Relaxed);
    }
}

impl IndexBoard {
    pub(super) fn stop_at(&self, cell: u16, slot: usize) -> &AtomicU64 {
        let _ = self.at(cell, slot);
        &self.stops[usize::from(cell) * INDEX_SLOTS + slot]
    }

    /// The tick's step (4) on `cell`'s row (ADR-0216 D7, ADR-0227 D21): each
    /// slot's word and mark as this tick reports them, 0 where it reports
    /// none, so a word or a mark no longer reported is cleared. A word is
    /// stored only where it changed, so the steady state rewrites no line
    /// the other cells' reads share. Answers the words stored.
    pub fn publish_row(
        &self,
        cell: u16,
        words: &[u64; INDEX_SLOTS],
        marks: &[u64; INDEX_SLOTS],
    ) -> u32 {
        let mut stored = 0;
        for slot in 0..INDEX_SLOTS {
            stored += store_changed(self.at(cell, slot), words[slot]);
            stored += store_changed(self.stop_at(cell, slot), marks[slot]);
        }
        stored
    }

    /// The stop mark `cell` holds at `slot` (0 = none).
    #[must_use]
    pub fn stop_generation(&self, cell: u16, slot: usize) -> u64 {
        self.stop_at(cell, slot).load(Ordering::Acquire)
    }

    /// The lowest cell whose stop mark at `slot` names `generation`: a
    /// generation is never reused (ADR-0216 D4), so a mark names one
    /// generation of one index on any slot.
    #[must_use]
    pub fn marked_by(&self, slot: usize, generation: u64) -> Option<u16> {
        // The plant: any mark at the slot answers, of whatever generation, so
        // a copy of another generation parks (ADR-0227 D21 rule 1).
        let named = |mark: u64| {
            if cfg!(inf_canary_ddl_fan_ignores_generation) { mark != 0 } else { mark == generation }
        };
        (0..self.cells).find(|&cell| named(self.stop_generation(cell, slot)))
    }

    /// The `inf_canary_ddl_fan_once` plant's memory: `seen` with every
    /// `(slot, generation)` a mark stands for now.
    #[cfg(inf_canary_ddl_fan_once)]
    pub fn marks_standing(&self, mut seen: Vec<(usize, u64)>) -> Vec<(usize, u64)> {
        for cell in 0..self.cells {
            for slot in 0..INDEX_SLOTS {
                let mark = (slot, self.stop_generation(cell, slot));
                if mark.1 != 0 && !seen.contains(&mark) {
                    seen.push(mark);
                }
            }
        }
        seen
    }

    /// A `DROP`'s or a `REBUILD`'s apply on `cell` (ADR-0227 D21 rule 1):
    /// a word or a mark goes with its generation, every slot whose
    /// generation is not `live(slot)`'s; the rest stand until the next tick.
    pub fn retire_stale(&self, cell: u16, live: impl Fn(usize) -> u64) {
        for slot in 0..INDEX_SLOTS {
            let generation = live(slot);
            if self.cell_ready_generation(cell, slot) != generation {
                self.at(cell, slot).store(0, Ordering::Release);
            }
            if self.stop_generation(cell, slot) != generation {
                self.stop_at(cell, slot).store(0, Ordering::Release);
            }
        }
    }

    /// Every slot's hint from `book`, whole: a slot is a rank, so a record
    /// that leaves moves the ranks after it (ADR-0216 D20).
    fn publish_hints(&self, book: &IndexBook) {
        for (slot, word) in self.hints.iter().enumerate() {
            word.store(book.hint(slot), Ordering::Release);
        }
    }
}

/// Stores `value` in `word` where it differs, answering 1, else 0. A row has
/// one writer, its cell, so its own last store is what the load reads.
fn store_changed(word: &AtomicU64, value: u64) -> u32 {
    if word.load(Ordering::Relaxed) == value {
        return 0;
    }
    word.store(value, Ordering::Release);
    1
}

impl DdlGauges {
    /// Declaration deltas the writer's book refused.
    pub fn idx_delta_refused(&self) -> u64 {
        self.idx_delta_refused.load(Ordering::Relaxed)
    }

    /// Readiness deltas no record of the writer's book answers to.
    pub fn idx_delta_stale(&self) -> u64 {
        self.idx_delta_stale.load(Ordering::Relaxed)
    }

    /// Readiness deltas that made a record `Ready`.
    pub fn idx_readiness_applied(&self) -> u64 {
        self.idx_readiness_applied.load(Ordering::Relaxed)
    }

    /// Readiness deltas of a record already `Ready`.
    pub fn idx_readiness_confirmed(&self) -> u64 {
        self.idx_readiness_confirmed.load(Ordering::Relaxed)
    }

    /// The encoded size of the namespace section the writer retains.
    pub fn catalog_ns_retained_bytes(&self) -> u64 {
        self.catalog_ns_retained_bytes.load(Ordering::Relaxed)
    }
}

/// The readiness deltas one swap covers, in queue order (ADR-0216 D20): at
/// most [`READINESS_PAIRS_PER_SWAP_MAX`].
pub(super) struct ReadinessBatch(Vec<ReadinessDelta>);

/// The control inbox: the channel's receive side, and the message a batch
/// or a bounded drain took and did not use, first in line for the next.
pub(super) struct ControlQueue {
    rx: mpsc::Receiver<ControlMsg>,
    next: Option<ControlMsg>,
}

impl ControlQueue {
    pub(super) fn new(rx: mpsc::Receiver<ControlMsg>) -> ControlQueue {
        ControlQueue { rx, next: None }
    }

    /// The next queued message.
    ///
    /// # Errors
    /// The channel is empty, or every sender is gone.
    pub(super) fn try_recv(&mut self) -> Result<ControlMsg, mpsc::TryRecvError> {
        self.next.take().map_or_else(|| self.rx.try_recv(), Ok)
    }

    /// Returns `msg` to the head of the queue.
    pub(super) fn put_back(&mut self, msg: ControlMsg) {
        debug_assert!(self.next.is_none(), "one message is put back at a time");
        self.next = Some(msg);
    }

    /// `first` and every readiness delta right behind it, at most a swap's:
    /// the rest are the next request's.
    pub(super) fn readiness_batch(&mut self, first: ReadinessDelta) -> ReadinessBatch {
        let mut deltas = Vec::with_capacity(READINESS_PAIRS_PER_SWAP_MAX);
        deltas.push(first);
        while deltas.len() < READINESS_PAIRS_PER_SWAP_MAX {
            match self.try_recv() {
                Ok(ControlMsg::Readiness(delta)) => deltas.push(delta),
                Ok(msg) => {
                    self.put_back(msg);
                    break;
                }
                Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
            }
        }
        ReadinessBatch(deltas)
    }
}

impl CatalogWriter {
    /// One declaration delta (ADR-0216 D2, D4), judged against the book,
    /// the namespace section the writer last wrote (a pending drop's
    /// namespace is gone from it) and the two counters. A refusal is
    /// counted and answered with nothing written and nothing moved but the
    /// epoch and the word. An acceptance moves the book, its payload is
    /// swapped, and only then are the counters, the verdict and the hint
    /// published.
    ///
    /// # Errors
    /// The `META` swap failed: the host's fail-stop. The moved book dies
    /// with the node, and nothing named it. Or a cut fired
    /// ([`commit`](Self::commit)).
    pub(super) fn index<F: inf_log::fs::SegmentFs>(
        &mut self,
        req: IndexRequest,
        fs: &F,
        data_dir: &Path,
    ) -> std::io::Result<()> {
        let taken = self.epochs.take();
        let IndexRequest { delta, slot } = req;
        let verdict = self.book.apply(delta, &self.namespaces.entries);
        if let IndexVerdict::Refused(_) = verdict {
            self.handle.gauges.idx_delta_refused.fetch_add(1, Ordering::Relaxed);
            #[cfg(inf_canary_idx_refusal_writes)]
            self.write_unmoved(fs, data_dir)?;
            let published = self.grants.publish();
            self.epochs.answer(taken, Some(slot), verdict, published);
            return Ok(());
        }
        self.tombstones.retire(self.handle.ckpt_board().min_published());
        let payload = self.payload();
        self.commit(taken, Some(slot), verdict, &payload, fs, data_dir)
    }

    /// The boot's publication, before any cell exists: the gauges, the
    /// counters, and the hint, so a `Ready` the boot read is confirmed
    /// before any cell serves.
    pub(super) fn publish_boot(&self) {
        self.publish_gauges();
        self.publish_counters();
        if !cfg!(inf_canary_idx_seed_skips_hint) {
            self.publish_hints();
        }
    }

    /// Cell 0's readiness deltas: each judged against the book in order,
    /// one swap for what they applied. A batch that applied none takes no
    /// epoch and writes nothing (ADR-0216 D20).
    ///
    /// # Errors
    /// The `META` swap failed: the host's fail-stop; or a cut fired
    /// ([`commit`](Self::commit)).
    pub(super) fn readiness<F: inf_log::fs::SegmentFs>(
        &mut self,
        batch: ReadinessBatch,
        fs: &F,
        data_dir: &Path,
    ) -> std::io::Result<()> {
        let gauges = &self.handle.gauges;
        let mut writes = false;
        for delta in batch.0 {
            let counter = match self.book.ready(delta) {
                Readiness::Applied => {
                    writes = true;
                    &gauges.idx_readiness_applied
                }
                Readiness::Confirmed => {
                    writes |= cfg!(inf_canary_idx_confirmed_writes);
                    if cfg!(inf_canary_idx_confirmed_counts_stale) {
                        gauges.idx_delta_stale.fetch_add(1, Ordering::Relaxed);
                    }
                    &gauges.idx_readiness_confirmed
                }
                Readiness::Dropped if cfg!(inf_canary_idx_stale_uncounted) => continue,
                Readiness::Dropped => &gauges.idx_delta_stale,
            };
            counter.fetch_add(1, Ordering::Relaxed);
        }
        if !writes {
            return Ok(());
        }
        let taken = self.epochs.take();
        self.tombstones.retire(self.handle.ckpt_board().min_published());
        let payload = self.payload();
        self.commit(taken, None::<AnswerSlot>, DdlVerdict::Accepted, &payload, fs, data_dir)
    }

    /// The payload of the writer's state: the section it last wrote, or is
    /// about to, its book's records, and its live tombstones.
    pub(super) fn payload(&self) -> Vec<u8> {
        self.namespaces.encode_with(&self.index_section(), &self.tombstones.ids())
    }

    /// The payload's index section: the book alone (ADR-0215 D3).
    #[cfg(not(any(inf_canary_idx_floors_not_covered, inf_canary_idx_shape_keeps_dropping)))]
    fn index_section(&self) -> Cow<'_, IndexCatalog> {
        Cow::Borrowed(self.book.section())
    }

    /// The canaries' section: the book with the boot payload's counters, or
    /// with the legacy records that payload held.
    #[cfg(any(inf_canary_idx_floors_not_covered, inf_canary_idx_shape_keeps_dropping))]
    fn index_section(&self) -> Cow<'_, IndexCatalog> {
        let mut section = self.book.section().clone();
        if cfg!(inf_canary_idx_floors_not_covered) {
            section.next_id = self.booted.next_id;
            section.next_generation = self.booted.next_generation;
        }
        if cfg!(inf_canary_idx_shape_keeps_dropping) {
            let dropping = |r: &&inf_store::IndexSpec| r.state == inf_store::IndexState::Dropping;
            section.entries.extend(self.booted.entries.iter().filter(dropping).cloned());
            section.entries.sort_by_key(|r| r.id);
        }
        Cow::Owned(section)
    }

    /// The hint of the book as `META` now holds it.
    pub(super) fn publish_hints(&self) {
        self.handle.index_board.publish_hints(&self.book);
    }
}

#[cfg(test)]
mod tests {
    use super::IndexBoard;

    /// A mark names its generation alone (ADR-0227 D21 rule 1): a copy of
    /// another generation of the index reads no mark, the lowest marking cell
    /// answers for its own. Planted, any mark answers
    /// (`inf_canary_ddl_fan_ignores_generation`).
    #[test]
    fn a_stop_mark_names_its_generation_alone() {
        let board = IndexBoard::new(3);
        let (slot, stopped) = (5, 7);
        let mut marks = [0u64; super::INDEX_SLOTS];
        marks[slot] = stopped;
        board.publish_row(2, &[0; super::INDEX_SLOTS], &marks);
        board.publish_row(1, &[0; super::INDEX_SLOTS], &marks);
        assert_eq!(board.marked_by(slot, stopped), Some(1), "the lowest marking cell answers");
        assert_eq!(board.marked_by(slot, stopped + 1), None, "a mark parks no other generation");
        assert_eq!(board.marked_by(slot + 1, stopped), None, "nor another slot");
    }

    /// A row is stored where it changed (ADR-0227 D21 rule 1): a tick that
    /// reports what the last reported stores no word, so the steady state
    /// rewrites no line a reader shares; a word that moves is stored alone.
    #[test]
    fn a_row_stores_only_the_words_that_changed() {
        let board = IndexBoard::new(2);
        let (mut words, mut marks) = ([0u64; super::INDEX_SLOTS], [0u64; super::INDEX_SLOTS]);
        words[3] = 9;
        marks[4] = 8;
        assert_eq!(board.publish_row(1, &words, &marks), 2, "the first report stores both");
        assert_eq!(board.publish_row(1, &words, &marks), 0, "the same row stores nothing");
        words[3] = 0;
        assert_eq!(board.publish_row(1, &words, &marks), 1, "a word that moves is stored");
        assert_eq!(board.cell_ready_generation(1, 3), 0, "and reads as stored");
        assert_eq!(board.marked_by(4, 8), Some(1), "the mark that did not move stands");
    }
}
