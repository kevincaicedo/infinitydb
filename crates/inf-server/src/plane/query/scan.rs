//! A `.SCAN` statement's page on its coordinator (ADR-0237 A2, D8.7;
//! ADR-0241 D4.1, A1): one leg a page, on the
//! cursor's cell or the first, cells in order, no merge. The leg ends at a
//! position, and the page's cursor names it on its cell; at its table's
//! end, and the cursor names the next cell's start, or the statement ends
//! at the last cell. A restart voids the cursor (ADR-0141 D6), and a full
//! parked set answers `TRYAGAIN scan capacity in use`, the cursor unchanged.
//!
//! A documents page holds its leg's reply as one receiver of one chunk, and
//! a second for its head (ADR-0241 D2.1, D2.4; ADR-0249 D8). A leg whose
//! first match is past one leg's bytes answers it as a stub, its one item: the
//! reply's `next` and the stub's pk are copied out, its receiver goes back,
//! and the stub is fetched into its place at `(b"", pk)` from the leg's cell
//! (ADR-0241 D2.3; ADR-0237 D8.2's `Scan` row), read whole there when it is
//! this cell, or streamed from a peer. A `COUNT(*)` page is the leg's two
//! counts, which the client sums.
//!
//! This cell's own leg meets its pace as a peer's does: with a token it is
//! read in place, and parked it is its fire's receiver, read as a peer's
//! reply (ADR-0241 D6).

use core::num::{NonZeroU16, NonZeroU32};

use inf_fabric::{LegPosition, QueryLeg, ScanEnd, ScanPosition, decode_scan_count_reply};
use inf_query::access::{Access, Projection};
use inf_query::cursor::{CursorRefusal, ScanAt, ScanResume, ScanScope, encode_scan, statement_fp};
use inf_query::limits::{QL_PAGE_ITEMS, QL_SCAN_QUOTA};
use inf_query::merge::{ItemHandle, ReplyHandle};
use inf_store::limits::INDEX_GROUP_SLOTS;

use super::held::{HeldReply, ScanHeld};
use super::query_leg::{ScanAsk, run_scan_here};
use super::scan_cell::{HereArrival, Restarted};
use super::scan_pace::Paced;
use super::*;

/// The statement's text, its compiled access and its program's bytes.
pub(super) struct Statement<'s> {
    pub(super) text: &'s [u8],
    pub(super) access: &'s Access,
    pub(super) program: &'s [u8],
}

/// A `.SCAN` statement's one page from `token`, or from its start.
pub(super) async fn scan_page<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    (entry, proto): (&mut HeldEntry<'_, O, F>, Protocol),
    (window, conn): (&mut Window<'_>, ConnKey),
    statement: Statement<'_>,
    token: Option<&[u8]>,
) -> Result<Page, Broken> {
    // Ahead of whatever the page counts: a held page is dispatched again.
    let legs = match statement.access.projection {
        Projection::Count => None,
        Projection::Documents => Some(window.gather(shared, conn, QL_STREAM_RECEIVERS)?),
    };
    shared.scan.note_consent_use();
    let cells = NonZeroU16::new(shared.cells).ok_or(QlFailure::Stuck)?;
    let scope = ScanScope {
        statement_fp: statement_fp(statement.text),
        ns: statement.access.ns,
        run: shared.node.run_id.get()[0],
        cells,
        limit: statement.access.limit.and_then(NonZeroU32::new),
    };
    let from = match token {
        Some(token) => resumed(shared, token, &scope)?,
        None => ScanResume { cell: CellId(0), at: ScanAt::CellStart, limit_remaining: scope.limit },
    };
    let program = statement.program;
    match legs {
        None => Ok(count_page(shared, units, proto, program, (&scope, &from)).await?),
        Some(legs) => {
            rows_page(shared, units, (entry, proto), legs, program, (&scope, &from)).await
        }
    }
}

/// The token's resume: another run or namespace id is a restart, counted
/// at this coordinator.
fn resumed<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    token: &[u8],
    scope: &ScanScope,
) -> Result<ScanResume, QlFailure> {
    inf_query::cursor::decode_scan(token, scope).map_err(|error| {
        let refusal = error.refusal();
        if refusal == CursorRefusal::ScanRestart {
            shared.scan.note_restart(Restarted::Cursor);
        }
        QlFailure::Cursor(refusal)
    })
}

