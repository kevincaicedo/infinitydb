//! A leg's reply held whole until its page is written, and the inline
//! documents in it, each admitted where the reply enters (ADR-0241 D2.4):
//! the reply at most one chunk long and held at most one chunk's capacity,
//! or one whole stored document for a fetch read whole on its coordinator's
//! cell, under the reply limit's receipt alone;
//! every position placed in T and held to its leg's cell; the page strictly
//! in T, none of it past its frontier; and each inline document checked as a
//! canonical tape and measured for `B`. The fields are this module's, so a
//! stored document is read back as a tape only through [`HeldReply::pair`],
//! from bytes [`HeldReply::admit`] checked.

use core::num::NonZeroU32;
use core::ops::Range;

use inf_doc::{CanonicalDoc, LentEmit, LentMeasureStep, SerializeOpts, StepBudget, TapeDoc};
use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_fabric::{ItemBody, LegEnd, ScanEnd, ScanPosition, decode_page_reply, decode_scan_reply};
use inf_foundation::CellId;
use inf_query::limits::QL_PAGE_BYTES_MAX;
use inf_query::merge::{ItemHandle, LegItem, LegPage, OrderKey, ReplyHandle, Shipped};
use inf_query::page::PageEnd;

use super::{Derive, QlFailure, bulk_len};
use crate::limits::{QL_FETCH_HERE_BYTES_MAX, QL_LEG_HEADER_BYTES_MAX};
use crate::plane::stream_producer::WithinReplyLimit;

// A pooled buffer a leg's reply is copied into grows to at most one chunk,
// since std doubles a buffer or takes the length asked and twice the largest
// kept buffer is within one; `admit` checks the capacity it holds all the same.
const _: () = assert!(2 * crate::plane::REPLY_POOL_BUF_CAP <= REPLY_CHUNK_BYTES_MAX);

/// What a reply may hold where it enters (ADR-0241 D2.4).
#[derive(Debug)]
pub(super) enum Bound {
    /// A leg's reply, from a peer or this cell's leg frame, and a fetch's
    /// read within one leg's bytes, here or a peer's: one chunk.
    Chunk,
    /// A fetch read whole on this cell: its head and its one item at its
    /// widest, a whole stored document's (`QL_FETCH_HERE_BYTES_MAX`). Its
    /// one way in is the reply limit's receipt for that read.
    FetchHere(WithinReplyLimit),
}

impl Bound {
    fn bytes(&self) -> usize {
        match self {
            Bound::Chunk => REPLY_CHUNK_BYTES_MAX,
            Bound::FetchHere(_) => QL_LEG_HEADER_BYTES_MAX + QL_FETCH_HERE_BYTES_MAX,
        }
    }
}

/// A leg's reply as its receiver: the bytes, at most its bound's capacity,
/// and each inline document's place in them.
pub(super) struct HeldReply {
    bytes: Vec<u8>,
    docs: Vec<HeldDoc>,
}

/// An inline document where its reply holds it: its pk's and its stored
/// bytes' spans, and its pair's length as the page writer writes it.
struct HeldDoc {
    pk: Range<usize>,
    stored: Range<usize>,
    encoded_len: u64,
}

/// One emitted item as the page writer reads it.
pub(super) struct Pair<'h> {
    pub(super) pk: &'h [u8],
    pub(super) doc: TapeDoc<'h>,
    /// The pair's bytes `B` was charged.
    pub(super) encoded_len: u64,
}

/// One measure step walks a whole document: a leg's is at most one chunk.
const MEASURE_WHOLE: StepBudget =
    StepBudget { bytes_max: NonZeroU32::MAX, nodes_max: NonZeroU32::MAX };

/// A refused reply: why, and its buffer for the caller to give back.
pub(super) type Refused = (QlFailure, Vec<u8>);

impl HeldReply {
    /// The one constructor: `bytes`, the reply of `cell`'s leg, admitted as
    /// the gather's `reply`th receiver with its page under `bound`, or
    /// refused whole. A refused reply leaves nothing behind: no document, no
    /// receiver.
    pub(super) fn admit(
        bytes: Vec<u8>,
        derive: &Derive,
        (cell, reply): (CellId, u32),
        after: Option<&OrderKey>,
        bound: Bound,
    ) -> Result<(HeldReply, LegPage), Refused> {
        let bytes = within(bytes, &bound).map_err(|bytes| (QlFailure::LegInternal, bytes))?;
        let mut docs = Vec::new();
        match page_of(&bytes, derive, (cell, after), reply, &mut docs) {
            Ok(page) => Ok((HeldReply { bytes, docs }, page)),
            Err(failure) => Err((failure, bytes)),
        }
    }

