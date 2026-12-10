//! `INF.QL` on its coordinator (ADR-0141 D4; ADR-0142 D1, A1.3; ADR-0143
//! A2): `INF.QL '<statement>' [cursor]` compiled on the connection's cell,
//! one leg at every cell (this cell's run in place), each leg's reply
//! decoded and its documents checked where they enter, the legs merged in
//! the total order T under the safe bound, and one page written:
//! `[cursor or null, [key, document, …]]`, the same bytes in RESP2 and
//! RESP3 but for the null.
//!
//! The page is decided before its first byte: the merge runs to its close,
//! refilling the leg that set the bound, and only then is the frame written,
//! the cursor in it. A refusal, a leg's error or a broken invariant answers
//! one line and no page; every line is written by one match
//! ([`QlFailure::write`]).
//!
//! Across a suspension the gather keeps owned state only: the compiled
//! statement, the legs' pairs rendered into one buffer, the merge and the
//! legs' waiters; never a store borrow or the leg frame.

use core::num::{NonZeroU16, NonZeroU32};
use core::ops::Range;
use std::io::Write as _;

use inf_doc::{CanonicalDoc, SerializeOpts, serialize_into};
use inf_fabric::{
    ItemBody, LegEnd, LegPosition, LegRefusal, QueryLeg, QueryResume, QuerySeek, decode_page_reply,
};
use inf_query::access::{AccessStep, Projection};
use inf_query::cursor::{self, CursorRefusal, CursorResume, CursorScope};
use inf_query::limits::{QL_PAGE_BYTES_MAX, QL_PAGE_ITEMS};
use inf_query::merge::{
    LegItem, LegPage, Merge, OrderKey, PageClose, PageRoom, Shipped, Step, seek_for,
};
use inf_query::page::{PageEnd, Seek};
use inf_query::partiql::{CatalogView, QlError, compile};
use inf_store::{IndexSpec, Keyspace, NsId, PkRef, SlotRouter};
use inf_wire::{Domain, Refusal};

use self::query_leg::{ERR_LEG_INTERNAL, run_here};
use super::ns_ddl::{SendRefused, send_query_leg};
use super::*;
use crate::limits::{QL_PAGE_FRAME_BYTES_MAX, QL_RECEIVERS, QL_REFILL_ROUNDS_MAX};

// A leg on its own cell: a peer's `QueryOp`, or this coordinator's own leg.
#[path = "query_leg.rs"]
pub(super) mod query_leg;

const ERR_SYNTAX: &str = "ERR syntax error";
const ERR_BAD_CURSOR: &str = "ERR invalid cursor";
const ERR_STALE: &str = "ERR stale query, re-issue the statement";
const ERR_PAGE_INTERNAL: &str = "ERR internal: query page";
const NOT_SERVED_COUNT: &str =
    "ERR 'inf.ql' COUNT(*) over an index range is not served by this build";
const NOT_SERVED_POINT: &str = "ERR 'inf.ql' a $key point is not served by this build";
const NOT_SERVED_SCAN: &str = "ERR 'inf.ql' a .SCAN statement is not served by this build";
const NOT_SERVED_STUB: &str =
    "ERR 'inf.ql' a document over one leg's bytes is not served by this build";

/// `INF.QL`'s handler: the page, or the one line of its failure.
pub(super) async fn ql<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    argv: &[&[u8]],
) -> OwnedReply {
    let answered = statement(shared, units, proto, argv).await;
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let mut w = RespWriter::new(reply.reply(), proto);
    match answered {
        Ok(page) => page.write(&mut w),
        Err(failure) => failure.write(shared, &mut w),
    }
    reply.finish()
}

/// Whether a statement's page ends it (I14): the null, or the token the
/// client sends back unchanged. Each producer maps to it in one match.
#[derive(Debug, PartialEq, Eq)]
enum PageCursor {
    Done,
    /// The encoded token, `cursor::encode`'s text.
    Resume(String),
}

