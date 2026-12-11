//! `INF.QL` on its coordinator (ADR-0141 D4; ADR-0142 D1, A1.3; ADR-0143
//! A2): `INF.QL '<statement>' [cursor]` compiled on the connection's cell,
//! one leg at every cell (this cell's run in place), each leg's reply
//! decoded and its documents checked and measured where they enter, the
//! legs merged in the total order T under the safe bound, and one page
//! written: `[cursor or null, [key, document, …]]`, the same bytes in RESP2
//! and RESP3 but for the null.
//!
//! The page is decided before its first byte: the merge runs to its close,
//! refilling the leg that set the bound, and only then is the frame written,
//! the cursor in it, each emitted document serialized from its stored bytes
//! there, at emission. A refusal, a leg's error or a broken invariant
//! answers one line and no page; every line is written by one match
//! ([`QlFailure::write`]).
//!
//! Across a suspension the gather keeps owned state only: the compiled
//! statement, the legs' replies held as their receivers, the merge and the
//! legs' waiters; never a store borrow or the leg frame. What a statement
//! holds is its receivers, at most a leg a cell and one a refill round of
//! one chunk each (ADR-0142 A1.3), counted in its cell's gauges (L5).

use core::num::{NonZeroU16, NonZeroU32};
use core::ops::Range;

use inf_doc::{
    CanonicalDoc, LentEmit, LentMeasureStep, SerializeOpts, StepBudget, TapeDoc, serialize_into,
};
use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_fabric::{
    ItemBody, LegEnd, LegPosition, LegRefusal, QueryLeg, QueryResume, QuerySeek, decode_page_reply,
};
use inf_query::access::{AccessStep, Projection};
use inf_query::cursor::{self, CursorRefusal, CursorResume, CursorScope, Token};
use inf_query::limits::{QL_PAGE_BYTES_MAX, QL_PAGE_ITEMS};
use inf_query::merge::{
    ItemHandle, LegItem, LegPage, Merge, OrderKey, PageClose, PageRoom, Shipped, Step, seek_for,
};
use inf_query::page::{PageEnd, Seek};
use inf_query::partiql::{CatalogView, QlError, compile};
use inf_store::{IndexSpec, Keyspace, NsId, PkRef, SlotRouter};
use inf_wire::{Domain, Refusal};

use self::query_leg::{ERR_LEG_INTERNAL, run_here};
use super::ns_ddl::{SendRefused, send_query_leg};
use super::*;
use crate::limits::{QL_PAGE_FRAME_BYTES_MAX, QL_RECEIVERS, QL_REFILL_ROUNDS_MAX, decimal_digits};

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
        Ok(page) => {
            page.write(&mut w);
            page.gather.recycle(shared);
        }
        Err(failure) => failure.write(shared, &mut w),
    }
    reply.finish()
}

/// Whether a statement's page ends it: the null, or the token the
/// client sends back unchanged. Each producer maps to it in one match.
#[derive(Debug, PartialEq, Eq)]
enum PageCursor {
    Done,
    /// The encoded token: `cursor::encode` is its only constructor.
    Resume(Token),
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
        let limit_remaining = limit_left(limit, emitted)?;
        let resume = CursorResume { key: &w.key, pk: &w.pk, limit_remaining, cell: None };
        cursor::encode(scope, &resume).map(PageCursor::Resume).map_err(|_| QlFailure::Stuck)
    }
}

/// The statement's `LIMIT` left once `emitted` items are sent; `None`
/// exactly when it has none. A `LIMIT` spent or passed is no `LIMIT` left:
/// the merge closes `Done` when it is spent, so meeting one here is the
/// page's broken invariant, never a statement without a `LIMIT`.
fn limit_left(limit: Option<NonZeroU32>, emitted: u32) -> Result<Option<NonZeroU32>, QlFailure> {
    match limit {
        Some(left) => {
            let left = left.get().checked_sub(emitted).and_then(NonZeroU32::new);
            left.map(Some).ok_or(QlFailure::Stuck)
        }
        None => Ok(None),
    }
}

