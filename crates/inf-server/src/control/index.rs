//! The catalog writer's index half (ADR-0216 D20, ADR-0215 D3): the
//! hint the writer derives on the readiness board, the readiness
//! deltas it takes in batches, and the payload's index section, the book.
//!
//! | Step | Event | Effect |
//! |---|---|---|
//! | idle | a batch that applies none | counted; the book, `META` and the hint as before |
//! | idle | a batch that applies one | the book moves, then its payload is shaped |
//! | moved | the `META` swap returns | the word moves, then every hint slot is the book's |
//! | moved | the swap fails | the host's fail-stop: the hint names nothing that is not durable |

use std::borrow::Cow;
use std::path::Path;
// denylist-allow: the control inbox's receiver (ADR-0015 D3), read by its one host alone.
use std::sync::mpsc;

use inf_log::meta::write_meta;
use inf_store::ddl::{AnswerSlot, DdlVerdict};
use inf_store::{IndexBook, IndexCatalog, Readiness, ReadinessDelta};

use super::{CatalogWriter, ControlMsg, DdlGauges, IndexBoard, Ordering};
use crate::limits::READINESS_PAIRS_PER_SWAP_MAX;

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
    /// Cell 0's readiness deltas: each judged against the book in order,
    /// one swap for what they applied. A batch that applied none takes no
    /// epoch and writes nothing (ADR-0216 D20).
    ///
    /// # Errors
    /// The `META` swap failed: the host's fail-stop.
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
        self.swap(&payload, fs, data_dir)?;
        self.publish_gauges();
        let published = self.grants.publish();
        self.epochs.answer(taken, None::<AnswerSlot>, DdlVerdict::Accepted, published);
        self.publish_hints();
        Ok(())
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