impl PageCursor {
    /// The scatter merge's close: `W` becomes the token under `scope`.
    fn of_merge(
        close: PageClose,
        scope: &CursorScope,
        limit: Option<NonZeroU32>,
        emitted: u32,
    ) -> Result<PageCursor, QlFailure> {
        let w = match close {
            PageClose::Done => return Ok(PageCursor::Done),
            PageClose::Resume(w) => w,
        };
        let limit_remaining = match limit {
            Some(left) => Some(
                left.get()
                    .checked_sub(emitted)
                    .and_then(NonZeroU32::new)
                    .ok_or(QlFailure::Stuck)?,
            ),
            None => None,
        };
        let resume = CursorResume { key: &w.key, pk: &w.pk, limit_remaining, cell: None };
        cursor::encode(scope, &resume).map(PageCursor::Resume).map_err(|_| QlFailure::Stuck)
    }
}

/// One page: its cursor and the pairs it emits, each a span of `pairs`.
struct Page {
    cursor: PageCursor,
    pairs: Vec<u8>,
    emitted: Vec<Range<usize>>,
}

impl Page {
    /// The one page writer (I14): `*2`, the cursor or the null, then the
    /// body's pairs in T. The frame is at most `QL_PAGE_FRAME_BYTES_MAX`.
    fn write(&self, w: &mut RespWriter<'_>) {
        w.array_header(2);
        let token = match &self.cursor {
            // The plant: the last page's cursor written as `SCAN`'s `"0"`.
            PageCursor::Done if cfg!(inf_canary_ql_page_end_zero) => {
                w.bulk(b"0");
                1
            }
            PageCursor::Done => {
                w.null();
                0
            }
            PageCursor::Resume(text) => {
                w.bulk(text.as_bytes());
                text.len()
            }
        };
        w.array_header(2 * self.emitted.len());
        debug_assert!(frame_len(token, self.emitted.len()) <= QL_PAGE_FRAME_BYTES_MAX, "a frame");
        for span in &self.emitted {
            w.encoded(&self.pairs[span.clone()]);
        }
    }
}

/// A page frame's bytes: `*2`, the cursor's bulk, the body's header.
fn frame_len(token: usize, pairs: usize) -> usize {
    let digits = |n: usize| n.checked_ilog10().map_or(1, |d| d as usize + 1);
    4 + (1 + digits(token) + 2 + token + 2) + (1 + digits(2 * pairs) + 2)
}

/// A leg's error line, as its cell answered it.
enum LegLine {
    /// This cell's leg: the line's text.
    Here(&'static str),
    /// A peer's leg: its `Error` reply, whole.
    Peer(OwnedReply),
}

/// Every way a statement answers no page (§1.5's error table).
enum QlFailure {
    /// A word past the cursor.
    Syntax,
    /// The statement is refused: size, parse, compile, resolution.
    Statement(QlError),
    /// The token is not this statement's, or its binding moved.
    Cursor(CursorRefusal),
    /// A leg read nothing: the index cannot serve on its cell.
    Refused(LegRefusal),
    /// A leg's statement error, relayed.
    Leg(LegLine),
    /// A leg's reply that does not decode, or holds what no leg writes.
    LegInternal,
    /// The merge's progress invariant broke.
    Stuck,
    /// A send's refusal, answered whole.
    Send(OwnedReply),
    /// A statement form this build does not serve yet.
    NotServed(&'static str),
}

impl QlFailure {
    /// The one match that writes an `INF.QL` error line.
    fn write<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        self,
        shared: &Shared<O, F>,
        w: &mut RespWriter<'_>,
    ) {
        let text = match self {
            QlFailure::Syntax => ERR_SYNTAX,
            QlFailure::Statement(error) => {
                w.error_bytes(format!("ERR {error}").as_bytes());
                return;
            }
            QlFailure::Cursor(CursorRefusal::BadCursor) => ERR_BAD_CURSOR,
            QlFailure::Cursor(CursorRefusal::StaleCursor) => ERR_STALE,
            QlFailure::Refused(LegRefusal::Unbound) => ERR_STALE,
            QlFailure::Refused(LegRefusal::CapacityBusy) => {
                Refusal::CapacityBusy(Domain::Index).render()
            }
            QlFailure::Refused(LegRefusal::LimitReached) => {
                Refusal::LimitReached(Domain::Index).render()
            }
            QlFailure::Leg(LegLine::Here(line)) => line,
            QlFailure::Leg(LegLine::Peer(reply)) | QlFailure::Send(reply) => {
                w.encoded(reply.bytes());
                shared.recycle_reply_buf(reply.into_bytes());
                return;
            }
            QlFailure::LegInternal => ERR_LEG_INTERNAL,
            QlFailure::Stuck => ERR_PAGE_INTERNAL,
            QlFailure::NotServed(line) => line,
        };
        w.error(text);
    }