/// One page: its cursor and the items it emits in T, each an index of the
/// gather's held items, checked when the merge emitted it.
struct Page {
    cursor: PageCursor,
    gather: Gather,
    emitted: Vec<usize>,
}

impl Page {
    /// The one page writer: `*2`, the cursor or the null, then the
    /// body's pairs in T, each document serialized here from its stored
    /// bytes. The frame is at most `QL_PAGE_FRAME_BYTES_MAX`.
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
            PageCursor::Resume(token) => {
                w.bulk(token.as_bytes());
                token.as_bytes().len()
            }
        };
        w.array_header(2 * self.emitted.len());
        debug_assert!(frame_len(token, self.emitted.len()) <= QL_PAGE_FRAME_BYTES_MAX, "a frame");
        for &at in &self.emitted {
            self.gather.write_pair(at, w);
        }
    }
}

/// A page frame's bytes: `*2`, the cursor's bulk, the body's header.
fn frame_len(token: usize, pairs: usize) -> usize {
    4 + bulk_len(token as u64) as usize + (1 + decimal_digits(2 * pairs as u64) + 2)
}

/// A bulk's bytes over a payload of `payload` bytes: `$`, its length's
/// digits, CRLF, the payload, CRLF.
fn bulk_len(payload: u64) -> u64 {
    1 + decimal_digits(payload) as u64 + 2 + payload + 2
}

/// A leg's error line, as its cell answered it.
enum LegLine {
    /// This cell's leg: the line's text.
    Here(&'static str),
    /// A peer's leg: its `Error` reply, whole.
    Peer(OwnedReply),
}

/// Every way a statement answers no page, each one error line.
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

    /// A first round's refusals fold to one reply: a leg's error or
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

    /// A failure dropped unwritten: the reply buffer it holds goes back.
    fn release(self, recycle: &mut impl FnMut(Vec<u8>)) {
        match self {
            QlFailure::Leg(LegLine::Peer(reply)) | QlFailure::Send(reply) => {
                recycle(reply.into_bytes());
            }
            QlFailure::Syntax
            | QlFailure::Statement(_)
            | QlFailure::Cursor(_)
            | QlFailure::Refused(_)
            | QlFailure::Leg(LegLine::Here(_))
            | QlFailure::LegInternal
            | QlFailure::Stuck
            | QlFailure::NotServed(_) => {}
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
        chunk: NonZeroU32::new((2 * QL_PAGE_ITEMS.get()).div_ceil(u32::from(cells.get())))
            .ok_or(QlFailure::Stuck)?,
        limit,
    };
    let rounds = QL_REFILL_ROUNDS_MAX.min(QL_RECEIVERS.saturating_sub(u32::from(cells.get())));
    let mut gather = Gather::new(Rc::clone(&shared.node), cells, rounds);
    let legs = gather.first_round(shared, units, proto, &ask, w.as_ref()).await?;
    let room = PageRoom { items: QL_PAGE_ITEMS, limit_remaining: limit, bytes: QL_PAGE_BYTES_MAX };
    let mut merge = Merge::new(legs, room, rounds);
    let (close, emitted) = gather.merge(shared, units, proto, &ask, &mut merge).await?;
    let cursor = PageCursor::of_merge(close, &scope, limit, merge.emitted())?;
    Ok(Page { cursor, gather, emitted })
}

/// What every leg of a page is asked: the program, its chunk of items and
/// the statement's `LIMIT` left.
struct Ask<'p> {
    program: &'p [u8],
    chunk: NonZeroU32,
    limit: Option<NonZeroU32>,
}

impl Ask<'_> {
    /// The leg from `from`'s position by its seek, or from the range's
    /// start, its `LIMIT` the statement's left after `emitted` items
    /// (ADR-0141 D4): a `LIMIT` spent or passed is the page's `Stuck`.
    fn leg<'a>(
        &'a self,
        from: Option<(&'a OrderKey, Seek)>,
        emitted: u32,
    ) -> Result<QueryLeg<'a>, QlFailure> {
        let resume =
            from.map(|(at, seek)| QueryResume { seek: seek_of(seek), key: &at.key, pk: &at.pk });
        let limit = limit_left(self.limit, emitted)?;
        Ok(QueryLeg::Range { program: self.program, resume, items: self.chunk, limit })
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