/// A `COUNT(*)` page: its leg's `[matched, examined]` under the quota sent.
async fn count_page<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    program: &[u8],
    (scope, from): (&ScanScope, &ScanResume),
) -> Result<Page, QlFailure> {
    let ask = ScanAsk { at: wire_at(from.at), work: QL_SCAN_QUOTA, items: None };
    let bytes = scan_leg(shared, units, proto, from.cell, program, ask).await?;
    let read = decode_scan_count_reply(&bytes, QL_SCAN_QUOTA);
    shared.recycle_reply_buf(bytes);
    let reply = read.map_err(|_| QlFailure::LegInternal)?;
    let after = after_leg(scope.cells, from.cell, (reply.end, reply.next))?;
    let cursor = page_cursor(scope, after, None)?;
    Ok(Page {
        cursor,
        body: Body::Count { count: reply.body.matched, scanned: reply.body.examined },
    })
}

/// A documents page: its leg's matches, at most the page's items and the
/// `LIMIT` left, or its one stub fetched.
async fn rows_page<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    (entry, proto): (&mut HeldEntry<'_, O, F>, Protocol),
    legs: LegReceivers,
    program: &[u8],
    (scope, from): (&ScanScope, &ScanResume),
) -> Result<Page, Broken> {
    let items = from.limit_remaining.map_or(QL_PAGE_ITEMS, |left| left.min(QL_PAGE_ITEMS));
    let ask = ScanAsk { at: wire_at(from.at), work: QL_SCAN_QUOTA, items: Some(items) };
    let bytes = scan_leg(shared, units, proto, from.cell, program, ask).await?;
    let mut gather = Gather::new(Rc::clone(&shared.node), legs);
    let recycle = &mut |buf| shared.recycle_reply_buf(buf);
    let (held, handles) =
        gather.hold_scan(&Derive::of(shared), from.cell, bytes, items, recycle)?;
    // `next` and the stub's pk are the page's own now (ADR-0241 D2.3).
    let ScanHeld { end, next, stub } = held;
    let after = after_leg(scope.cells, from.cell, (end, next))?;
    let Some(pk) = stub else {
        let emitted = u32::try_from(handles.len()).map_err(|_| QlFailure::Stuck)?;
        let cursor = rows_cursor(scope, after, from.limit_remaining, emitted)?;
        return Ok(Page { cursor, body: Body::Rows { gather, emitted: handles } });
    };
    // The stub's receiver goes back before its fetch is sent; the fetch's
    // reply takes its place.
    let into = gather.release(ReplyHandle::new(0), recycle)?;
    let record = LegPosition { key: b"", pk: &pk };
    let at = FetchAt { sent: Some(record), record };
    let fetched = gather.fetch(shared, units, (entry, proto), (from.cell, into), program, at).await;
    let fetched = fetched.map_err(ungated)?;
    let stub_cursor = |emitted| rows_cursor(scope, after, from.limit_remaining, emitted);
    let (body, emitted) = match fetched {
        // Gone, expired or rejected now: the stub is consumed.
        Fetched::Nothing => (Body::Rows { gather, emitted: Vec::new() }, 0),
        Fetched::Inline(handle) => {
            let emitted = vec![gather.held(handle)?];
            (Body::Rows { gather, emitted }, 1)
        }
        // Read whole here: written in this step (ADR-0241 D2.4).
        Fetched::Whole(read) => {
            gather.recycle(shared);
            // The plant: the page yields once holding it.
            #[cfg(inf_canary_ql_fetch_here_across_yield)]
            super::super::pumps::YieldOnce::default().await;
            (Body::Whole(read), 1)
        }
        Fetched::Stream(stream) => {
            gather.recycle(shared);
            return match stub_cursor(1) {
                Ok(cursor) => Ok(Page { cursor, body: Body::Streamed { pk, stream } }),
                Err(failure) => Err(Broken::Abandoned(stream, failure)),
            };
        }
    };
    Ok(Page { cursor: stub_cursor(emitted)?, body })
}

