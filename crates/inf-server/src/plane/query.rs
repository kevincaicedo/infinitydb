//! `INF.QL` on its coordinator (ADR-0141 D4; ADR-0142 D1, A1.3; ADR-0143
//! A2): `INF.QL '<statement>' [cursor]` compiled on the connection's cell,
//! one leg at every cell (this cell's run in place), each leg's reply
//! decoded and its documents checked and measured where they enter, the
//! legs merged in the total order T under the safe bound, and one page
//! written: `[cursor or null, [key, document, …]]`, the same bytes in RESP2
//! and RESP3 but for the null. A `COUNT(*)` over an index range is a count
//! page instead: legs one at a time from the cursor's cell on one quota of
//! entries (ADR-0237 D7), its body `[count, scanned]`.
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
//! one chunk each (ADR-0241 D2.3), a fetched stub's reply in its leg's
//! place, counted in its cell's gauges (L5). A document past one leg's
//! bytes read whole on this cell is its own receiver, never the gather's,
//! billed beside them and written in the step that read it (D2.4).

use core::num::{NonZeroU16, NonZeroU32};
use std::borrow::Cow;

use inf_doc::{SerializeOpts, serialize_into};
use inf_fabric::{
    CountEnd, LegEnd, LegPosition, LegRefusal, QueryLeg, QueryResume, QuerySeek,
    decode_count_reply, decode_fetch_reply,
};
use inf_query::access::{Access, AccessStep, Projection};
use inf_query::cursor::{self, Cursor, CursorRefusal, CursorResume, CursorScope, Token};
use inf_query::limits::StatementCacheCapacity;
use inf_query::limits::{QL_PAGE_BYTES_MAX, QL_PAGE_ITEMS, QL_SCAN_QUOTA};
use inf_query::merge::{
    ItemHandle, LegPage, Merge, OrderKey, PageClose, PageRoom, ReplyHandle, Shipped, Step, seek_for,
};
use inf_query::page::Seek;
use inf_query::partiql::{
    CatalogView, CompiledStatement, QlError, QlErrorClass, STATEMENT_BYTES_CEILING, StatementCache,
};
use inf_store::{IndexBinding, IndexSpec, IndexState, Keyspace, NsId, PkRef, SlotRouter};
use inf_wire::{Domain, Refusal};

use self::held::{Bound, HeldReply};
use self::query_leg::{ERR_LEG_INTERNAL, HereRead, fetch_here, run_here};
use super::ns_ddl::{SendRefused, send_query_leg};
use super::scatter::{CROSS_CELL_EXECUTION_FAILED, error_reply};
use super::stream_budget::OpenEntry;
use super::stream_consumer::{HeldEntry, Opened, RelayHead};
use super::stream_producer::WithinReplyLimit;
use super::*;
use crate::exec::{QueryCounters, RejectClass};
use crate::limits::{
    QL_COUNT_LEG_REPLY_BYTES_MAX, QL_COUNT_PAGE_BYTES_MAX, QL_PAGE_FRAME_BYTES_MAX,
    QL_POINT_COUNT_BOUND, QL_STREAM_RECEIVERS, decimal_digits, ql_page_receivers,
};

// A leg on its own cell: a peer's `QueryOp`, or this coordinator's own leg.
#[path = "query_leg.rs"]
pub(super) mod query_leg;

// A leg's reply held as its receiver, admitted where it enters.
mod held;

// A cell's pace of `.SCAN` legs (ADR-0241 D6).
#[path = "scan_pace.rs"]
mod scan_pace;

// The pace wired to its cell: its timer, its parked legs, its counters.
pub(super) mod scan_cell;

// A `.SCAN` statement's page: one leg a page, cells in order.
mod scan;

const ERR_SYNTAX: &str = "ERR syntax error";
const ERR_BAD_CURSOR: &str = "ERR invalid cursor";
const ERR_STALE: &str = "ERR stale query, re-issue the statement";
const ERR_SCAN_RESTART: &str = "ERR scan restarted, re-issue the statement";
const ERR_PAGE_INTERNAL: &str = "ERR internal: query page";

/// What `INF.QL` answers its table lane (ADR-0237 D8.4): a reply whole, or
/// a page whose one document streams from its owner after the page's head,
/// relayed at the connection's head with the stream entry it holds.
pub(super) enum QlReply {
    Whole(OwnedReply),
    Streamed(Box<Opened>),
}

/// `INF.QL`'s handler: the page, or the one line of its failure. `conn` is
/// the connection whose stream entry a remote fetch takes and `window` the
/// one whose grant the page's legs widen. Its one exit counts each call as it
/// answers it, in the same arm: a page, or its line's class, and a statement
/// when the call carried no cursor. A page held for its receivers counts
/// nothing: it is dispatched again (ADR-0249 D8).
pub(super) async fn ql<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    (window, conn): (&mut Window<'_>, ConnKey),
    proto: Protocol,
    argv: &[&[u8]],
) -> Result<QlReply, Hold> {
    let first = matches!(argv, [_, _]);
    // Taken before the page's first leg, and given back here at every end
    // but a stream's.
    let mut entry = HeldEntry::take(shared, conn);
    let caller = (&mut *window, conn);
    let answered = statement(shared, units, (&mut entry, proto), caller, argv).await;
    drop(entry);
    let page = match answered {
        Ok(page) => {
            shared.query.note_answer(first, Answered::Page);
            page
        }
        // A stream opened for a page that then broke is cancelled at the
        // connection's head, and the page's line answers after it. The
        // plant: it answers and counts nothing.
        Err(Broken::Abandoned(stream, failure)) => {
            if !cfg!(inf_canary_ql_count_skips_abandoned) {
                shared.query.note_answer(first, Answered::Line(failure.class()));
            }
            let line = failure.into_reply(shared, proto);
            let head = RelayHead::Cancel(line);
            window.narrow_to_stream(shared, conn);
            return Ok(QlReply::Streamed(Box::new(Opened { entry: stream, head, proto })));
        }
        Err(Broken::Failed(failure)) => {
            shared.query.note_answer(first, Answered::Line(failure.class()));
            return Ok(QlReply::Whole(failure.into_reply(shared, proto)));
        }
        Err(Broken::Held(hold)) => return Err(hold),
    };
    // The lint's plants (clippy.toml's `await-holding-invalid-types`): a page,
    // its body, a merge's close and a fetch's answer each held across an
    // await, as the own whole read is in the merge.
    #[cfg(inf_canary_ql_await_holding_listed)]
    super::pumps::YieldOnce::default().await;
    let mut reply = OpenReply::new(shared.take_reply_buf());
    page.write(&mut RespWriter::new(reply.reply(), proto));
    Ok(match page.recycle(shared) {
        None => QlReply::Whole(reply.finish()),
        Some(stream) => {
            let head = RelayHead::Page(reply.finish());
            window.narrow_to_stream(shared, conn);
            QlReply::Streamed(Box::new(Opened { entry: stream, head, proto }))
        }
    })
}

/// `INF.QL EXPLAIN '<statement>'` (ADR-0143 A2.4): the statement compiled
/// through the cell's cache, the base form's one lookup, and the compiled
/// program's text answered as one bulk, the same bytes in RESP2 and RESP3;
/// a refused statement answers the base form's line. Synchronous: it reads
/// no cursor, sends no leg and holds nothing across a suspension. It counts
/// no statement, page or line: the cache counts its lookup.
pub(super) fn explain<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    proto: Protocol,
    argv: &[&[u8]],
) -> OwnedReply {
    // The row's arity is 3: `INF.QL EXPLAIN <statement>`.
    let [_, _, text] = argv else {
        debug_assert!(false, "a resolved EXPLAIN holds its statement alone");
        return QlFailure::Syntax.into_reply(shared, proto);
    };
    let compiled = shared.query.compile(text, &shared.store.borrow());
    let compiled = match compiled {
        Ok(compiled) => compiled,
        Err(error) => return QlFailure::Statement(error).into_reply(shared, proto),
    };
    let mut reply = OpenReply::new(shared.take_reply_buf());
    RespWriter::new(reply.reply(), proto).bulk(explained(&compiled).as_bytes());
    reply.finish()
}