/// An inline item where its receiver holds it: its pk's and its stored
/// document's bytes, and its pair's length as the page writer writes it.
struct HeldItem {
    receiver: usize,
    pk: Range<usize>,
    stored: Range<usize>,
    encoded_len: u64,
}

/// A page's gather: every leg reply it took, held whole as its receiver
/// until the page is written, and each inline item's place in it. What it
/// holds is counted in its cell's gauges while it lives (L5).
struct Gather {
    /// The legs' replies, each as it arrived: a peer's reply buffer, or the
    /// local leg's copied once out of the leg frame.
    receivers: Vec<Vec<u8>>,
    /// Every inline item received; an item's handle is its index here.
    items: Vec<HeldItem>,
    /// A leg a cell and one a refill round (ADR-0142 A1.3).
    receivers_max: usize,
    /// The receivers' capacity, this statement's share of its cell's gauge.
    held_bytes: u64,
    node: Rc<NodeInfo>,
}

/// One measure step walks a whole document: a leg's is at most one chunk.
const MEASURE_WHOLE: StepBudget =
    StepBudget { bytes_max: NonZeroU32::MAX, nodes_max: NonZeroU32::MAX };

impl Gather {
    fn new(node: Rc<NodeInfo>, cells: NonZeroU16, refill_rounds: u32) -> Gather {
        let receivers_max = usize::from(cells.get()) + refill_rounds as usize;
        let receivers = Vec::with_capacity(receivers_max);
        Gather { receivers, items: Vec::new(), receivers_max, held_bytes: 0, node }
    }

    /// The first round: a leg at every cell, the peers' sent first and this
    /// cell's run while they travel; every leg is settled before the round
    /// answers, and a refused round folds to one reply. A send with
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
        let from = |cell: CellId| w.map(|w| (w, seek_for(w, cell)));
        let mut pending = Vec::new();
        for cell in (0..shared.cells).map(CellId).filter(|&cell| cell != shared.cell) {
            let leg = match ask.leg(from(cell), 0) {
                Ok(leg) => leg,
                Err(failure) => {
                    answers[usize::from(cell.0)] = Some(Err(failure));
                    continue;
                }
            };
            loop {
                match send_query_leg(shared, units, cell, leg).await {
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
        let here =
            ask.leg(from(shared.cell), 0).and_then(|leg| self.here(shared, shared.cell, leg));
        answers[usize::from(shared.cell.0)] = Some(here);
        for (at, waiter) in pending {
            let settled = self.settle(shared, at, waiter.await);
            answers[usize::from(at.0)] = Some(settled);
        }
        fold(answers, &mut |buf| shared.recycle_reply_buf(buf))
    }

    /// The merge's steps to its close: each emitted item's place, a refill
    /// sent to its leg by the step's own seek and answered before the next.
    async fn merge<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Rc<Shared<O, F>>,
        units: &GateUnits,
        proto: Protocol,
        ask: &Ask<'_>,
        merge: &mut Merge,
    ) -> Result<(PageClose, Vec<usize>), QlFailure> {
        let mut emitted = Vec::new();
        loop {
            match merge.step() {
                Step::Emit(handle) => emitted.push(self.held(handle)?),
                Step::FetchStub(_) => return Err(QlFailure::NotServed(NOT_SERVED_STUB)),
                Step::Refill { cell, from, seek } => {
                    let leg = ask.leg(Some((&from, seek)), merge.emitted())?;
                    let page = self.one_leg(shared, units, proto, cell, leg).await?;
                    merge.refilled(page);
                }
                Step::Close(close) => return Ok((close, emitted)),
                Step::Stuck => return Err(QlFailure::Stuck),
            }
        }
    }

    /// The item the merge emitted, by the handle its receiver set: a handle
    /// this gather never set is the page's broken invariant.
    fn held(&self, handle: ItemHandle) -> Result<usize, QlFailure> {
        let at = usize::try_from(handle.index()).map_err(|_| QlFailure::Stuck)?;
        if at < self.items.len() { Ok(at) } else { Err(QlFailure::Stuck) }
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

    /// This cell's leg, run in place: its reply is copied once out of the
    /// frame, which the next leg reuses, and held as its receiver.
    fn here<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        cell: CellId,
        leg: QueryLeg<'_>,
    ) -> Result<LegPage, QlFailure> {
        let derive = Derive::of(shared);
        let read = |answer: Result<&[u8], &'static str>| match answer {
            Ok(bytes) => {
                let mut receiver = shared.take_reply_buf();
                receiver.extend_from_slice(bytes);
                self.ingest(&derive, cell, receiver)
            }
            Err(line) => Err(QlFailure::Leg(LegLine::Here(line))),
        };
        run_here(shared, leg, read).unwrap_or(Err(QlFailure::LegInternal))
    }