    /// A scan leg's reply (ADR-0237 A2.3), the bytes of `cell`'s leg sent
    /// `work` and `items`, admitted as a receiver of one chunk, or refused
    /// whole: each item a record of `cell`'s, each inline document checked
    /// and measured where it enters, and the page's pairs within `B`. A
    /// stub's pk and the reply's `next` are copied out, so its receiver
    /// holds nothing the page reads once its documents are written, and can
    /// go back before a stub's fetch (ADR-0241 D2.3).
    pub(super) fn admit_scan(
        bytes: Vec<u8>,
        derive: &Derive,
        cell: CellId,
        (work, items): (NonZeroU32, NonZeroU32),
    ) -> Result<(HeldReply, ScanHeld), Refused> {
        let bytes =
            within(bytes, &Bound::Chunk).map_err(|bytes| (QlFailure::LegInternal, bytes))?;
        let mut docs = Vec::new();
        match scan_of(&bytes, derive, cell, (work, items), &mut docs) {
            Ok(held) => Ok((HeldReply { bytes, docs }, held)),
            Err(failure) => Err((failure, bytes)),
        }
    }

    /// The inline documents this reply holds, each item's handle under
    /// `reply`, in the order its leg read them.
    pub(super) fn handles(&self, reply: u32) -> impl Iterator<Item = ItemHandle> {
        (0..self.docs.len() as u32).map(move |item| ItemHandle::new(reply, item))
    }

    /// Whether `item` names one of this reply's inline documents.
    pub(super) fn holds(&self, item: u32) -> bool {
        usize::try_from(item).is_ok_and(|at| at < self.docs.len())
    }

    /// The `item`th inline document's pk and tape, read from the bytes
    /// [`admit`](Self::admit) checked: the query path's one
    /// `TapeDoc::from_validated_bytes`. `item` is one [`holds`](Self::holds)
    /// admitted.
    pub(super) fn pair(&self, item: u32) -> Pair<'_> {
        let held = &self.docs[item as usize];
        Pair {
            pk: &self.bytes[held.pk.clone()],
            doc: TapeDoc::from_validated_bytes(&self.bytes[held.stored.clone()]),
            encoded_len: held.encoded_len,
        }
    }

    /// The bytes this reply holds while its statement lives: its buffer's
    /// capacity, at most its bound.
    pub(super) fn capacity(&self) -> u64 {
        self.bytes.capacity() as u64
    }

    /// The plant `inf_canary_ql_gather_held_doubled`'s growth: the buffer
    /// keeps twice its capacity, as one grown by doubling would.
    pub(super) fn grow_doubled(&mut self) {
        self.bytes.reserve_exact(self.bytes.capacity());
    }

    /// The reply's buffer, for its pool once its page is written.
    pub(super) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// The reply's buffer taken for its pool, from a holder whose own drop
    /// still runs: nothing of the reply is left to read.
    pub(super) fn take_bytes(&mut self) -> Vec<u8> {
        self.docs.clear();
        core::mem::take(&mut self.bytes)
    }
}

/// A reply held within `bound`, or its buffer handed back. A leg's reply
/// travels inline, at most one chunk (ADR-0241 D2.4): a longer one is no
/// leg's. A fetch read whole on its coordinator's cell travels no fabric:
/// its bound is one whole stored document. A receiver is billed by
/// capacity, and its bound is the reply's: a buffer grown past it gives
/// back its spare bytes, and one that stays past it is refused, so the
/// bound holds by this check, not by the allocator's growth rule.
/// Shrinking moves the bytes, so it comes before any span is taken.
fn within(mut bytes: Vec<u8>, bound: &Bound) -> Result<Vec<u8>, Vec<u8>> {
    let bound = bound.bytes();
    if bytes.len() > bound {
        return Err(bytes);
    }
    if bytes.capacity() > bound {
        bytes.shrink_to(bytes.len());
    }
    if bytes.capacity() > bound {
        return Err(bytes);
    }
    Ok(bytes)
}

/// What a scan page reads of its leg's reply once admitted: its end, where
/// a next leg on its cell starts, and its stub's pk when its one item is a
/// stub; its inline documents are the receiver's.
pub(super) struct ScanHeld {
    pub(super) end: ScanEnd,
    pub(super) next: Option<ScanPosition>,
    pub(super) stub: Option<Vec<u8>>,
}