/// The text of the program a leg of this statement carries: its bytes'
/// rendering, never a second derivation (ADR-0238 D2). The plant
/// re-derives it, the decoded access re-encoded with its residual dropped.
fn explained(compiled: &CompiledStatement) -> String {
    if cfg!(inf_canary_explain_from_ast) {
        let access = Access { residual: None, ..compiled.access.clone() };
        if let Ok(program) = inf_query::access::encode(&access) {
            return program.explain();
        }
    }
    compiled.program.explain()
}

/// How a base-form call answered at `ql`'s exit.
enum Answered {
    Page,
    Line(RejectClass),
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

    /// The count drain's end: a leg's position on its own cell, the one
    /// form a count cursor holds (variant 2), or the last cell's end.
    fn of_count(
        end: Option<(CellId, OrderKey)>,
        scope: &CursorScope,
    ) -> Result<PageCursor, QlFailure> {
        let Some((cell, at)) = end else { return Ok(PageCursor::Done) };
        let resume =
            CursorResume { key: &at.key, pk: &at.pk, limit_remaining: None, cell: Some(cell) };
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

/// One page: its cursor and its body.
struct Page {
    cursor: PageCursor,
    body: Body,
}

/// A page's body: the items it emits in T, each a handle of the gather's
/// held documents, checked when the merge emitted it; or a count page's sums.
enum Body {
    Rows {
        gather: Gather,
        emitted: Vec<ItemHandle>,
    },
    /// `count`: the documents matched; `scanned`: the entries examined.
    Count {
        count: u32,
        scanned: u32,
    },
    /// One pair whose document streams from its owner (ADR-0237 D8.4): the
    /// page writes its key, and the stream's frame, the document's bulk as
    /// a remote `JSON.GET`'s whole form, follows the head.
    Streamed {
        pk: Vec<u8>,
        stream: OpenEntry,
    },
    /// One pair read whole on this cell (ADR-0241 D2.4): its own receiver,
    /// written and recycled in the step that read it.
    Whole(WholeRead),
}

impl Page {
    /// The one page writer: `*2`, the cursor or the null, then the body:
    /// its pairs in T, each document serialized here from its stored
    /// bytes, or a count page's two integers. The frame is at most
    /// `QL_PAGE_FRAME_BYTES_MAX`, a count page at most
    /// `QL_COUNT_PAGE_BYTES_MAX`.
    fn write(&self, w: &mut RespWriter<'_>) {
        let begin = w.buffered_bytes();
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
        match &self.body {
            Body::Rows { gather, emitted } => {
                w.array_header(2 * emitted.len());
                debug_assert!(
                    frame_len(token, emitted.len()) <= QL_PAGE_FRAME_BYTES_MAX,
                    "a frame"
                );
                for &handle in emitted {
                    gather.write_pair(handle, w);
                }
            }
            Body::Count { count, scanned } => {
                w.array_header(2);
                // The plant: the two integers swapped.
                let (first, second) = if cfg!(inf_canary_ql_count_swapped) {
                    (scanned, count)
                } else {
                    (count, scanned)
                };
                w.int(i64::from(*first));
                w.int(i64::from(*second));
                let written = w.buffered_bytes() - begin;
                debug_assert!(written <= QL_COUNT_PAGE_BYTES_MAX, "a count page's fixed shape");
            }
            Body::Streamed { pk, .. } => {
                w.array_header(2);
                debug_assert!(frame_len(token, 1) <= QL_PAGE_FRAME_BYTES_MAX, "a frame");
                w.bulk(pk);
            }
            Body::Whole(read) => {
                w.array_header(2);
                debug_assert!(frame_len(token, 1) <= QL_PAGE_FRAME_BYTES_MAX, "a frame");
                read.write_pair(w);
            }
        }
    }

    /// The page is written: a rows page's receivers and a whole read go back
    /// to the pool, and a streamed page hands back its stream for the
    /// connection's head.
    fn recycle<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        self,
        shared: &Shared<O, F>,
    ) -> Option<OpenEntry> {
        match self.body {
            Body::Rows { gather, .. } => {
                gather.recycle(shared);
                None
            }
            Body::Count { .. } => None,
            Body::Whole(read) => {
                read.recycle(shared);
                None
            }
            Body::Streamed { stream, .. } => Some(stream),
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
    /// A `.SCAN` leg found its cell's parked set full (ADR-0241 D6): the
    /// cursor unchanged.
    ScanBusy,
}

/// A statement that answers no page: its failure, or its failure after its
/// fetch's stream opened, which `ql` cancels at the connection's head
/// before the line answers. A [`QlFailure`] holds no stream, so a failure
/// dropped, folded or answered whole never drops one: the stream's entry
/// and its producer's slot are returned by its cancel alone.
enum Broken {
    Failed(QlFailure),
    Abandoned(OpenEntry, QlFailure),
    /// Not begun: its connection's account has no room for its legs.
    Held(Hold),
}

impl Broken {
    /// [`QlFailure::naming`] of the failure either form holds.
    fn naming(self, store: &Keyspace, bound: IndexBinding) -> Broken {
        match self {
            Broken::Failed(failure) => Broken::Failed(failure.naming(store, bound)),
            Broken::Abandoned(stream, failure) => {
                Broken::Abandoned(stream, failure.naming(store, bound))
            }
            Broken::Held(hold) => Broken::Held(hold),
        }
    }
}

impl From<Hold> for Broken {
    fn from(hold: Hold) -> Broken {
        Broken::Held(hold)
    }
}

impl From<QlFailure> for Broken {
    fn from(failure: QlFailure) -> Broken {
        Broken::Failed(failure)
    }
}

/// Each cursor refusal's one line (ADR-0172 D1): a match with no wildcard,
/// so a refusal added names its line, and the lines are distinct (a test
/// reads every pair), so a stale index cursor and a restarted scan never
/// answer alike. A scan's restart voids its cursor and any `COUNT(*)`
/// summed under it, and the statement is re-issued (ADR-0141 D6).
fn cursor_line(refusal: CursorRefusal) -> &'static str {
    match refusal {
        CursorRefusal::BadCursor => ERR_BAD_CURSOR,
        CursorRefusal::StaleCursor => ERR_STALE,
        CursorRefusal::ScanRestart => ERR_SCAN_RESTART,
    }
}

impl QlFailure {
    /// An index statement's failure with a leg's `NotReady` made the line this
    /// cell's compile answers for an index not ready here: the cells flip one
    /// after another (ADR-0216 D7), and a client reads one line whichever it
    /// is connected to. Its cursor stands, since the index did not move. An
    /// index this cell has moved off the statement's binding meanwhile did:
    /// `Unbound`.
    fn naming(self, store: &Keyspace, bound: IndexBinding) -> QlFailure {
        let QlFailure::Refused(LegRefusal::NotReady) = self else { return self };
        let spec = store.idx_registry().get_by_id(bound.id);
        match spec.filter(|spec| spec.generation == bound.generation) {
            Some(spec) => {
                QlFailure::Statement(QlError::index_not_ready(&spec.name, IndexState::Backfilling))
            }
            None => QlFailure::Refused(LegRefusal::Unbound),
        }
    }

    /// The one match that answers a failure: a reply another cell or the
    /// send answered whole moves as itself, its outcome kept (ADR-0190 D1: a
    /// whole reply is never pasted); every other failure is one error line,
    /// written into a fresh reply as its top-level frame.
    fn into_reply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        self,
        shared: &Shared<O, F>,
        proto: Protocol,
    ) -> OwnedReply {
        let text: Cow<'static, str> = match self {
            QlFailure::Leg(LegLine::Peer(kept)) | QlFailure::Send(kept) => {
                return kept_whole(shared, proto, kept);
            }
            QlFailure::Syntax => ERR_SYNTAX.into(),
            QlFailure::Statement(error) => format!("ERR {error}").into(),
            QlFailure::Cursor(refusal) => cursor_line(refusal).into(),
            // The binding moved between compile and leg: a stale index cursor.
            QlFailure::Refused(LegRefusal::Unbound) => {
                cursor_line(CursorRefusal::StaleCursor).into()
            }
            // Named by its statement ([`QlFailure::naming`]): the bare class
            // is no index statement's.
            QlFailure::Refused(LegRefusal::NotReady) => ERR_LEG_INTERNAL.into(),
            QlFailure::Refused(LegRefusal::CapacityBusy) => {
                Refusal::CapacityBusy(Domain::Index).render().into()
            }
            QlFailure::Refused(LegRefusal::LimitReached) => {
                Refusal::LimitReached(Domain::Index).render().into()
            }
            QlFailure::Leg(LegLine::Here(line)) => line.into(),
            QlFailure::LegInternal => ERR_LEG_INTERNAL.into(),
            QlFailure::Stuck => ERR_PAGE_INTERNAL.into(),
            QlFailure::ScanBusy => Refusal::CapacityBusy(Domain::Scan).render().into(),
        };
        let mut reply = OpenReply::new(shared.take_reply_buf());
        RespWriter::new(reply.reply(), proto).error_bytes(text.as_bytes());
        reply.finish()
    }