    /// A peer leg's outcome, read by its type (ADR-0190 D3): `Success`
    /// bytes are its page, held as their receiver; `Error` its statement's
    /// line; any other outcome is no leg reply.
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
                self.ingest(&Derive::of(shared), cell, reply.into_bytes())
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
    /// T and held to the leg's cell, each inline document checked and
    /// measured for `B`; then the reply is held whole as its receiver. A
    /// refused reply leaves no item of it behind.
    fn ingest(
        &mut self,
        derive: &Derive,
        cell: CellId,
        receiver: Vec<u8>,
    ) -> Result<LegPage, QlFailure> {
        let items_before = self.items.len();
        match self.items_of(derive, cell, &receiver) {
            Ok(page) => {
                self.hold(receiver);
                Ok(page)
            }
            Err(failure) => {
                self.items.truncate(items_before);
                Err(failure)
            }
        }
    }

    /// The page a leg's reply carries, its inline items held by their place
    /// in `bytes`, the receiver this gather is about to hold.
    fn items_of(
        &mut self,
        derive: &Derive,
        cell: CellId,
        bytes: &[u8],
    ) -> Result<LegPage, QlFailure> {
        // A leg's reply travels inline, at most one chunk (ADR-0142 A1.3):
        // a longer one is no leg's, and a receiver's bound holds by this.
        if bytes.len() > REPLY_CHUNK_BYTES_MAX {
            return Err(QlFailure::LegInternal);
        }
        let reply = decode_page_reply(bytes).map_err(|_| QlFailure::LegInternal)?;
        let end = match reply.end {
            LegEnd::Exhausted => PageEnd::Exhausted,
            LegEnd::Limit => PageEnd::Limit,
            LegEnd::Budget => PageEnd::Budget,
            LegEnd::Refused(refusal) => return Err(QlFailure::Refused(refusal)),
        };
        let frontier = reply.frontier.map(|at| derive.at(cell, at)).transpose()?;
        let receiver = self.receivers.len();
        let mut items = Vec::with_capacity(reply.items.len());
        for item in &reply.items {
            let at = derive.at(cell, item.at)?;
            let shipped = match item.body {
                ItemBody::Inline(stored) => self.measured(receiver, bytes, item.at.pk, stored)?,
                ItemBody::Stub { stored_len } => Shipped::Stub { stored_len },
            };
            items.push(LegItem { at, shipped });
        }
        Ok(LegPage { cell, end, items, frontier })
    }