/// A scan leg's reply read under the bounds it was sent, each item held to
/// the leg's cell, each inline document checked, measured and recorded in
/// `docs`, the pairs' bytes within `B`.
fn scan_of(
    bytes: &[u8],
    derive: &Derive,
    cell: CellId,
    (work, items): (NonZeroU32, NonZeroU32),
    docs: &mut Vec<HeldDoc>,
) -> Result<ScanHeld, QlFailure> {
    let reply = decode_scan_reply(bytes, work, items).map_err(|_| QlFailure::LegInternal)?;
    let mut stub = None;
    let mut pairs_bytes = 0u64;
    for item in &reply.body {
        // A leg walks its own cell's table: a record of another is no leg's.
        if !derive.owns(cell, item.pk) {
            return Err(QlFailure::LegInternal);
        }
        match item.body {
            ItemBody::Inline(stored) => {
                let doc = HeldDoc::measured(bytes, item.pk, stored)?;
                pairs_bytes += doc.encoded_len;
                docs.push(doc);
            }
            ItemBody::Stub { .. } => stub = Some(item.pk.to_vec()),
        }
    }
    // One chunk's documents are within `B` (4 MiB): a page of more is no
    // leg's.
    if pairs_bytes > QL_PAGE_BYTES_MAX {
        return Err(QlFailure::LegInternal);
    }
    Ok(ScanHeld { end: reply.end, next: reply.next, stub })
}

/// The page a leg's reply carries, each position placed in T and held to
/// the leg's cell, each inline document checked, measured and recorded in
/// `docs`, and the page's shape checked by its one constructor against the
/// position `after` the leg was sought from.
fn page_of(
    bytes: &[u8],
    derive: &Derive,
    (cell, after): (CellId, Option<&OrderKey>),
    reply: u32,
    docs: &mut Vec<HeldDoc>,
) -> Result<LegPage, QlFailure> {
    let decoded = decode_page_reply(bytes).map_err(|_| QlFailure::LegInternal)?;
    let end = match decoded.end {
        LegEnd::Exhausted => PageEnd::Exhausted,
        LegEnd::Limit => PageEnd::Limit,
        LegEnd::Budget => PageEnd::Budget,
        LegEnd::Refused(refusal) => return Err(QlFailure::Refused(refusal)),
    };
    let frontier = decoded.frontier.map(|at| derive.at(cell, at)).transpose()?;
    let mut items = Vec::with_capacity(decoded.items.len());
    for item in &decoded.items {
        let at = derive.at(cell, item.at)?;
        let shipped = match item.body {
            ItemBody::Inline(stored) => {
                let doc = HeldDoc::measured(bytes, item.at.pk, stored)?;
                let encoded_len = doc.encoded_len;
                let index = u32::try_from(docs.len()).map_err(|_| QlFailure::Stuck)?;
                docs.push(doc);
                Shipped::Inline { encoded_len, handle: ItemHandle::new(reply, index) }
            }
            ItemBody::Stub { stored_len } => {
                Shipped::Stub { stored_len, reply: ReplyHandle::new(reply) }
            }
        };
        items.push(LegItem { at, shipped });
    }
    LegPage::new(cell, end, items, frontier, after).map_err(|_| QlFailure::LegInternal)
}

impl HeldDoc {
    /// An inline document checked and measured where it enters: its pair's
    /// length is its key's bulk and the bulk `JSON.GET <key>` answers, the
    /// document's compact text, counted by one walk and written by none.
    fn measured(bytes: &[u8], pk: &[u8], stored: &[u8]) -> Result<HeldDoc, QlFailure> {
        let text_len = measure(stored)?;
        let (Some(pk_at), Some(stored_at)) = (span_in(bytes, pk), span_in(bytes, stored)) else {
            return Err(QlFailure::LegInternal);
        };
        let encoded_len = bulk_len(pk.len() as u64) + bulk_len(text_len);
        Ok(HeldDoc { pk: pk_at, stored: stored_at, encoded_len })
    }
}

/// A document's text length as `JSON.GET` writes it, by one counting walk,
/// once the bytes are checked as a canonical document: what a peer sends is
/// checked where it enters.
fn measure(stored: &[u8]) -> Result<u64, QlFailure> {
    let doc = CanonicalDoc::validate(stored).map_err(|_| QlFailure::LegInternal)?;
    let mut walk = LentEmit::new(doc.as_bytes()).map_err(|_| QlFailure::LegInternal)?;
    // Bounded: each step visits at least one value and the document is
    // finite, so the walk ends in at most its values ÷ one step's.
    loop {
        match walk.step(stored, &SerializeOpts::default(), MEASURE_WHOLE) {
            LentMeasureStep::Yield(next) => walk = next,
            LentMeasureStep::Measured(emit) => return Ok(emit.length()),
            LentMeasureStep::Refused(..) => return Err(QlFailure::LegInternal),
        }
    }
}

/// Where `part`, a slice the decoder borrowed from `whole`, lies in it.
fn span_in(whole: &[u8], part: &[u8]) -> Option<Range<usize>> {
    let begin = part.as_ptr().addr().checked_sub(whole.as_ptr().addr())?;
    let end = begin.checked_add(part.len())?;
    (end <= whole.len()).then_some(begin..end)
}