    /// The failure's class, a total function of its variant (no wildcard
    /// arm): a line's text never decides it, so `invalid cursor` is a
    /// cursor's from the token and a leg's from a leg's resume key.
    fn class(&self) -> RejectClass {
        match self {
            QlFailure::Syntax => RejectClass::Text,
            QlFailure::Statement(error) => match error.kind.class() {
                QlErrorClass::Text => RejectClass::Text,
                QlErrorClass::NoAccessPath => RejectClass::NoAccessPath,
                QlErrorClass::Resolution => RejectClass::Resolution,
            },
            QlFailure::Cursor(_) | QlFailure::Refused(LegRefusal::Unbound) => RejectClass::Cursor,
            QlFailure::Refused(LegRefusal::NotReady) => RejectClass::Resolution,
            QlFailure::Refused(LegRefusal::CapacityBusy | LegRefusal::LimitReached)
            | QlFailure::ScanBusy => RejectClass::Capacity,
            QlFailure::Leg(_) => RejectClass::Leg,
            QlFailure::LegInternal | QlFailure::Stuck | QlFailure::Send(_) => RejectClass::Internal,
        }
    }

    /// A first round's refusals fold to one reply: a leg's error or
    /// a broken leg first, then a moved binding, then an index not ready on
    /// a cell, as the compile's refusal comes before every leg's, then
    /// `LimitReached` when any leg was, else `CapacityBusy`.
    fn rank(&self) -> u8 {
        match self {
            QlFailure::Refused(LegRefusal::CapacityBusy) => 0,
            QlFailure::Refused(LegRefusal::LimitReached) => 1,
            QlFailure::Refused(LegRefusal::NotReady) => 2,
            QlFailure::Refused(LegRefusal::Unbound) => 3,
            QlFailure::Syntax
            | QlFailure::Statement(_)
            | QlFailure::Cursor(_)
            | QlFailure::Leg(_)
            | QlFailure::LegInternal
            | QlFailure::Stuck
            | QlFailure::Send(_)
            | QlFailure::ScanBusy => 4,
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
            | QlFailure::ScanBusy => {}
        }
    }
}

/// A reply answered whole, moved as itself. The plant
/// `inf_canary_ql_kept_reply_pasted` pastes it into a fresh reply instead,
/// whose outcome stays `Success` whatever the line says.
fn kept_whole<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    proto: Protocol,
    kept: OwnedReply,
) -> OwnedReply {
    if !cfg!(inf_canary_ql_kept_reply_pasted) {
        return kept;
    }
    let mut pasted = OpenReply::new(shared.take_reply_buf());
    RespWriter::new(pasted.reply(), proto).encoded(kept.bytes());
    shared.recycle_reply_buf(kept.into_bytes());
    pasted.finish()
}

/// The query feature's cell state (ADR-0238 D5.7): the one frame a leg on
/// this cell writes its reply into and the cell's statement cache, both
/// reserved with the plane and dropped with it.
pub(super) struct QueryCell {
    /// The one frame an `INF.QL` leg on this cell writes its reply into,
    /// reused leg after leg: `QL_LEG_FRAME_BYTES_MAX`, reserved here.
    pub(in crate::plane) leg_frame: RefCell<query_leg::LegFrame>,
    /// The cell's compiled statements (ADR-0238 D5), keyed under its own
    /// derivation of the node's secret; borrowed for one synchronous lookup
    /// at a time, never across a suspension (ADR-0238 I7).
    statements: RefCell<StatementCache>,
    /// The handler's and the legs' counts; the cache's are the cache's own.
    counts: Cell<QueryCounters>,
    /// The index and point legs this cell ran, apart from `counts`: every
    /// leg adds to it, and a page runs one a cell.
    legs: Cell<u64>,
    /// Each leg's program bytes as this cell's peer arm received it: the
    /// test's tap on what executes.
    #[cfg(test)]
    pub(in crate::plane) legs_run: RefCell<Vec<Vec<u8>>>,
}

impl QueryCell {
    /// Both parts, reserved before the plane serves (ADR-0146 D2). `node`
    /// is the keyspace's own hasher, the node's secret, from which the
    /// cache derives its key (ADR-0238 D5.1).
    ///
    /// # Errors
    /// The cache's reservation refused: the plane's build fails typed.
    pub(super) fn try_reserved(
        node: inf_foundation::KeyHasher,
    ) -> Result<QueryCell, std::collections::TryReserveError> {
        // Canary: the cache keyed under the fixed test secret, whatever the
        // node's is.
        #[cfg(inf_canary_ql_cache_fixed_hasher)]
        let node = {
            let _ = node;
            inf_foundation::KeyHasher::default()
        };
        let statements = StatementCache::try_new(StatementCacheCapacity::default(), node)?;
        Ok(QueryCell {
            leg_frame: RefCell::new(query_leg::LegFrame::reserved()),
            statements: RefCell::new(statements),
            counts: Cell::new(QueryCounters::default()),
            legs: Cell::new(0),
            #[cfg(test)]
            legs_run: RefCell::new(Vec::new()),
        })
    }

    /// One base-form call at `ql`'s exit: a statement when it carried no
    /// cursor, and its page or its line's class.
    fn note_answer(&self, first: bool, answered: Answered) {
        let mut counts = self.counts.get();
        if first {
            counts.statements += 1;
        }
        match answered {
            Answered::Page => counts.pages += 1,
            Answered::Line(class) => counts.note_rejection(class),
        }
        self.counts.set(counts);
    }

    /// One leg on this cell whose residual ran out of fuel.
    pub(in crate::plane) fn note_fuel_exhausted(&self) {
        let mut counts = self.counts.get();
        counts.fuel_exhaustions += 1;
        self.counts.set(counts);
    }

    /// One index or point leg this cell ran, whichever cell asked for it.
    pub(in crate::plane) fn note_leg(&self) {
        self.legs.set(self.legs.get() + 1);
    }

    /// The cell's counters as MAINTAIN publishes them: the handler's and the
    /// legs', and the statement cache's four as the cache counts them. The
    /// plant leaves the cache's out: MAINTAIN copies its gauge alone.
    pub(in crate::plane) fn counters(&self) -> QueryCounters {
        let mut counters = self.counts.get();
        counters.legs = self.legs.get();
        if !cfg!(inf_canary_ql_cache_counts_unpublished) {
            let statements = self.statements.borrow();
            counters.cache_hits = statements.hits();
            counters.cache_misses = statements.misses();
            counters.cache_evictions = statements.evictions();
            counters.cache_invalidations = statements.invalidations();
        }
        counters
    }

    /// The test's tap at the peer's leg arm: the program bytes it carries.
    #[cfg(test)]
    pub(in crate::plane) fn tap_leg(&self, leg: &QueryLeg<'_>) {
        let program = match leg {
            QueryLeg::Range { program, .. }
            | QueryLeg::Count { program, .. }
            | QueryLeg::Fetch { program, .. }
            | QueryLeg::Scan { program, .. } => program,
        };
        self.legs_run.borrow_mut().push(program.to_vec());
    }