/// A scan stub's fetch meets no gate: a refused end on it is no leg's
/// (ADR-0237 D8.4).
fn ungated(failure: QlFailure) -> QlFailure {
    match failure {
        QlFailure::Refused(_) => QlFailure::LegInternal,
        kept @ (QlFailure::Syntax
        | QlFailure::Statement(_)
        | QlFailure::Cursor(_)
        | QlFailure::Leg(_)
        | QlFailure::LegInternal
        | QlFailure::Stuck
        | QlFailure::Send(_)
        | QlFailure::ScanBusy) => kept,
    }
}

/// One scan leg on `cell`, its reply's bytes at the coordinator: a peer's,
/// sent and awaited, or this cell's at its pace (ADR-0241 D6),
/// read in place when it walks at once, else its fire's receiver, read as
/// a peer's reply. A full parked set here is the statement's `Busy`.
async fn scan_leg<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    cell: CellId,
    program: &[u8],
    ask: ScanAsk,
) -> Result<Vec<u8>, QlFailure> {
    let outcome = if cell == shared.cell {
        let now = shared.now.get();
        match shared.scan.arrive_here(shared, (program, ask), now) {
            HereArrival::Walk(token) => {
                return shared.scan.walk(token, |paced| here_walk(shared, (program, ask), paced));
            }
            HereArrival::Parked(wait) => wait.await,
            HereArrival::Busy => return Err(QlFailure::ScanBusy),
        }
    } else {
        let leg = QueryLeg::Scan { program, at: ask.at, work: ask.work, items: ask.items };
        match send_query_leg(shared, units, cell, leg, None).await {
            Ok(waiter) => waiter.await,
            Err(refused) => return Err(QlFailure::Send(refused.into_reply(shared, proto))),
        }
    };
    match outcome {
        OwnedOutcome::Reply(reply) if reply.is_error() => Err(QlFailure::Leg(LegLine::Peer(reply))),
        OwnedOutcome::Reply(reply) => Ok(reply.into_bytes()),
        OwnedOutcome::Ok
        | OwnedOutcome::Int(_)
        | OwnedOutcome::Nil
        | OwnedOutcome::Bool(_)
        | OwnedOutcome::Err(_)
        | OwnedOutcome::Stream { .. } => Err(QlFailure::LegInternal),
    }
}

/// This cell's leg walked at once inside its pace's walk, read in place:
/// its reply copied once out of the leg frame, which the next leg reuses,
/// as its receiver; with the units the leg spent, for the pace's debit.
fn here_walk<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    leg: (&[u8], ScanAsk),
    paced: Paced<'_>,
) -> (Result<Vec<u8>, QlFailure>, u64) {
    let read = |answer: Result<&[u8], &'static str>| match answer {
        Ok(bytes) => {
            let mut receiver = shared.take_reply_buf();
            receiver.extend_from_slice(bytes);
            Ok(receiver)
        }
        Err(line) => Err(QlFailure::Leg(LegLine::Here(line))),
    };
    let (read, units) = run_scan_here(shared, leg, paced, read);
    (read.unwrap_or(Err(QlFailure::LegInternal)), units)
}

/// A token's place as the wire sends it: a cell's start is no position.
fn wire_at(at: ScanAt) -> Option<ScanPosition> {
    match at {
        ScanAt::CellStart => None,
        ScanAt::Boundary { instance, home } => Some(ScanPosition::Boundary { instance, home }),
        ScanAt::InGroup { instance, home, epoch, stride, slot } => {
            Some(ScanPosition::InGroup { instance, home, epoch, stride, slot })
        }
    }
}

/// Where a statement goes on after its leg on `cell`.
#[derive(Clone, Copy)]
enum After {
    /// On `cell` at a position, or at a cell's start.
    At(CellId, ScanAt),
    /// The last cell's table is walked: the statement ends.
    Done,
}