    /// An inline item checked and measured where it enters: its pair's
    /// length is its key's bulk and the bulk `JSON.GET <key>` answers, the
    /// document's compact text, counted by one walk and written by none.
    fn measured(
        &mut self,
        receiver: usize,
        bytes: &[u8],
        pk: &[u8],
        stored: &[u8],
    ) -> Result<Shipped, QlFailure> {
        let text_len = measure(stored)?;
        let (Some(pk_at), Some(stored_at)) = (span_in(bytes, pk), span_in(bytes, stored)) else {
            return Err(QlFailure::LegInternal);
        };
        let encoded_len = bulk_len(pk.len() as u64) + bulk_len(text_len);
        let handle =
            ItemHandle::new(u32::try_from(self.items.len()).map_err(|_| QlFailure::Stuck)?);
        self.items.push(HeldItem { receiver, pk: pk_at, stored: stored_at, encoded_len });
        Ok(Shipped::Inline { encoded_len, handle })
    }

    /// Holds a leg's reply as its receiver until the page is written, its
    /// capacity added to the cell's held bytes and, past it, its high-water.
    fn hold(&mut self, mut receiver: Vec<u8>) {
        debug_assert!(self.receivers.len() < self.receivers_max, "a leg a cell, one a round");
        // The plant: a receiver keeps twice its reply's capacity, as a
        // buffer grown by doubling would.
        if cfg!(inf_canary_ql_gather_held_doubled) {
            receiver.reserve_exact(receiver.capacity());
        }
        let capacity = receiver.capacity() as u64;
        self.held_bytes += capacity;
        let node = &self.node;
        node.query_gather_held_bytes.set(node.query_gather_held_bytes.get() + capacity);
        if self.held_bytes > node.query_gather_held_bytes_max.get() {
            node.query_gather_held_bytes_max.set(self.held_bytes);
        }
        self.receivers.push(receiver);
    }

    /// One emitted item's pair, written at emission: its key's bulk, then
    /// its document's text serialized from the stored bytes checked where
    /// they entered, the bulk `JSON.GET <key>` answers.
    fn write_pair(&self, at: usize, w: &mut RespWriter<'_>) {
        let item = &self.items[at];
        let bytes = &self.receivers[item.receiver];
        let begin = w.buffered_bytes();
        w.bulk(&bytes[item.pk.clone()]);
        let doc = TapeDoc::from_validated_bytes(&bytes[item.stored.clone()]);
        w.bulk_patched(|out| serialize_into(&doc, &SerializeOpts::default(), out));
        let written = (w.buffered_bytes() - begin) as u64;
        debug_assert_eq!(written, item.encoded_len, "`B` charged the pair the page wrote");
    }

    /// The page is written: its receivers go back to the reply pool.
    fn recycle<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        mut self,
        shared: &Shared<O, F>,
    ) {
        self.items.clear();
        for receiver in self.receivers.drain(..) {
            shared.recycle_reply_buf(receiver);
        }
    }
}

impl Drop for Gather {
    /// The statement ends: what it held leaves its cell's gauge.
    fn drop(&mut self) {
        let node = &self.node;
        let held = node.query_gather_held_bytes.get();
        debug_assert!(held >= self.held_bytes, "the cell's sum holds each statement's");
        node.query_gather_held_bytes.set(held.saturating_sub(self.held_bytes));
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

/// A first round's answers in cell order: every leg's page, or the
/// round's one failure by [`QlFailure::rank`], the first in cell order of
/// the highest rank. Each failure not kept gives its reply buffer back.
fn fold(
    answers: Vec<Option<Result<LegPage, QlFailure>>>,
    recycle: &mut impl FnMut(Vec<u8>),
) -> Result<Vec<LegPage>, QlFailure> {
    let mut legs = Vec::with_capacity(answers.len());
    let mut failure: Option<QlFailure> = None;
    for answer in answers {
        match answer.ok_or(QlFailure::Stuck).and_then(|answer| answer) {
            Ok(page) => legs.push(page),
            Err(found) => {
                // The plant: the first failure in cell order is kept,
                // whatever its rank.
                let outranks = if cfg!(inf_canary_ql_round_rank_first) {
                    failure.is_none()
                } else {
                    failure.as_ref().is_none_or(|kept| found.rank() > kept.rank())
                };
                let displaced = if outranks { failure.replace(found) } else { Some(found) };
                if let Some(displaced) = displaced {
                    displaced.release(recycle);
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