    /// A first round's refusals fold to one reply (§1.4): a leg's error or
    /// a broken leg first, then a moved binding, then `LimitReached` when
    /// any leg was, else `CapacityBusy`.
    fn rank(&self) -> u8 {
        match self {
            QlFailure::Refused(LegRefusal::CapacityBusy) => 0,
            QlFailure::Refused(LegRefusal::LimitReached) => 1,
            QlFailure::Refused(LegRefusal::Unbound) => 2,
            QlFailure::Syntax
            | QlFailure::Statement(_)
            | QlFailure::Cursor(_)
            | QlFailure::Leg(_)
            | QlFailure::LegInternal
            | QlFailure::Stuck
            | QlFailure::Send(_)
            | QlFailure::NotServed(_) => 3,
        }
    }
}

/// The compiler's catalog over this cell's keyspace: catalog state only
/// (ADR-0216 D13).
struct Catalog<'k>(&'k Keyspace);

impl CatalogView for Catalog<'_> {
    fn resolve_ns(&self, name: &[u8]) -> Option<NsId> {
        self.0.ns_get(name).map(|spec| spec.id)
    }

    fn index_by_name(&self, ns: NsId, name: &[u8]) -> Option<&IndexSpec> {
        self.0.idx_registry().get(ns, name)
    }

    fn indexes(&self, ns: NsId) -> impl Iterator<Item = &IndexSpec> {
        self.0.idx_registry().iter().filter(move |spec| spec.ns == ns)
    }

    fn catalog_epoch(&self) -> u64 {
        self.0.idx_registry().epoch()
    }
}

/// The statement's one page.
async fn statement<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    argv: &[&[u8]],
) -> Result<Page, QlFailure> {
    let (text, token) = match argv {
        [_, text] => (*text, None),
        [_, text, token] => (*text, Some(*token)),
        _ => return Err(QlFailure::Syntax),
    };
    let compiled = compile(text, &Catalog(&shared.store.borrow())).map_err(QlFailure::Statement)?;
    let access = &compiled.access;
    match (&access.step, access.projection) {
        (AccessStep::IndexRange { .. }, Projection::Documents) => {}
        (AccessStep::IndexRange { .. }, Projection::Count) => {
            return Err(QlFailure::NotServed(NOT_SERVED_COUNT));
        }
        (AccessStep::PkGet { .. }, _) => return Err(QlFailure::NotServed(NOT_SERVED_POINT)),
        (AccessStep::Scan, _) => return Err(QlFailure::NotServed(NOT_SERVED_SCAN)),
    }
    let cells = NonZeroU16::new(shared.cells).ok_or(QlFailure::Stuck)?;
    let scope = CursorScope::of_statement(text, access, cells).ok_or(QlFailure::Stuck)?;
    let resumed = match token {
        Some(token) => {
            Some(cursor::decode(token, &scope).map_err(|e| QlFailure::Cursor(e.refusal()))?)
        }
        None => None,
    };
    let limit = resumed.as_ref().map_or(scope.limit, |c| c.resume().limit_remaining);
    let w = resumed.as_ref().map(|c| c.resume()).map(|r| Derive::of(shared).order_key(r.key, r.pk));
    let ask = Ask {
        program: compiled.program.as_bytes(),
        chunk: (2 * QL_PAGE_ITEMS).div_ceil(u32::from(cells.get())),
        limit,
    };
    let mut gather = Gather::new(cells);
    let legs = gather.first_round(shared, units, proto, &ask, w.as_ref()).await?;
    let room = PageRoom {
        items: QL_PAGE_ITEMS,
        limit_remaining: limit.map(NonZeroU32::get),
        bytes: QL_PAGE_BYTES_MAX,
    };
    let rounds = QL_REFILL_ROUNDS_MAX.min(QL_RECEIVERS.saturating_sub(u32::from(cells.get())));
    let mut merge = Merge::new(legs, room, rounds);
    let (close, emitted) = gather.merge(shared, units, proto, &ask, &mut merge).await?;
    let cursor = PageCursor::of_merge(close, &scope, limit, merge.emitted())?;
    Ok(Page { cursor, pairs: gather.pairs, emitted })
}