/// A leg's end read: at its position on its cell, at the next cell's start,
/// or the statement's end at the last cell. A restart and a full parked set
/// answer their lines; a `slot` past a group, which the token's decoder
/// refuses, is the leg's error before a cursor is written (ADR-0237 A2.4).
fn after_leg(
    cells: NonZeroU16,
    cell: CellId,
    (end, next): (ScanEnd, Option<ScanPosition>),
) -> Result<After, QlFailure> {
    match (end, next) {
        (ScanEnd::Restart, _) => Err(QlFailure::Cursor(CursorRefusal::ScanRestart)),
        (ScanEnd::Busy, _) => Err(QlFailure::ScanBusy),
        (ScanEnd::Budget, Some(ScanPosition::Boundary { instance, home })) => {
            Ok(After::At(cell, ScanAt::Boundary { instance, home }))
        }
        (ScanEnd::Budget, Some(ScanPosition::InGroup { instance, home, epoch, stride, slot })) => {
            if usize::from(slot) >= INDEX_GROUP_SLOTS {
                return Err(QlFailure::LegInternal);
            }
            Ok(After::At(cell, ScanAt::InGroup { instance, home, epoch, stride, slot }))
        }
        // The reader refuses a `Budget` with no position.
        (ScanEnd::Budget, None) => Err(QlFailure::LegInternal),
        (ScanEnd::Exhausted, _) => {
            let next_cell = cell.0.checked_add(1).filter(|&next| next < cells.get());
            Ok(next_cell.map_or(After::Done, |next| After::At(CellId(next), ScanAt::CellStart)))
        }
    }
}

/// A documents page's cursor once `emitted` items are sent: the statement
/// ends when its `LIMIT` is spent (ADR-0237 A2.1), else at its table's end.
fn rows_cursor(
    scope: &ScanScope,
    after: After,
    limit: Option<NonZeroU32>,
    emitted: u32,
) -> Result<PageCursor, QlFailure> {
    let Some(left) = limit else { return page_cursor(scope, after, None) };
    let left = left.get().checked_sub(emitted).ok_or(QlFailure::Stuck)?;
    match NonZeroU32::new(left) {
        None => Ok(PageCursor::Done),
        Some(left) => page_cursor(scope, after, Some(left)),
    }
}

/// The token of `after` under `scope`, or the null at the statement's end.
fn page_cursor(
    scope: &ScanScope,
    after: After,
    limit_remaining: Option<NonZeroU32>,
) -> Result<PageCursor, QlFailure> {
    let After::At(cell, at) = after else { return Ok(PageCursor::Done) };
    let resume = ScanResume { cell, at, limit_remaining };
    encode_scan(scope, &resume).map(PageCursor::Resume).map_err(|_| QlFailure::Stuck)
}

impl Gather {
    /// A scan leg's reply, sent `items`, admitted as this page's one
    /// receiver: what the page reads of it, and its documents' handles.
    fn hold_scan(
        &mut self,
        derive: &Derive,
        cell: CellId,
        bytes: Vec<u8>,
        items: NonZeroU32,
        recycle: &mut impl FnMut(Vec<u8>),
    ) -> Result<(ScanHeld, Vec<ItemHandle>), QlFailure> {
        debug_assert!(self.receivers.is_empty(), "a drain page holds one receiver");
        match HeldReply::admit_scan(bytes, derive, cell, (QL_SCAN_QUOTA, items)) {
            Ok((reply, held)) => {
                let handles = reply.handles(0).collect();
                // A stub's pk is the page's position copy, at most the bytes
                // it was copied from, held across its fetch: billed with the
                // receiver, and on the gather until it goes (ADR-0241 D2.5).
                let positions = held.stub.as_ref().map_or(0, |pk| pk.capacity() as u64);
                self.hold(reply, positions, AdmitAt::New);
                Ok((held, handles))
            }
            Err((failure, bytes)) => {
                recycle(bytes);
                Err(failure)
            }
        }
    }
}

#[cfg(test)]
#[path = "scan_tests.rs"]
mod scan_tests;