    /// `text` compiled against this cell's catalog through its cache: one
    /// synchronous step, so neither borrow outlives it (ADR-0238 D5.2).
    fn compile(&self, text: &[u8], store: &Keyspace) -> Result<Rc<CompiledStatement>, QlError> {
        let mut statements = self.statements.borrow_mut();
        statements.get_or_compile(text, &Catalog(store), STATEMENT_BYTES_CEILING)
    }

    /// The cache's bill, `query_statement_cache_bytes` (ADR-0238 D5.5).
    pub(in crate::plane) fn statement_cache_bytes(&self) -> usize {
        self.statements.borrow().bytes()
    }

    /// The identity of the cache's key, for the test that holds it to the
    /// node's secret.
    #[cfg(test)]
    pub(in crate::plane) fn statement_key_identity(&self) -> inf_foundation::KeyHashId {
        self.statements.borrow().key_identity()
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

    /// The keyspace's catalog epoch, index and namespace DDL folded
    /// (ADR-0238 D5.3). Canary: the registry's alone, blind to a namespace
    /// with no index.
    fn catalog_epoch(&self) -> u64 {
        if cfg!(inf_canary_ql_cache_epoch_index_only) {
            return self.0.idx_registry().epoch();
        }
        self.0.catalog_epoch()
    }
}

/// The statement's one page.
async fn statement<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    (entry, proto): (&mut HeldEntry<'_, O, F>, Protocol),
    caller: (&mut Window<'_>, ConnKey),
    argv: &[&[u8]],
) -> Result<Page, Broken> {
    let (text, token) = match argv {
        [_, text] => (*text, None),
        [_, text, token] => (*text, Some(*token)),
        _ => return Err(QlFailure::Syntax.into()),
    };
    let compiled =
        shared.query.compile(text, &shared.store.borrow()).map_err(QlFailure::Statement)?;
    let access = &compiled.access;
    // Each form's leg (ADR-0237 D8.7): a point's arms read no cursor's
    // scope, which has none for a point, so its token is refused.
    match (&access.step, access.projection) {
        (&AccessStep::IndexRange { index, generation, .. }, _) => {
            let bound = IndexBinding { id: index, generation };
            let statement = (text, &*compiled);
            let page = index_page(shared, units, (entry, proto), caller, statement, token).await;
            page.map_err(|broken| broken.naming(&shared.store.borrow(), bound))
        }
        (AccessStep::PkGet { key }, projection) => {
            if token.is_some() {
                return Err(QlFailure::Cursor(CursorRefusal::BadCursor).into());
            }
            let program = compiled.program.as_bytes();
            match projection {
                Projection::Documents => {
                    point_page(shared, units, (entry, proto), caller, program, key).await
                }
                Projection::Count => {
                    Ok(point_count_page(shared, units, proto, program, key).await?)
                }
            }
        }
        (AccessStep::Scan, Projection::Documents | Projection::Count) => {
            let program = compiled.program.as_bytes();
            let statement = scan::Statement { text, access, program };
            scan::scan_page(shared, units, (entry, proto), caller, statement, token).await
        }
    }
}

/// An index statement's one page, by its projection: its legs merged, or a
/// count drained. A leg's `NotReady` leaves it unnamed: its caller names it.
async fn index_page<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    (entry, proto): (&mut HeldEntry<'_, O, F>, Protocol),
    (window, conn): (&mut Window<'_>, ConnKey),
    (text, compiled): (&[u8], &CompiledStatement),
    token: Option<&[u8]>,
) -> Result<Page, Broken> {
    let access = &compiled.access;
    let cells = NonZeroU16::new(shared.cells).ok_or(QlFailure::Stuck)?;
    let scope = CursorScope::of_statement(text, access, cells).ok_or(QlFailure::Stuck)?;
    let resumed = match token {
        Some(token) => {
            Some(cursor::decode(token, &scope).map_err(|e| QlFailure::Cursor(e.refusal()))?)
        }
        None => None,
    };
    if access.projection == Projection::Count {
        let program = compiled.program.as_bytes();
        let drained = drain(shared, units, proto, program, resumed.as_ref()).await?;
        let cursor = PageCursor::of_count(drained.end, &scope)?;
        let body = Body::Count { count: drained.count, scanned: drained.scanned };
        #[cfg(inf_canary_ql_await_holding_listed)]
        super::pumps::YieldOnce::default().await;
        return Ok(Page { cursor, body });
    }
    let limit = resumed.as_ref().map_or(scope.limit, |c| c.resume().limit_remaining);
    let w = resumed.as_ref().map(|c| c.resume()).map(|r| Derive::of(shared).order_key(r.key, r.pk));
    let ask = Ask {
        program: compiled.program.as_bytes(),
        chunk: leg_items(cells).ok_or(QlFailure::Stuck)?,
        limit,
    };
    // The page's one count (ADR-0241 D2.3): its gather holds a leg a cell and
    // one a refill round, and its merge runs those rounds.
    let count = ql_page_receivers(cells.get());
    let legs = window.gather(shared, conn, count.receivers())?;
    let mut gather = Gather::new(Rc::clone(&shared.node), legs);
    let legs = gather.first_round(shared, units, proto, &ask, w.as_ref()).await?;
    let room = PageRoom { items: QL_PAGE_ITEMS, limit_remaining: limit, bytes: QL_PAGE_BYTES_MAX };
    let mut merge = Merge::new(legs, room, count.rounds());
    let merged = gather.merge(shared, units, (entry, proto), &ask, &mut merge).await?;
    #[cfg(inf_canary_ql_await_holding_listed)]
    super::pumps::YieldOnce::default().await;
    let emitted = merge.emitted();
    rows_page(shared, gather, merged, |close| PageCursor::of_merge(close, &scope, limit, emitted))
}

/// A rows page from its merge's close: its emitted items over its gather,
/// or the one fetched document the page is alone, its gather's receivers
/// gone back first (ADR-0241 D2.4).
fn rows_page<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    gather: Gather,
    merged: Merged,
    cursor: impl FnOnce(PageClose) -> Result<PageCursor, QlFailure>,
) -> Result<Page, Broken> {
    match merged {
        Merged::Rows { close, emitted } => {
            Ok(Page { cursor: cursor(close)?, body: Body::Rows { gather, emitted } })
        }
        Merged::Whole { close, read } => {
            gather.recycle(shared);
            Ok(Page { cursor: cursor(close)?, body: Body::Whole(read) })
        }
        Merged::Streamed { close, pk, stream } => {
            gather.recycle(shared);
            match cursor(close) {
                Ok(cursor) => Ok(Page { cursor, body: Body::Streamed { pk, stream } }),
                Err(failure) => Err(Broken::Abandoned(stream, failure)),
            }
        }
    }
}

/// The cell a `$key` point's leg goes to, its key's owner wherever the
/// connection landed (ADR-0237 D8.7), so its page does not depend on it.
fn point_owner<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: &[u8],
) -> CellId {
    // The plant: the point runs on the coordinator whatever its owner.
    if cfg!(inf_canary_ql_point_runs_here) {
        return shared.cell;
    }
    shared.router.cell_of(SlotRouter::slot_of(key))
}

/// A `$key` point's documents page (ADR-0237 D8.4): one `Fetch` to its
/// key's owner, run here when this cell owns it, its reply read at the
/// record `(b"", key)`: no pair, the record's one pair, or its document's
/// stream past one leg's bytes; the cursor null.
async fn point_page<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    (entry, proto): (&mut HeldEntry<'_, O, F>, Protocol),
    (window, conn): (&mut Window<'_>, ConnKey),
    program: &[u8],
    key: &[u8],
) -> Result<Page, Broken> {
    let legs = window.gather(shared, conn, QL_STREAM_RECEIVERS)?;
    let mut gather = Gather::new(Rc::clone(&shared.node), legs);
    let owner = (point_owner(shared, key), AdmitAt::New);
    let at = FetchAt { sent: None, record: LegPosition { key: b"", pk: key } };
    let fetched = gather.fetch(shared, units, (entry, proto), owner, program, at).await?;
    #[cfg(inf_canary_ql_await_holding_listed)]
    super::pumps::YieldOnce::default().await;
    let emitted = match fetched {
        Fetched::Nothing => Vec::new(),
        Fetched::Inline(handle) => vec![gather.held(handle)?],
        Fetched::Whole(read) => {
            gather.recycle(shared);
            return Ok(Page { cursor: PageCursor::Done, body: Body::Whole(read) });
        }
        Fetched::Stream(stream) => {
            gather.recycle(shared);
            let body = Body::Streamed { pk: key.to_vec(), stream };
            return Ok(Page { cursor: PageCursor::Done, body });
        }
    };
    Ok(Page { cursor: PageCursor::Done, body: Body::Rows { gather, emitted } })
}

/// A fetch's record: the `at` its leg is sent, none for a point, and the
/// position its reply is read at, `(b"", key)` for a point (ADR-0237 D8.5).
#[derive(Clone, Copy)]
struct FetchAt<'a> {
    sent: Option<LegPosition<'a>>,
    record: LegPosition<'a>,
}

/// A fetch's answer at its coordinator (ADR-0237 D8.4): the record absent
/// or rejected, its one inline item held, its document read whole on this
/// cell (ADR-0241 D2.4), or its document's stream with the connection's
/// stream entry.
enum Fetched {
    Nothing,
    Inline(ItemHandle),
    Whole(WholeRead),
    Stream(OpenEntry),
}

/// Where a fetch's reply is admitted among the gather's receivers (ADR-0241
/// D2.3): the place its stub's receiver left, or, for a point, a new one.
#[derive(Clone, Copy)]
enum AdmitAt {
    New,
    Vacated(ReplyHandle),
}

/// A `$key` point's `COUNT(*)` page (ADR-0237 D8.6): one `Count` leg to its
/// key's owner at bound `QL_POINT_COUNT_BOUND`, its page `[matched,
/// examined]`, the cursor null. A shape the reader admits at bound 1 that
/// no point sends is the leg's error: an open end (a point has no next
/// page), more matched than examined, a position not at its record.
async fn point_count_page<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    program: &[u8],
    key: &[u8],
) -> Result<Page, QlFailure> {
    let owner = point_owner(shared, key);
    let bound = QL_POINT_COUNT_BOUND;
    let leg = QueryLeg::Count { program, resume: None, bound };
    let counted = count_leg(shared, units, proto, owner, leg, bound).await?;
    match counted.end {
        CountEnd::Exhausted => {}
        CountEnd::Budget | CountEnd::Refused(_) => return Err(QlFailure::LegInternal),
    }
    let off_record = counted.position.as_ref().is_some_and(|at| !at.key.is_empty() || at.pk != key);
    if counted.matched > counted.examined || off_record {
        return Err(QlFailure::LegInternal);
    }
    let body = Body::Count { count: counted.matched, scanned: counted.examined };
    Ok(Page { cursor: PageCursor::Done, body })
}