/// What every leg of a page is asked: the program, its chunk of items and
/// the statement's `LIMIT` left.
struct Ask<'p> {
    program: &'p [u8],
    chunk: u32,
    limit: Option<NonZeroU32>,
}

impl Ask<'_> {
    /// The leg to `cell` from `w`, the seek its cell takes (ADR-0141 D4).
    fn leg<'a>(&'a self, cell: CellId, w: Option<&'a OrderKey>, emitted: u32) -> QueryLeg<'a> {
        let resume =
            w.map(|w| QueryResume { seek: seek_of(seek_for(w, cell)), key: &w.key, pk: &w.pk });
        let limit =
            self.limit.and_then(|left| left.get().checked_sub(emitted)).and_then(NonZeroU32::new);
        QueryLeg::Range { program: self.program, resume, items: self.chunk, limit }
    }
}

fn seek_of(seek: Seek) -> QuerySeek {
    match seek {
        Seek::After => QuerySeek::After,
        Seek::Within => QuerySeek::Within,
        Seek::At => QuerySeek::At,
    }
}

/// A position's place in T: its entry's ref and its cell are functions of
/// the primary key, re-derived here (ADR-0141 D2).
struct Derive {
    hasher: inf_foundation::KeyHasher,
    router: SlotRouter,
}

impl Derive {
    fn of<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        shared: &Shared<O, F>,
    ) -> Derive {
        Derive { hasher: shared.hasher, router: shared.router }
    }

    fn order_key(&self, key: &[u8], pk: &[u8]) -> OrderKey {
        OrderKey {
            key: key.to_vec(),
            entry_ref: PkRef::from_key_hash(self.hasher.hash(pk)),
            cell: self.router.cell_of(SlotRouter::slot_of(pk)),
            pk: pk.to_vec(),
        }
    }

    /// A leg's position, refused when its pk's cell is not the leg's: a
    /// leg reads its own cell's tree alone.
    fn at(&self, cell: CellId, at: LegPosition<'_>) -> Result<OrderKey, QlFailure> {
        let key = self.order_key(at.key, at.pk);
        // The plant: a pk of another cell is taken as the leg's.
        if key.cell != cell && !cfg!(inf_canary_ql_gather_foreign_pk) {
            return Err(QlFailure::LegInternal);
        }
        Ok(key)
    }
}

/// One leg's current page, as spans of the gather's pairs, and the next the
/// merge has not consumed: the merge consumes a leg's items in order.
#[derive(Default)]
struct LegSpans {
    spans: Vec<Range<usize>>,
    next: usize,
}

/// A page's gather: every leg's pairs, rendered where they entered.
struct Gather {
    /// `$<k>\r\n<key>\r\n$<d>\r\n<document>\r\n`, one span an inline item.
    pairs: Vec<u8>,
    /// By cell.
    legs: Vec<LegSpans>,
    /// One document's text, reused.
    text: Vec<u8>,
}

impl Gather {
    fn new(cells: NonZeroU16) -> Gather {
        let legs = (0..cells.get()).map(|_| LegSpans::default()).collect();
        Gather { pairs: Vec::new(), legs, text: Vec::new() }
    }

