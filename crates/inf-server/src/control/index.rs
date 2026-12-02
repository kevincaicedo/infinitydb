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
//! The last two rows are [`CatalogWriter::commit`], the one tail of every
//! acceptance the writer swaps for, namespace requests included: its three
//! cut points stop the writer before the swap, after it and after the
//! answer, as a power cut would.

use std::borrow::Cow;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64};
// denylist-allow: the control inbox's receiver (ADR-0015 D3), read by its one host alone.
use std::sync::mpsc;

use inf_log::meta::write_meta;
use inf_store::ddl::{
    self, AnswerSlot, DdlVerdict, IndexDeclared, IndexRebuilt, IndexRefusal, IndexRetired,
    IndexVerdict, RefusalFamily, Requested, TakenEpoch, Verdict,
};
use inf_store::limits::{INDEX_GENERATIONS_EXHAUSTED, INDEX_IDS_EXHAUSTED};
use inf_store::{
    IndexBook, IndexCatalog, IndexDeclaration, IndexDelta, IndexId, IndexPair, IndexRebuild,
    Readiness, ReadinessDelta,
};
use inf_wire::{Domain, Refusal};

use super::{CatalogWriter, ControlHandle, ControlMsg, DdlGauges, DdlTicket, IndexBoard, Ordering};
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

    fn publish(&self, section: &IndexCatalog) {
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
    /// Asks the writer to declare `declaration` (ADR-0216 D3 step 3); the
    /// token reads the answer. Its pair is the one `id` and `generation`
    /// hold: the writer accepts only the counters' next pair, so a
    /// declaration built from any other values is refused `NotNext`.
    #[must_use]
    pub fn request_index_create(
        &self,
        declaration: IndexDeclaration,
        id: IndexIdReservation<'_>,
        generation: IndexGenerationReservation<'_>,
    ) -> Requested<IndexDeclared> {
        let IndexIdReservation { .. } = id;
        let IndexGenerationReservation { .. } = generation;
        let (slot, requested) = ddl::answer_slot(declaration.pair());
        self.send_index(IndexDelta::Create(declaration), slot);
        requested
    }

    /// Asks the writer to retire the record of exactly `pair`.
    #[must_use]
    pub fn request_index_retire(&self, pair: IndexPair) -> Requested<IndexRetired> {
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
    /// Every slot's hint from `book`, whole: a slot is a rank, so a record
    /// that leaves moves the ranks after it (ADR-0216 D20).
    fn publish_hints(&self, book: &IndexBook) {
        for (slot, word) in self.hints.iter().enumerate() {
            word.store(book.hint(slot), Ordering::Release);
        }
    }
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

/// A cut's error: the writer stops at `point` as a power cut would stop it.
/// The host that drains the detached inbox boots from the disk; on the
/// control thread it is the fail-stop.
fn cut(point: &'static str) -> std::io::Error {
    std::io::Error::other(format!("fault point {point}: the catalog writer stops here"))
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
            // Canary: a refusal writes the payload it did not move.
            if cfg!(inf_canary_idx_refusal_writes) {
                self.swap(&self.payload(), fs, data_dir)?;
            }
            let published = self.grants.publish();
            self.epochs.answer(taken, Some(slot), verdict, published);
            return Ok(());
        }
        self.tombstones.retire(self.handle.ckpt_board().min_published());
        let payload = self.payload();
        self.commit(taken, Some(slot), verdict, &payload, fs, data_dir)
    }

    /// The publication of one acceptance, the one tail of the writer's
    /// three acceptance paths (a namespace request, a declaration delta, an
    /// applied readiness batch): the `META` swap, then the gauges and the
    /// counters, then the slot and the word (ADR-0189 D2), then every hint
    /// (ADR-0216 D20). A cut lands at each of its three steps here and
    /// nowhere else, so every path that swaps is cut at the same three.
    ///
    /// # Errors
    /// The `META` swap failed, the host's fail-stop; or a cut fired, and
    /// the writer stops where a power cut would stop it.
    pub(super) fn commit<F: inf_log::fs::SegmentFs, R: RefusalFamily>(
        &mut self,
        taken: TakenEpoch,
        slot: Option<AnswerSlot<R>>,
        verdict: Verdict<R>,
        payload: &[u8],
        fs: &F,
        data_dir: &Path,
    ) -> std::io::Result<()> {
        if inf_foundation::fault::fire(crate::fault::CATALOG_CUT_BEFORE_SWAP) {
            return Err(cut(crate::fault::CATALOG_CUT_BEFORE_SWAP));
        }
        // Canary: the verdict is answered over a payload not yet durable.
        if cfg!(any(inf_canary_ns_answer_before_swap, inf_canary_idx_answer_before_swap)) {
            self.publish_gauges();
            let published = self.grants.publish();
            self.epochs.answer(taken, slot, verdict, published);
            return self.swap(payload, fs, data_dir);
        }
        self.swap(payload, fs, data_dir)?;
        if inf_foundation::fault::fire(crate::fault::CATALOG_CUT_AFTER_SWAP) {
            return Err(cut(crate::fault::CATALOG_CUT_AFTER_SWAP));
        }
        // Canary: only a readiness batch, the one acceptance with no slot,
        // writes the hint, so the ranks a retirement moved keep their records.
        let hints = slot.is_none() || !cfg!(inf_canary_idx_hint_patched);
        self.publish_gauges();
        self.publish_counters();
        let published = self.grants.publish();
        self.epochs.answer(taken, slot, verdict, published);
        if inf_foundation::fault::fire(crate::fault::CATALOG_CUT_AFTER_ANSWER) {
            return Err(cut(crate::fault::CATALOG_CUT_AFTER_ANSWER));
        }
        if hints {
            self.publish_hints();
        }
        Ok(())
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

    /// The counters of the book as `META` now holds it.
    fn publish_counters(&self) {
        self.handle.index_counters.publish(self.book.section());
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

    /// The one `META` swap. Nothing of it is published before it returns.
    pub(super) fn swap<F: inf_log::fs::SegmentFs>(
        &self,
        payload: &[u8],
        fs: &F,
        data_dir: &Path,
    ) -> std::io::Result<()> {
        // Canary: the hint names a generation whose `Ready` is not durable.
        if cfg!(inf_canary_idx_hint_before_swap) {
            self.publish_hints();
        }
        write_meta(fs, data_dir, payload)
    }

    /// The hint of the book as `META` now holds it.
    pub(super) fn publish_hints(&self) {
        self.handle.index_board.publish_hints(&self.book);
    }
}