/// A rows page's merge to its close, and what the page carries: the items
/// it emits in T, or the one fetched stub the page is alone, read whole here
/// or streamed from its owner, its pk with it. One type, so a read whole
/// taken out of it is a `WholeRead` local: both are listed in clippy.toml's
/// `await-holding-invalid-types` (ADR-0241 I2).
enum Merged {
    Rows { close: PageClose, emitted: Vec<ItemHandle> },
    Whole { close: PageClose, read: WholeRead },
    Streamed { close: PageClose, pk: Vec<u8>, stream: OpenEntry },
}

/// A count page's drain: its sums and where it ends, a leg's position on its
/// own cell, or `None` at the last cell's end.
struct Drained {
    count: u32,
    scanned: u32,
    end: Option<(CellId, OrderKey)>,
}

/// A count leg's answer at the coordinator, its position placed on its cell.
struct Counted {
    end: CountEnd,
    position: Option<OrderKey>,
    matched: u32,
    examined: u32,
}

/// A count page (ADR-0237 D7; ADR-0141 D3): legs one at a time from the
/// cursor's cell, the first resumed `After` its position and the rest from
/// their range's lower edge, each sent what the page has left of one
/// `QL_SCAN_QUOTA`. A leg that ends `Budget` ends the page at its position;
/// one that ends `Exhausted` goes on to the next cell on the quota left, or
/// ends the page at its position with none left, or the drain at the last
/// cell. Each leg reads its own cell's state: a refusal refuses the page.
async fn drain<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    program: &[u8],
    resumed: Option<&Cursor>,
) -> Result<Drained, QlFailure> {
    let (mut cell, mut resume) = match resumed.map(Cursor::resume) {
        Some(r) => (r.cell.ok_or(QlFailure::Stuck)?, Some((r.key, r.pk))),
        None => (CellId(0), None),
    };
    let mut left = QL_SCAN_QUOTA.get();
    let (mut count, mut scanned) = (0u32, 0u32);
    // Bounded: each pass moves to a later cell or returns, so at most cells.
    loop {
        let bound = NonZeroU32::new(left).ok_or(QlFailure::Stuck)?;
        let resume_at = resume.take().map(|(key, pk)| LegPosition { key, pk });
        let leg = QueryLeg::Count { program, resume: resume_at, bound };
        let counted = count_leg(shared, units, proto, cell, leg, bound).await?;
        count = count.checked_add(counted.matched).ok_or(QlFailure::LegInternal)?;
        scanned = scanned.checked_add(counted.examined).ok_or(QlFailure::LegInternal)?;
        // The reader held `examined` to the bound sent.
        left = left.checked_sub(counted.examined).ok_or(QlFailure::LegInternal)?;
        let last = cell.0.checked_add(1) == Some(shared.cells);
        let at_end = match (counted.end, left, last) {
            (CountEnd::Refused(refusal), _, _) => return Err(QlFailure::Refused(refusal)),
            (CountEnd::Budget, _, _) | (CountEnd::Exhausted, 0, false) => {
                // A leg that examined an entry names its position.
                let at = counted.position.ok_or(QlFailure::LegInternal)?;
                Some((cell, at))
            }
            (CountEnd::Exhausted, _, true) => None,
            (CountEnd::Exhausted, _, false) => {
                cell = CellId(cell.0 + 1);
                continue;
            }
        };
        return Ok(Drained { count, scanned, end: at_end });
    }
}

/// One count leg on `cell`, run here or sent and awaited, its reply read
/// under the bound it was sent (ADR-0237 D7.2).
async fn count_leg<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    cell: CellId,
    leg: QueryLeg<'_>,
    bound: NonZeroU32,
) -> Result<Counted, QlFailure> {
    let derive = Derive::of(shared);
    if cell == shared.cell {
        let read = |answer: Result<&[u8], &'static str>| match answer {
            Ok(bytes) => counted(&derive, cell, bytes, bound),
            Err(line) => Err(QlFailure::Leg(LegLine::Here(line))),
        };
        return run_here(shared, leg, read).unwrap_or(Err(QlFailure::LegInternal));
    }
    let outcome = match send_query_leg(shared, units, cell, leg, None).await {
        Ok(waiter) => waiter.await,
        Err(refused) => return Err(QlFailure::Send(refused.into_reply(shared, proto))),
    };
    match outcome {
        OwnedOutcome::Reply(reply) if reply.is_error() => Err(QlFailure::Leg(LegLine::Peer(reply))),
        OwnedOutcome::Reply(reply) => {
            let bytes = reply.into_bytes();
            let read = counted(&derive, cell, &bytes, bound);
            shared.recycle_reply_buf(bytes);
            read
        }
        OwnedOutcome::Ok
        | OwnedOutcome::Int(_)
        | OwnedOutcome::Nil
        | OwnedOutcome::Bool(_)
        | OwnedOutcome::Err(_)
        | OwnedOutcome::Stream { .. } => Err(QlFailure::LegInternal),
    }
}