    /// The first round: a leg at every cell, the peers' sent first and this
    /// cell's run while they travel; every leg is settled before the round
    /// answers, and a refused round folds to one reply (§1.4). A send with
    /// every unit out settles the oldest leg in flight and sends again.
    async fn first_round<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Rc<Shared<O, F>>,
        units: &GateUnits,
        proto: Protocol,
        ask: &Ask<'_>,
        w: Option<&OrderKey>,
    ) -> Result<Vec<LegPage>, QlFailure> {
        let mut answers: Vec<Option<Result<LegPage, QlFailure>>> =
            (0..shared.cells).map(|_| None).collect();
        let mut pending = Vec::new();
        for cell in (0..shared.cells).map(CellId).filter(|&cell| cell != shared.cell) {
            loop {
                match send_query_leg(shared, units, cell, ask.leg(cell, w, 0)).await {
                    Ok(waiter) => pending.push((cell, waiter)),
                    Err(SendRefused::NoUnit) if !pending.is_empty() => {
                        let (at, waiter) = pending.remove(0);
                        let settled = self.settle(shared, at, waiter.await);
                        answers[usize::from(at.0)] = Some(settled);
                        continue;
                    }
                    Err(refused) => {
                        let reply = refused.into_reply(shared, proto);
                        answers[usize::from(cell.0)] = Some(Err(QlFailure::Send(reply)));
                    }
                }
                break;
            }
        }
        let here = self.here(shared, shared.cell, ask.leg(shared.cell, w, 0));
        answers[usize::from(shared.cell.0)] = Some(here);
        for (at, waiter) in pending {
            let settled = self.settle(shared, at, waiter.await);
            answers[usize::from(at.0)] = Some(settled);
        }
        fold(answers)
    }

    /// The merge's steps to its close: each emitted item's span, a refill
    /// sent to its leg and answered before the next step.
    async fn merge<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Rc<Shared<O, F>>,
        units: &GateUnits,
        proto: Protocol,
        ask: &Ask<'_>,
        merge: &mut Merge,
    ) -> Result<(PageClose, Vec<Range<usize>>), QlFailure> {
        let mut emitted = Vec::new();
        loop {
            match merge.step() {
                Step::Emit(item) => emitted.push(self.take(&item)?),
                Step::FetchStub(_) => return Err(QlFailure::NotServed(NOT_SERVED_STUB)),
                Step::Refill { cell, from } => {
                    let from = from.map(|(f, _)| f);
                    // The refill's seek is `seek_for` of its own cell: `Within`.
                    let leg = ask.leg(cell, from.as_ref(), merge.emitted());
                    let page = self.one_leg(shared, units, proto, cell, leg).await?;
                    merge.refilled(page);
                }
                Step::Close(close) => return Ok((close, emitted)),
                Step::Stuck => return Err(QlFailure::Stuck),
            }
        }
    }

    /// One leg alone, a refill: run here or sent and awaited.
    async fn one_leg<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Rc<Shared<O, F>>,
        units: &GateUnits,
        proto: Protocol,
        cell: CellId,
        leg: QueryLeg<'_>,
    ) -> Result<LegPage, QlFailure> {
        if cell == shared.cell {
            return self.here(shared, cell, leg);
        }
        match send_query_leg(shared, units, cell, leg).await {
            Ok(waiter) => self.settle(shared, cell, waiter.await),
            Err(refused) => Err(QlFailure::Send(refused.into_reply(shared, proto))),
        }
    }

    /// This cell's leg, run in place and decoded from the frame.
    fn here<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        cell: CellId,
        leg: QueryLeg<'_>,
    ) -> Result<LegPage, QlFailure> {
        let derive = Derive::of(shared);
        let read = |answer: Result<&[u8], &'static str>| match answer {
            Ok(bytes) => self.ingest(&derive, cell, bytes),
            Err(line) => Err(QlFailure::Leg(LegLine::Here(line))),
        };
        run_here(shared, leg, read).unwrap_or(Err(QlFailure::LegInternal))
    }

    /// A peer leg's outcome, read by its type (ADR-0190 D3): `Success`
    /// bytes are its page, `Error` its statement's line; any other outcome
    /// is no leg reply.
    fn settle<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        cell: CellId,
        outcome: OwnedOutcome,
    ) -> Result<LegPage, QlFailure> {
        match outcome {
            OwnedOutcome::Reply(reply) if reply.is_error() => {
                Err(QlFailure::Leg(LegLine::Peer(reply)))
            }
            OwnedOutcome::Reply(reply) => {
                let page = self.ingest(&Derive::of(shared), cell, reply.bytes());
                shared.recycle_reply_buf(reply.into_bytes());
                page
            }
            OwnedOutcome::Ok
            | OwnedOutcome::Int(_)
            | OwnedOutcome::Nil
            | OwnedOutcome::Bool(_)
            | OwnedOutcome::Err(_)
            | OwnedOutcome::Stream { .. } => Err(QlFailure::LegInternal),
        }
    }

    /// A leg's reply where it enters: decoded whole, each position placed in
    /// T and held to the leg's cell, each inline document checked
    /// (`CanonicalDoc::validate`) and rendered as its pair, measured for `B`.
    fn ingest(
        &mut self,
        derive: &Derive,
        cell: CellId,
        bytes: &[u8],
    ) -> Result<LegPage, QlFailure> {
        let reply = decode_page_reply(bytes).map_err(|_| QlFailure::LegInternal)?;
        let end = match reply.end {
            LegEnd::Exhausted => PageEnd::Exhausted,
            LegEnd::Limit => PageEnd::Limit,
            LegEnd::Budget => PageEnd::Budget,
            LegEnd::Refused(refusal) => return Err(QlFailure::Refused(refusal)),
        };
        let frontier = reply.frontier.map(|at| derive.at(cell, at)).transpose()?;
        let mut items = Vec::with_capacity(reply.items.len());
        let mut spans = Vec::with_capacity(reply.items.len());
        for item in &reply.items {
            let at = derive.at(cell, item.at)?;
            let shipped = match item.body {
                ItemBody::Inline(stored) => {
                    let span = self.render(item.at.pk, stored)?;
                    let encoded_len = span.len() as u64;
                    spans.push(span);
                    Shipped::Inline { encoded_len }
                }
                ItemBody::Stub { stored_len } => {
                    spans.push(0..0);
                    Shipped::Stub { stored_len }
                }
            };
            items.push(LegItem { at, shipped });
        }
        self.legs[usize::from(cell.0)] = LegSpans { spans, next: 0 };
        Ok(LegPage { cell, end, items, frontier })
    }

    /// One document's pair: its key's bulk and the bulk `JSON.GET <key>`
    /// answers, the document's compact text.
    fn render(&mut self, pk: &[u8], stored: &[u8]) -> Result<Range<usize>, QlFailure> {
        let doc = CanonicalDoc::validate(stored).map_err(|_| QlFailure::LegInternal)?;
        self.text.clear();
        serialize_into(&doc.tape(), &SerializeOpts::default(), &mut self.text);
        let start = self.pairs.len();
        for bulk in [pk, &self.text] {
            let _ = write!(self.pairs, "${}\r\n", bulk.len());
            self.pairs.extend_from_slice(bulk);
            self.pairs.extend_from_slice(b"\r\n");
        }
        Ok(start..self.pairs.len())
    }

    /// The span of the item the merge emitted: its leg's next.
    fn take(&mut self, item: &LegItem) -> Result<Range<usize>, QlFailure> {
        let leg = &mut self.legs[usize::from(item.at.cell.0)];
        let span = leg.spans.get(leg.next).cloned().ok_or(QlFailure::Stuck)?;
        leg.next += 1;
        // An inline pair opens with its key's bulk: `$<len>\r\n` and the pk.
        let head = 1 + item.at.pk.len().checked_ilog10().map_or(1, |d| d as usize + 1) + 2;
        debug_assert!(
            span.is_empty() || self.pairs[span.start + head..].starts_with(&item.at.pk),
            "the emitted span is its leg's next pair"
        );
        Ok(span)
    }
}

/// A first round's answers in cell order: every leg's page, or the
/// round's one failure by [`QlFailure::rank`], the first in cell order of
/// the highest rank.
fn fold(answers: Vec<Option<Result<LegPage, QlFailure>>>) -> Result<Vec<LegPage>, QlFailure> {
    let mut legs = Vec::with_capacity(answers.len());
    let mut failure: Option<QlFailure> = None;
    for answer in answers {
        match answer.ok_or(QlFailure::Stuck).and_then(|answer| answer) {
            Ok(page) => legs.push(page),
            Err(found) => {
                if failure.as_ref().is_none_or(|kept| found.rank() > kept.rank()) {
                    failure = Some(found);
                }
            }
        }
    }
    match failure {
        Some(failure) => Err(failure),
        None => Ok(legs),
    }
}

#[cfg(test)]
#[path = "query_tests.rs"]
mod query_tests;