/// A count leg's reply where it enters: at most its longest, decoded under
/// its bound, its position placed in T and held to the leg's cell.
fn counted(
    derive: &Derive,
    cell: CellId,
    bytes: &[u8],
    bound: NonZeroU32,
) -> Result<Counted, QlFailure> {
    if bytes.len() > QL_COUNT_LEG_REPLY_BYTES_MAX {
        return Err(QlFailure::LegInternal);
    }
    let reply = decode_count_reply(bytes, bound).map_err(|_| QlFailure::LegInternal)?;
    let position = reply.position.map(|at| derive.at(cell, at)).transpose()?;
    Ok(Counted { end: reply.end, position, matched: reply.matched, examined: reply.examined })
}

/// Items a leg of a page is asked for: two pages' worth over the cells, so
/// that one round fills most pages. The measuring build asks every leg for a
/// whole page: what the merge costs an item more is read against it
/// (`inf_measure_full_legs`, a cfg no shipped build sets).
fn leg_items(cells: NonZeroU16) -> Option<NonZeroU32> {
    if cfg!(inf_measure_full_legs) {
        return Some(QL_PAGE_ITEMS);
    }
    NonZeroU32::new((2 * QL_PAGE_ITEMS.get()).div_ceil(u32::from(cells.get())))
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

    /// Whether `pk`'s record lives on `cell`.
    fn owns(&self, cell: CellId, pk: &[u8]) -> bool {
        self.router.cell_of(SlotRouter::slot_of(pk)) == cell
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

/// A page's gather: every leg reply it took, held whole as its receiver
/// until the page is written, with each inline document's place in it.
/// What it holds is counted in its cell's gauges while it lives (L5).
struct Gather {
    /// The legs' replies, each as it arrived: a peer's reply buffer, or the
    /// local leg's copied once out of the leg frame. An item's handle names
    /// its reply here and its place among that reply's documents. A place a
    /// fetched stub's receiver left is empty until the fetch's reply takes
    /// it, and stays empty when the fetch reads its document whole or
    /// streams it.
    receivers: Vec<Option<HeldReply>>,
    /// A leg a cell and one a refill round (ADR-0241 D2.3), or a page of one
    /// leg's two.
    legs: LegReceivers,
    /// The receivers' capacity, this statement's share of its cell's gauge.
    held_bytes: u64,
    node: Rc<NodeInfo>,
}

impl Gather {
    fn new(node: Rc<NodeInfo>, legs: LegReceivers) -> Gather {
        let receivers = Vec::with_capacity(legs.held() as usize);
        Gather { receivers, legs, held_bytes: 0, node }
    }

    /// The first round: a leg at every cell, the peers' sent first and this
    /// cell's run while they travel; every leg is settled before the round
    /// answers, and a refused round folds to one reply. A send with every
    /// unit or receiver out settles the oldest leg in flight and sends again.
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
                let sent = if self.legs.all_out() {
                    Err(SendRefused::NoUnit)
                } else {
                    send_query_leg(shared, units, cell, leg, None).await
                };
                match sent {
                    Ok(waiter) => {
                        self.legs.sent();
                        pending.push((cell, waiter));
                    }
                    Err(SendRefused::NoUnit) if !pending.is_empty() => {
                        // Canary: the arm answers the refusal arm's line.
                        if cfg!(inf_canary_ql_first_round_no_unit_refuses) {
                            let line = error_reply(shared, proto, CROSS_CELL_EXECUTION_FAILED);
                            answers[usize::from(cell.0)] = Some(Err(QlFailure::Send(line)));
                            break;
                        }
                        let (at, waiter) = pending.remove(0);
                        self.legs.settled();
                        let settled = self.settle(shared, at, waiter.await, w);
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
            ask.leg(from(shared.cell), 0).and_then(|leg| self.here(shared, shared.cell, leg, w));
        answers[usize::from(shared.cell.0)] = Some(here);
        for (at, waiter) in pending {
            let settled = self.settle(shared, at, waiter.await, w);
            answers[usize::from(at.0)] = Some(settled);
        }
        fold(answers, &mut |buf| shared.recycle_reply_buf(buf))
    }

    /// The merge's steps to its close: each emitted item's place, a refill
    /// sent to its leg by the step's own seek and answered before the next,
    /// a stub fetched from its pk's cell into its leg's receiver (ADR-0141
    /// D4; ADR-0237 D8.7; ADR-0241 D2.3).
    async fn merge<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Rc<Shared<O, F>>,
        units: &GateUnits,
        (entry, proto): (&mut HeldEntry<'_, O, F>, Protocol),
        ask: &Ask<'_>,
        merge: &mut Merge,
    ) -> Result<Merged, Broken> {
        let mut emitted = Vec::new();
        loop {
            match merge.step() {
                Step::Emit(handle) => emitted.push(self.held(handle)?),
                Step::FetchStub { at: stub, reply } => {
                    // The stub's receiver goes back before its fetch is sent.
                    let into = self.release(reply, &mut |buf| shared.recycle_reply_buf(buf))?;
                    let record = LegPosition { key: &stub.key, pk: &stub.pk };
                    let at = FetchAt { sent: Some(record), record };
                    let to = (&mut *entry, proto);
                    match self.fetch(shared, units, to, (stub.cell, into), ask.program, at).await? {
                        // Gone, expired, off its entry or rejected now: the
                        // stub is consumed as rejected and the page goes on.
                        Fetched::Nothing => merge.stub_rejected(),
                        // It fits one leg's bytes now: the page is its pair.
                        Fetched::Inline(handle) => {
                            merge.stub_streamed();
                            emitted.push(self.held(handle)?);
                        }
                        // Read whole here: the page is its pair, written in
                        // this step.
                        Fetched::Whole(read) => {
                            // The plant: the page yields once holding it.
                            #[cfg(any(
                                inf_canary_ql_fetch_here_across_yield,
                                inf_canary_ql_await_holding_listed
                            ))]
                            super::pumps::YieldOnce::default().await;
                            let close = alone(merge).ok_or(QlFailure::Stuck)?;
                            return Ok(Merged::Whole { close, read });
                        }
                        Fetched::Stream(stream) => {
                            // The fault point: the page breaks after its
                            // stream opened, the way to its cancel.
                            let abandoned =
                                inf_foundation::fault::fire(crate::fault::QL_STREAM_ABANDONED);
                            return match alone(merge).filter(|_| !abandoned) {
                                Some(close) => Ok(Merged::Streamed { close, pk: stub.pk, stream }),
                                None => Err(Broken::Abandoned(stream, QlFailure::Stuck)),
                            };
                        }
                    }
                }
                Step::Refill { cell, from, seek } => {
                    let leg = ask.leg(Some((&from, seek)), merge.emitted())?;
                    let page = self.one_leg(shared, units, proto, (cell, &from), leg).await?;
                    merge.refilled(page);
                }
                Step::Close(close) => return Ok(Merged::Rows { close, emitted }),
                Step::Stuck => return Err(QlFailure::Stuck.into()),
            }
        }
    }

    /// One fetch on `cell` (ADR-0237 D8.4, D8.5): run here, or sent with the
    /// page's stream entry; its reply read at its record and held
    /// `into` its place, its document read whole here, or its stream.
    async fn fetch<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Rc<Shared<O, F>>,
        units: &GateUnits,
        (entry, proto): (&mut HeldEntry<'_, O, F>, Protocol),
        (cell, into): (CellId, AdmitAt),
        program: &[u8],
        at: FetchAt<'_>,
    ) -> Result<Fetched, QlFailure> {
        let derive = Derive::of(shared);
        let recycle = &mut |buf| shared.recycle_reply_buf(buf);
        let leg = QueryLeg::Fetch { program, at: at.sent };
        if cell == shared.cell {
            let read = match fetch_here(shared, program, at.sent) {
                Some(Ok(read)) => read,
                Some(Err(line)) => return Err(QlFailure::Leg(LegLine::Here(line))),
                None => return Err(QlFailure::LegInternal),
            };
            // The plant: the read yields once before it is held.
            #[cfg(inf_canary_ql_await_holding_listed)]
            super::pumps::YieldOnce::default().await;
            return match read {
                HereRead::OneLeg(bytes) => {
                    self.fetch_ingest(&derive, (cell, at), (bytes, into), recycle)
                }
                HereRead::Whole(bytes, within) => {
                    self.whole(&derive, (cell, at), (bytes, within), recycle)
                }
            };
        }
        // Its reply is no fixed shape: the page's entry goes with the leg,
        // and its first outcome gives it back or opens it (ADR-0229 D5).
        let outcome = match send_query_leg(shared, units, cell, leg, Some(entry)).await {
            Ok(waiter) => waiter.await,
            Err(refused) => return Err(QlFailure::Send(refused.into_reply(shared, proto))),
        };
        match outcome {
            OwnedOutcome::Stream { entry, .. } => Ok(Fetched::Stream(entry)),
            OwnedOutcome::Reply(reply) if reply.is_error() => {
                Err(QlFailure::Leg(LegLine::Peer(reply)))
            }
            OwnedOutcome::Reply(reply) => {
                self.fetch_ingest(&derive, (cell, at), (reply.into_bytes(), into), recycle)
            }
            OwnedOutcome::Ok
            | OwnedOutcome::Int(_)
            | OwnedOutcome::Nil
            | OwnedOutcome::Bool(_)
            | OwnedOutcome::Err(_) => Err(QlFailure::LegInternal),
        }
    }

    /// A fetch's reply within one leg's bytes where it enters, checked at its
    /// record ([`fetch_end`]), then held as a leg's reply is, one chunk,
    /// `into` its place: its stub's, or a point's new one (the reuse arm's
    /// second step, ADR-0241 D2.3).
    fn fetch_ingest(
        &mut self,
        derive: &Derive,
        (cell, at): (CellId, FetchAt<'_>),
        (bytes, into): (Vec<u8>, AdmitAt),
        recycle: &mut impl FnMut(Vec<u8>),
    ) -> Result<Fetched, QlFailure> {
        if let Err(failure) = fetch_end(&bytes, at) {
            recycle(bytes);
            return Err(failure);
        }
        let page = self.ingest_under(derive, (cell, None), (bytes, Bound::Chunk), into, recycle)?;
        let item = page.items().first().map(|item| item.shipped);
        // The plant: an inline item, a peer's chunk or a read here, is read
        // as no record.
        let dropped = cfg!(inf_canary_ql_fetch_inline_dropped);
        match item {
            None => Ok(Fetched::Nothing),
            Some(Shipped::Inline { .. }) if dropped => Ok(Fetched::Nothing),
            Some(Shipped::Inline { handle, .. }) => Ok(Fetched::Inline(handle)),
            // `decode_fetch_reply` refuses a stub: a fetch's end is closed.
            Some(Shipped::Stub { .. }) => Err(QlFailure::LegInternal),
        }
    }

    /// The item the merge emitted, by the handle its receiver set: a handle
    /// this gather never set is the page's broken invariant.
    fn held(&self, handle: ItemHandle) -> Result<ItemHandle, QlFailure> {
        let reply = usize::try_from(handle.reply()).ok().and_then(|at| self.receivers.get(at));
        match reply {
            Some(Some(reply)) if reply.holds(handle.item()) => Ok(handle),
            Some(Some(_) | None) | None => Err(QlFailure::Stuck),
        }
    }

    /// The reuse arm's first step (ADR-0241 D2.3, D2.6): the stub's
    /// receiver, which holds nothing the page reads once the stub's position
    /// is in the merge, goes back to the pool, and its capacity leaves the
    /// statement's held bytes and the cell's gauge together; its place stays,
    /// empty, for the fetch's reply. A handle naming no receiver held is the
    /// page's broken invariant.
    fn release(
        &mut self,
        reply: ReplyHandle,
        recycle: &mut impl FnMut(Vec<u8>),
    ) -> Result<AdmitAt, QlFailure> {
        // The plant: the fetch takes a new receiver, its stub's kept.
        if cfg!(inf_canary_ql_fetch_new_receiver) {
            return Ok(AdmitAt::New);
        }
        let place = usize::try_from(reply.reply()).ok().and_then(|at| self.receivers.get_mut(at));
        let held = place.and_then(Option::take).ok_or(QlFailure::Stuck)?;
        let capacity = held.capacity();
        debug_assert!(self.held_bytes >= capacity, "a receiver's capacity is in its statement's");
        self.held_bytes = self.held_bytes.saturating_sub(capacity);
        let node = &self.node;
        node.query_gather_held_bytes
            .set(node.query_gather_held_bytes.get().saturating_sub(capacity));
        recycle(held.into_bytes());
        Ok(AdmitAt::Vacated(reply))
    }

    /// The coordinator's own fetch read whole (ADR-0241 D2.4, D2.5): checked
    /// at its record, admitted under the reply limit's receipt, and billed on
    /// the cell's gauge as a receiver is, the high-water raised to the
    /// statement's held bytes and its own. Never one of this gather's
    /// receivers, which cross suspensions: its own type, released at its
    /// drop. Its page's positions are not kept, so its capacity is its bill.
    fn whole(
        &self,
        derive: &Derive,
        (cell, at): (CellId, FetchAt<'_>),
        (bytes, within): (Vec<u8>, WithinReplyLimit),
        recycle: &mut impl FnMut(Vec<u8>),
    ) -> Result<Fetched, QlFailure> {
        if let Err(failure) = fetch_end(&bytes, at) {
            recycle(bytes);
            return Err(failure);
        }
        let (mut reply, page) =
            match HeldReply::admit(bytes, derive, (cell, 0), None, Bound::FetchHere(within)) {
                Ok(admitted) => admitted,
                Err((failure, bytes)) => {
                    recycle(bytes);
                    return Err(failure);
                }
            };
        // Read whole, the record is a match the reply limit measured: no
        // item, or a stub, is no whole read's.
        let Some(Shipped::Inline { handle, .. }) = page.items().first().map(|item| item.shipped)
        else {
            recycle(reply.into_bytes());
            return Err(QlFailure::LegInternal);
        };
        // The plant: the read keeps twice its capacity, past `admit`'s check.
        if cfg!(inf_canary_ql_gather_held_doubled) {
            reply.grow_doubled();
        }
        let held_bytes = reply.capacity();
        let node = &self.node;
        node.query_gather_held_bytes.set(node.query_gather_held_bytes.get() + held_bytes);
        let statement = self.held_bytes + held_bytes;
        if statement > node.query_gather_held_bytes_max.get() {
            node.query_gather_held_bytes_max.set(statement);
        }
        let item = handle.item();
        Ok(Fetched::Whole(WholeRead { reply, item, held_bytes, node: Rc::clone(node) }))
    }

    /// One leg alone, a refill sought from `from` on `cell`: run here or
    /// sent and awaited.
    async fn one_leg<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Rc<Shared<O, F>>,
        units: &GateUnits,
        proto: Protocol,
        (cell, from): (CellId, &OrderKey),
        leg: QueryLeg<'_>,
    ) -> Result<LegPage, QlFailure> {
        if cell == shared.cell {
            return self.here(shared, cell, leg, Some(from));
        }
        match send_query_leg(shared, units, cell, leg, None).await {
            Ok(waiter) => self.settle(shared, cell, waiter.await, Some(from)),
            Err(refused) => Err(QlFailure::Send(refused.into_reply(shared, proto))),
        }
    }

    /// This cell's leg, run in place: its reply is copied once out of the
    /// frame, which the next leg reuses, and held as its receiver. `after`
    /// is the position the leg was sought from, if any.
    fn here<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        cell: CellId,
        leg: QueryLeg<'_>,
        after: Option<&OrderKey>,
    ) -> Result<LegPage, QlFailure> {
        let derive = Derive::of(shared);
        let read = |answer: Result<&[u8], &'static str>| match answer {
            Ok(bytes) => {
                let mut receiver = shared.take_reply_buf();
                receiver.extend_from_slice(bytes);
                let recycle = &mut |buf| shared.recycle_reply_buf(buf);
                self.ingest(&derive, (cell, after), receiver, recycle)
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
        after: Option<&OrderKey>,
    ) -> Result<LegPage, QlFailure> {
        match outcome {
            OwnedOutcome::Reply(reply) if reply.is_error() => {
                Err(QlFailure::Leg(LegLine::Peer(reply)))
            }
            OwnedOutcome::Reply(reply) => {
                let recycle = &mut |buf| shared.recycle_reply_buf(buf);
                self.ingest(&Derive::of(shared), (cell, after), reply.into_bytes(), recycle)
            }
            OwnedOutcome::Ok
            | OwnedOutcome::Int(_)
            | OwnedOutcome::Nil
            | OwnedOutcome::Bool(_)
            | OwnedOutcome::Err(_)
            | OwnedOutcome::Stream { .. } => Err(QlFailure::LegInternal),
        }
    }

    /// A leg's reply where it enters, admitted whole by
    /// [`HeldReply::admit`] and held as its receiver; a refused reply holds
    /// nothing, and its buffer goes to `recycle`.
    fn ingest(
        &mut self,
        derive: &Derive,
        (cell, after): (CellId, Option<&OrderKey>),
        bytes: Vec<u8>,
        recycle: &mut impl FnMut(Vec<u8>),
    ) -> Result<LegPage, QlFailure> {
        self.ingest_under(derive, (cell, after), (bytes, Bound::Chunk), AdmitAt::New, recycle)
    }

    /// [`ingest`](Self::ingest) under `bound`, `into` a new place or the
    /// empty one a fetched stub's receiver left; any other place is the
    /// page's broken invariant.
    fn ingest_under(
        &mut self,
        derive: &Derive,
        (cell, after): (CellId, Option<&OrderKey>),
        (bytes, bound): (Vec<u8>, Bound),
        into: AdmitAt,
        recycle: &mut impl FnMut(Vec<u8>),
    ) -> Result<LegPage, QlFailure> {
        let reply = match into {
            AdmitAt::New => u32::try_from(self.receivers.len()).ok(),
            AdmitAt::Vacated(stub) => {
                let place =
                    usize::try_from(stub.reply()).ok().and_then(|at| self.receivers.get(at));
                place.is_some_and(Option::is_none).then_some(stub.reply())
            }
        };
        let Some(reply) = reply else {
            recycle(bytes);
            return Err(QlFailure::Stuck);
        };
        match HeldReply::admit(bytes, derive, (cell, reply), after, bound) {
            Ok((held, page)) => {
                self.hold(held, page.retained_bytes(), into);
                Ok(page)
            }
            Err((failure, bytes)) => {
                recycle(bytes);
                Err(failure)
            }
        }
    }

    /// Holds a leg's reply as its receiver until the page is written, its
    /// capacity and `positions`, the bytes the merge keeps of its page's
    /// positions (each at most the bytes it was copied from), added to the
    /// cell's held bytes and, past them, its high-water. A refill's replaced
    /// page is freed before its statement ends, so the sum is the most the
    /// statement holds. A new place is one of the page's count (ADR-0241
    /// D2.3); a fetched stub's reply takes the place `ingest_under` found
    /// empty.
    fn hold(&mut self, mut reply: HeldReply, positions: u64, into: AdmitAt) {
        // The plant: a receiver keeps twice its reply's capacity, as a
        // buffer grown by doubling would, past the check `admit` made.
        if cfg!(inf_canary_ql_gather_held_doubled) {
            reply.grow_doubled();
        }
        let capacity = reply.capacity() + positions;
        self.held_bytes += capacity;
        let node = &self.node;
        node.query_gather_held_bytes.set(node.query_gather_held_bytes.get() + capacity);
        if self.held_bytes > node.query_gather_held_bytes_max.get() {
            node.query_gather_held_bytes_max.set(self.held_bytes);
        }
        match into {
            AdmitAt::New => {
                let count = self.receivers.len();
                debug_assert!(
                    count < self.legs.held() as usize,
                    "past the page's receivers, D2.3's count"
                );
                self.receivers.push(Some(reply));
            }
            AdmitAt::Vacated(stub) => self.receivers[stub.reply() as usize] = Some(reply),
        }
    }

    /// One emitted item's pair, written at emission, from the receiver
    /// [`held`](Self::held) found holding it.
    fn write_pair(&self, handle: ItemHandle, w: &mut RespWriter<'_>) {
        match &self.receivers[handle.reply() as usize] {
            Some(reply) => write_pair(reply, handle.item(), w),
            None => debug_assert!(false, "an emitted item's receiver holds it"),
        }
    }

    /// The page is written: its receivers go back to the reply pool; an
    /// empty place gives back nothing.
    fn recycle<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        mut self,
        shared: &Shared<O, F>,
    ) {
        for receiver in self.receivers.drain(..).flatten() {
            shared.recycle_reply_buf(receiver.into_bytes());
        }
    }
}

/// One pair, written at emission: its key's bulk, then its document's text
/// serialized from the stored bytes checked where they entered, the bulk
/// `JSON.GET <key>` answers.
fn write_pair(reply: &HeldReply, item: u32, w: &mut RespWriter<'_>) {
    let pair = reply.pair(item);
    let begin = w.buffered_bytes();
    w.bulk(pair.pk);
    w.bulk_patched(|out| serialize_into(&pair.doc, &SerializeOpts::default(), out));
    let written = (w.buffered_bytes() - begin) as u64;
    debug_assert_eq!(written, pair.encoded_len, "`B` charged the pair the page wrote");
}

/// A fetch's reply checked at its record first, so a page of another record
/// or an open end is no fetch's. A stub's fetch meets the index gate, so its
/// refused end answers that refusal's line; a point meets none, so a refused
/// end is no point's.
fn fetch_end(bytes: &[u8], at: FetchAt<'_>) -> Result<(), QlFailure> {
    match decode_fetch_reply(bytes, at.record).map(|page| page.end) {
        Ok(LegEnd::Exhausted) => Ok(()),
        Ok(LegEnd::Refused(refusal)) if at.sent.is_some() => Err(QlFailure::Refused(refusal)),
        Ok(LegEnd::Limit | LegEnd::Budget | LegEnd::Refused(_)) | Err(_) => {
            Err(QlFailure::LegInternal)
        }
    }
}

/// A page that is one fetched stub's item alone (ADR-0141 D4): the stub
/// consumed, then the merge's next step, which closes it. `None` for any
/// other step: the page's broken invariant.
fn alone(merge: &mut Merge) -> Option<PageClose> {
    merge.stub_streamed();
    match merge.step() {
        Step::Close(close) => Some(close),
        Step::Emit(_) | Step::FetchStub { .. } | Step::Refill { .. } | Step::Stuck => None,
    }
}

/// The coordinator's own fetch of a match past one leg's bytes, read whole
/// (ADR-0241 D2.4): its head and one item, at most `Bound::FetchHere`, from
/// its read to its page's write and recycle, in one step. It is no receiver
/// of the gather, which crosses suspensions, but its own type, listed in
/// clippy.toml's `await-holding-invalid-types` with the types that carry it,
/// so a page that holds it across an `await` is a lint error. Its bytes are
/// on the cell's gauge from its read and leave at its drop, on every path.
struct WholeRead {
    reply: HeldReply,
    item: u32,
    held_bytes: u64,
    node: Rc<NodeInfo>,
}

impl WholeRead {
    fn write_pair(&self, w: &mut RespWriter<'_>) {
        write_pair(&self.reply, self.item, w);
    }

    /// The page is written: the read's buffer goes back to the reply pool.
    fn recycle<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        mut self,
        shared: &Shared<O, F>,
    ) {
        shared.recycle_reply_buf(self.reply.take_bytes());
    }
}

impl Drop for WholeRead {
    /// The read is written or its statement failed: its bytes leave its
    /// cell's gauge.
    fn drop(&mut self) {
        let node = &self.node;
        let held = node.query_gather_held_bytes.get();
        debug_assert!(held >= self.held_bytes, "the cell's sum holds each read's");
        node.query_gather_held_bytes.set(held.saturating_sub(self.held_bytes));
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
