//! An `INF.QL` leg on its cell (ADR-0141 D3, D4; ADR-0142 A1.3): a peer's
//! `QueryOp` answered by one synchronous call of the store's index gate,
//! its page written as the leg reply's bytes.
//!
//! The reply is written once into the plane's one leg frame, reused leg
//! after leg: a gap for the head, each match's stored bytes written by the
//! store as the leg consumes it, then the head, known last, right-aligned
//! in the gap. It is pasted into the reply once, from the head's first
//! byte, through the writer's one door for encoded bytes. A leg that errs
//! drops the frame whole before its error line: nothing of it is pasted.
//!
//! The program is the peer's bytes, so it is validated here, where it
//! enters; a range leg whose program is not an index range of documents, or
//! a count leg whose program is not an index range's `COUNT(*)` or whose
//! bound passes `QL_SCAN_QUOTA` (ADR-0237 D7.5), is a protocol refusal,
//! never a page. A count leg's reply is its `CountReply`, written whole.
//! A leg that reads nothing answers its refusal's class, typed, for the
//! coordinator to compose the round's reply; a leg that errs answers the
//! statement's error line, its outcome `Error`. A scan leg walks its cell's
//! record table from its position under the work and items it was sent,
//! each refused off its row (ADR-0237 A2.2), and answers one `ScanReply`;
//! it meets its cell's pace first (ADR-0241 D6): it walks at once, parks
//! for its pace's fire, which answers it then, or answers `Busy`.

use core::num::NonZeroU32;

use inf_doc::FreezeScratch;
use inf_fabric::{
    CountEnd, CountReply, HeadOverGap, InlineRefused, LegEnd, LegPosition, LegRefusal, PageReply,
    PageReplyWriter, QueryLeg, QueryResume, QuerySeek, ScanCounts, ScanEnd, ScanItems,
    ScanPosition, ScanReply, ScanReplyWriter, encode_count_reply, encode_page_reply,
    encode_scan_reply,
};
use inf_query::access::{Access, AccessProgram, AccessStep, Projection};
use inf_query::leg::{
    CountLegEnd, CountRequest, LegError, LegMeter, LegRequest, LegResume, LegSink, ScanLegEnd,
    ScanRequest, ScanSink, StubRequest, Unfit, Unheld, count_point, reading_of, run_count_leg,
    run_leg, run_point, run_scan_count_leg, run_scan_leg, run_stub_fetch,
};
use inf_query::limits::{QL_PAGE_ITEMS_MAX, QL_SCAN_QUOTA};
use inf_query::page::{PageEnd, Seek};
use inf_query::predicate::PredicateVm;
use inf_store::limits::INDEX_GROUP_SLOTS;
use inf_store::{
    IndexBindError, IndexBinding, IndexReadRefusal, IndexState, Lent, NsId, OpError, ScanPos,
    ScanRestart, ScanView, ScanWithin, ScanWork, SlotRouter,
};

use super::scan_cell::{PeerArrival, Restarted};
use super::scan_pace::Paced;
use inf_wire::{Domain, Refusal};

use super::stream_producer::{FetchOpen, Unmeasured, WithinReplyLimit, measure_fetched};
use super::*;
use crate::limits::{
    QL_FETCH_HERE_BYTES_MAX, QL_LEG_BYTES_MAX, QL_LEG_FRAME_BYTES_MAX, QL_LEG_HEADER_BYTES_MAX,
    QL_POINT_COUNT_BOUND,
};

/// The plane's one leg frame, reused leg after leg on its cell: the reply's
/// bytes and the freeze frames a tree-form match borrows. Both are reserved
/// when the plane is built and never grow: the bytes at
/// `QL_LEG_FRAME_BYTES_MAX`, which no leg passes since the step writer
/// refuses an item past the allowance; the stacks at a stored document's
/// depth.
pub(in crate::plane) struct LegFrame {
    pub(in crate::plane) bytes: Vec<u8>,
    freeze: FreezeScratch,
}

impl LegFrame {
    pub(in crate::plane) fn reserved() -> LegFrame {
        // The plant: the frame grows lazily, by its legs' paths.
        let bytes = if cfg!(inf_canary_leg_frame_unreserved) {
            Vec::new()
        } else {
            Vec::with_capacity(QL_LEG_FRAME_BYTES_MAX)
        };
        LegFrame { bytes, freeze: FreezeScratch::with_stacks_reserved() }
    }

    /// The bytes the frame retains between legs, the cell's
    /// `query_leg_frame_bytes` (L5): its capacity and the freeze stacks'.
    pub(in crate::plane) fn retained_bytes(&self) -> usize {
        self.bytes.capacity() + self.freeze.bytes()
    }
}

/// What a leg answers its coordinator.
pub(in crate::plane) enum Answer {
    /// The leg's page reply, `bytes[start..]` of the frame.
    Frame(usize),
    /// The statement's typed error, as its reply's line; the frame dropped.
    Error(&'static str),
    /// A fetch's document past one leg's bytes, opened at this read as a
    /// read stream: its `StreamReady`, the frame's measured bytes (ADR-0237
    /// D8.4).
    Stream(inf_fabric::StreamId, u64),
}

/// A leg's sink: the codec's step writer over the plane's leg frame, which
/// holds the reply's allowance.
struct FrameSink<'f> {
    writer: PageReplyWriter<'f>,
    freeze: &'f mut FreezeScratch,
}

impl LegSink for FrameSink<'_> {
    /// The reply's first byte in the frame.
    type Closed = Result<usize, HeadOverGap>;

    fn inline(
        &mut self,
        key: &[u8],
        pk: &[u8],
        stored_len: usize,
        write: impl FnOnce(&mut Vec<u8>, &mut FreezeScratch) -> Result<(), OpError>,
    ) -> Result<(), Unheld> {
        let freeze = &mut *self.freeze;
        let at = LegPosition { key, pk };
        let body = |frame: &mut Vec<u8>| write(frame, freeze);
        self.writer.inline_item(at, stored_len, body).map_err(|refused| match refused {
            InlineRefused::Item(_) => Unheld::Unfit,
            InlineRefused::Write(error) => Unheld::Store(error),
            InlineRefused::BodyLength => Unheld::BodyLength,
        })
    }

    fn stub(&mut self, key: &[u8], pk: &[u8], stored_len: u64) -> Result<(), Unfit> {
        self.writer.stub_item(LegPosition { key, pk }, stored_len).map_err(|_| Unfit)
    }

    fn close(self, end: PageEnd, frontier: Option<(&[u8], &[u8])>) -> Self::Closed {
        let end = match end {
            PageEnd::Exhausted => LegEnd::Exhausted,
            PageEnd::Limit => LegEnd::Limit,
            PageEnd::Budget => LegEnd::Budget,
        };
        self.writer.finish(end, frontier.map(|(key, pk)| LegPosition { key, pk }))
    }
}

/// Answers a peer's `QueryOp` leg into `scratch`, staged for its `Reply`.
pub(in crate::plane) fn handle_leg<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    from: CellId,
    token: FabricToken,
    leg: QueryLeg<'_>,
    scratch: &mut ReplyStream,
    staged: &mut Vec<(CellId, FabricToken, StagedReply)>,
) {
    #[cfg(test)]
    shared.query.tap_leg(&leg);
    let mut frame = shared.query.leg_frame.borrow_mut();
    let answer = match leg {
        // A scan leg meets its cell's pace before its program is read: the
        // reading is the walk's work, under the pace's token.
        QueryLeg::Scan { program, at, work, items } => {
            let ask = ScanAsk { at, work, items };
            let now = shared.now.get();
            match shared.scan.arrive_peer(shared, (from, token), (program, ask), now) {
                PeerArrival::Walk(token) => shared
                    .scan
                    .walk(token, |paced| scan_answer(shared, (program, ask), paced, &mut frame)),
                PeerArrival::Parked => return,
                PeerArrival::Busy => Some(scan_busy(&mut frame.bytes, ask.items)),
            }
        }
        leg @ (QueryLeg::Range { .. } | QueryLeg::Count { .. } | QueryLeg::Fetch { .. }) => {
            answer(shared, leg, &mut frame, Some((from, token)))
        }
    };
    let Some(answer) = answer else {
        staged.push((from, token, StagedReply::Refused));
        return;
    };
    let start = scratch.len();
    let reply = scratch.open();
    let mut w = RespWriter::new(reply, Protocol::Resp2);
    match answer {
        Answer::Error(text) => w.error(text),
        // The writer's allowance and gap are one chunk's (`QL_LEG_BYTES_MAX`).
        Answer::Frame(at) => w.encoded(&frame.bytes[at..]),
        Answer::Stream(stream, length) => {
            staged.push((from, token, StagedReply::Stream(stream, length)));
            return;
        }
    }
    let outcome = reply.outcome();
    staged.push((from, token, StagedReply::Bytes(start, scratch.len(), outcome)));
}

/// Runs a range or count leg on this cell for its own coordinator: the
/// answer a peer's `QueryOp` gets, its reply's bytes read in place from the
/// frame by `read`, or the statement's error line. The frame is borrowed
/// for the call alone, so `read` decodes what it keeps before the leg
/// returns. `None`: a leg the peer refuses as a protocol error, a fetch,
/// which its coordinator reads through [`fetch_here`], and a scan leg,
/// which walks behind its pace's token through [`run_scan_here`].
pub(super) fn run_here<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, T>(
    shared: &Shared<O, F>,
    leg: QueryLeg<'_>,
    read: impl FnOnce(Result<&[u8], &'static str>) -> T,
) -> Option<T> {
    let mut frame = shared.query.leg_frame.borrow_mut();
    let answer = answer(shared, leg, &mut frame, None)?;
    match answer {
        Answer::Error(line) => Some(read(Err(line))),
        Answer::Frame(at) => Some(read(Ok(&frame.bytes[at..]))),
        // No stream opens without a peer's token: a fetch here is `None`.
        Answer::Stream(..) => None,
    }
}

/// The leg's answer by its kind, or `None` for a protocol refusal. A fetch
/// is a peer's alone, `from` its origin and token, whose stream it may open.
fn answer<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    leg: QueryLeg<'_>,
    frame: &mut LegFrame,
    from: Option<(CellId, FabricToken)>,
) -> Option<Answer> {
    let answer = match leg {
        QueryLeg::Range { program, resume, items, limit } => {
            range_answer(shared, program, resume, items, limit, frame)
        }
        QueryLeg::Count { program, resume, bound } => {
            count_answer(shared, program, resume, bound, frame)
        }
        QueryLeg::Fetch { program, at } => fetch_answer(shared, program, at, frame, from?),
        // A scan leg walks only behind its cell's pace (ADR-0241 D6): its
        // walk takes the pace's token, which no arm here holds.
        QueryLeg::Scan { .. } => None,
    }?;
    shared.query.note_leg();
    Some(answer)
}

/// Runs this cell's own scan leg in place inside its pace's walk
/// (ADR-0241 D6), its reply's bytes read from the frame by `read`, as
/// [`run_here`] reads a range leg's; with the units the leg spent, for the
/// pace's debit. `None`: a leg off its rows, which walks nothing.
pub(super) fn run_scan_here<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, T>(
    shared: &Shared<O, F>,
    leg: (&[u8], ScanAsk),
    paced: Paced<'_>,
    read: impl FnOnce(Result<&[u8], &'static str>) -> T,
) -> (Option<T>, u64) {
    let mut frame = shared.query.leg_frame.borrow_mut();
    let (answer, units) = scan_answer(shared, leg, paced, &mut frame);
    let read = match answer {
        Some(Answer::Error(line)) => Some(read(Err(line))),
        Some(Answer::Frame(at)) => Some(read(Ok(&frame.bytes[at..]))),
        // A scan leg opens no stream (ADR-0237 A2.3).
        Some(Answer::Stream(..)) | None => None,
    };
    (read, units)
}

/// A scan leg's question, as the wire carries it (ADR-0237 A2.1).
#[derive(Clone, Copy)]
pub(in crate::plane) struct ScanAsk {
    pub(in crate::plane) at: Option<ScanPosition>,
    pub(in crate::plane) work: NonZeroU32,
    pub(in crate::plane) items: Option<NonZeroU32>,
}

/// A documents scan leg's sink: the codec's scan writer over the plane's leg
/// frame, which holds the reply's allowance.
struct ScanFrameSink<'f> {
    writer: ScanReplyWriter<'f>,
    freeze: &'f mut FreezeScratch,
}

impl ScanSink for ScanFrameSink<'_> {
    /// The reply's first byte in the frame, and whether the leg ended inside
    /// a home group.
    type Closed = Result<(usize, bool), HeadOverGap>;

    fn inline(
        &mut self,
        pk: &[u8],
        stored_len: usize,
        write: impl FnOnce(&mut Vec<u8>, &mut FreezeScratch) -> Result<(), OpError>,
    ) -> Result<(), Unheld> {
        let freeze = &mut *self.freeze;
        let body = |frame: &mut Vec<u8>| write(frame, freeze);
        self.writer.inline_item(pk, stored_len, body).map_err(|refused| match refused {
            InlineRefused::Item(_) => Unheld::Unfit,
            InlineRefused::Write(error) => Unheld::Store(error),
            InlineRefused::BodyLength => Unheld::BodyLength,
        })
    }

    fn stub(&mut self, pk: &[u8], stored_len: u64) -> Result<(), Unfit> {
        self.writer.stub_item(pk, stored_len).map_err(|_| Unfit)
    }

    fn bytes(&self) -> (u64, u64) {
        let allowance = QL_LEG_BYTES_MAX as u64;
        (allowance.saturating_sub(self.writer.room() as u64), allowance)
    }

    fn close(self, end: ScanLegEnd, next: Option<ScanPos<'_>>) -> Self::Closed {
        let end = match end {
            ScanLegEnd::Exhausted => ScanEnd::Exhausted,
            ScanLegEnd::Budget => ScanEnd::Budget,
        };
        let in_group = next.is_some_and(|pos| pos.within().is_some());
        self.writer.finish(end, next.map(wire_position)).map(|start| (start, in_group))
    }
}

/// A walk's position as the wire carries it.
fn wire_position(pos: ScanPos<'_>) -> ScanPosition {
    let (instance, home) = (pos.instance(), pos.home());
    match pos.within() {
        None => ScanPosition::Boundary { instance, home },
        Some(ScanWithin { epoch, stride, slot }) => {
            ScanPosition::InGroup { instance, home, epoch, stride, slot }
        }
    }
}

/// A wire position judged against the live table (ADR-0141 A1.2): another
/// instance, an in-group position at another epoch, or a stride past the
/// live mask is `ScanRestart`, its cause for its counter.
fn live_position<'v>(
    view: &ScanView<'v>,
    at: Option<ScanPosition>,
) -> Result<Option<ScanPos<'v>>, Restarted> {
    let judged = match at {
        None => return Ok(None),
        Some(ScanPosition::Boundary { instance, home }) => {
            ScanPos::boundary(view, instance.get(), home)
        }
        Some(ScanPosition::InGroup { instance, home, epoch, stride, slot }) => {
            ScanPos::in_group(view, instance.get(), home, ScanWithin { epoch, stride, slot })
        }
    };
    judged.map(Some).map_err(|restart| match restart {
        ScanRestart::Instance => Restarted::Instance,
        ScanRestart::Epoch => Restarted::Epoch,
        ScanRestart::Stride => Restarted::Stride,
        ScanRestart::Slot => {
            // `scan_checked` refused it before the walk (ADR-0237 A2.2).
            debug_assert!(false, "a scan leg's slot past a group reached its walk");
            Restarted::Stride
        }
    })
}

/// A scan leg on ADR-0237 A2.2's rows: its program decoded once, a `.SCAN` of the
/// projection its `items` names, its work a walk's, its position's slot
/// inside a group.
struct ScanLeg {
    access: Access,
    at: Option<ScanPosition>,
    work: ScanWork,
    items: Option<NonZeroU32>,
}

/// A scan leg's bounds and program checked on ADR-0237 A2.2's rows: `work` from
/// `QL_SCAN_WORK_MIN` (`ScanWork`'s least) to `QL_SCAN_QUOTA`, read before
/// the program, as a count leg's bound is; a documents leg's `items` at
/// most `QL_PAGE_ITEMS_MAX`; a position's `slot` inside a group; then a
/// `.SCAN` of the projection its `items` names. `None`: the peer's
/// protocol refusal.
///
/// It takes the walk its pace began, so a leg's program is read once, in the
/// step that walks it: a leg parked or refused at a full parked set has read
/// none of it.
fn scan_checked(program: &[u8], ask: &ScanAsk, _paced: &Paced<'_>) -> Option<ScanLeg> {
    let work = ScanWork::new(ask.work.get()).filter(|work| work.get() <= QL_SCAN_QUOTA)?;
    let slot = match ask.at {
        Some(ScanPosition::InGroup { slot, .. }) => usize::from(slot),
        Some(ScanPosition::Boundary { .. }) | None => 0,
    };
    let items_on_row = ask.items.is_none_or(|items| items.get() <= QL_PAGE_ITEMS_MAX);
    if !items_on_row || slot >= INDEX_GROUP_SLOTS {
        return None;
    }
    let access = AccessProgram::from_bytes(program).ok()?.decode();
    match (&access.step, access.projection, ask.items) {
        (AccessStep::Scan, Projection::Documents, Some(_))
        | (AccessStep::Scan, Projection::Count, None) => {}
        (AccessStep::Scan, Projection::Documents, None)
        | (AccessStep::Scan, Projection::Count, Some(_))
        | (AccessStep::PkGet { .. } | AccessStep::IndexRange { .. }, _, _) => return None,
    }
    Some(ScanLeg { access, at: ask.at, work, items: ask.items })
}

/// A scan leg's reply (ADR-0237 A2.2, A2.3): its walk from `at` on this
/// cell's table of the program's namespace, inside its pace's walk; with
/// the units the leg spent, on its answer and on its error alike, which the
/// pace debits. A restart or a missing store walks nothing and spends the
/// leg's reading of its program alone (ADR-0245 A1.2); `None` is a leg off
/// its rows, which spends nothing: only a broken cell sends one.
fn scan_answer<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    (program, ask): (&[u8], ScanAsk),
    paced: Paced<'_>,
    frame: &mut LegFrame,
) -> (Option<Answer>, u64) {
    let Some(leg) = scan_checked(program, &ask, &paced) else { return (None, 0) };
    let ScanLeg { access, at, work, items } = leg;
    let residual = access.residual.as_ref().map(PredicateVm::new);
    let mut meter = LegMeter::start(&shared.store.borrow(), access.ns);
    let LegFrame { bytes, freeze } = frame;
    bytes.clear();
    let now = shared.now.get();
    let Some(items) = items else {
        let ask = (access.ns, at, work, now);
        let (answer, units) = scan_count_answer(shared, ask, residual.as_ref(), &mut meter, bytes);
        return (Some(answer), units);
    };
    let request = ScanRequest { residual: residual.as_ref(), items, work };
    let mut units = reading_of(residual.as_ref());
    let read = shared.store.borrow_mut().with_scan(access.ns, now, |view| {
        let from = live_position(view, at)?;
        let writer = ScanReplyWriter::begin(bytes, QL_LEG_BYTES_MAX);
        let spent =
            run_scan_leg(view, from, &request, &mut meter, ScanFrameSink { writer, freeze });
        units = spent.work.spent();
        Ok(spent.outcome)
    });
    let answer = match read {
        None => {
            shared.scan.note_leg(false);
            scan_frame(bytes, scan_whole(ScanEnd::Exhausted, ScanItems::new()))
        }
        Some(Err(cause)) => {
            shared.scan.note_restart(cause);
            scan_frame(bytes, scan_whole(ScanEnd::Restart, ScanItems::new()))
        }
        Some(Ok(Ok(Ok((start, in_group))))) => {
            shared.scan.note_leg(in_group);
            Answer::Frame(start)
        }
        Some(Ok(Ok(Err(HeadOverGap)))) => {
            debug_assert!(false, "a scan leg's head fits its gap");
            dropped(bytes, ERR_LEG_INTERNAL)
        }
        Some(Ok(Err(error))) => dropped(bytes, leg_error_line(&shared.query, error)),
    };
    (Some(answer), units)
}

/// A scan `COUNT(*)` leg's reply into `bytes`, with the units it spent, its
/// reading alone where it walked nothing.
fn scan_count_answer<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    (ns, at, work, now): (NsId, Option<ScanPosition>, ScanWork, Nanos),
    residual: Option<&PredicateVm>,
    meter: &mut LegMeter,
    bytes: &mut Vec<u8>,
) -> (Answer, u64) {
    let mut units = reading_of(residual);
    let counted = shared.store.borrow_mut().with_scan(ns, now, |view| {
        let from = live_position(view, at)?;
        let spent = run_scan_count_leg(view, from, residual, work, meter);
        units = spent.work.spent();
        Ok(spent.outcome.map(|leg| (leg.matched, leg.examined, leg.next.map(wire_position))))
    });
    let reply = match counted {
        None => {
            shared.scan.note_leg(false);
            scan_whole(ScanEnd::Exhausted, ScanCounts::default())
        }
        Some(Err(cause)) => {
            shared.scan.note_restart(cause);
            scan_whole(ScanEnd::Restart, ScanCounts::default())
        }
        Some(Ok(Err(error))) => {
            return (dropped(bytes, leg_error_line(&shared.query, error)), units);
        }
        Some(Ok(Ok((matched, examined, next)))) => {
            shared.scan.note_leg(matches!(next, Some(ScanPosition::InGroup { .. })));
            let end = if next.is_some() { ScanEnd::Budget } else { ScanEnd::Exhausted };
            ScanReply { end, next, body: ScanCounts { matched, examined } }
        }
    };
    encode_scan_reply(&reply, bytes);
    (Answer::Frame(0), units)
}

/// A scan reply that carries no position: an empty table, a restart, or a
/// full parked set.
pub(in crate::plane) fn scan_whole<B>(end: ScanEnd, body: B) -> ScanReply<B> {
    ScanReply { end, next: None, body }
}

/// `reply` as the frame's whole reply; what the leg wrote before is dropped.
fn scan_frame(bytes: &mut Vec<u8>, reply: ScanReply<ScanItems<'_>>) -> Answer {
    bytes.clear();
    encode_scan_reply(&reply, bytes);
    Answer::Frame(0)
}

/// A scan leg refused at a full parked set: `Busy`, nothing walked, its body
/// empty of the kind its leg reads (ADR-0237 A2.3).
fn scan_busy(bytes: &mut Vec<u8>, items: Option<NonZeroU32>) -> Answer {
    bytes.clear();
    match items {
        Some(_) => encode_scan_reply(&scan_whole(ScanEnd::Busy, ScanItems::new()), bytes),
        None => encode_scan_reply(&scan_whole(ScanEnd::Busy, ScanCounts::default()), bytes),
    }
    Answer::Frame(0)
}

/// A parked scan leg walked at its pace's fire: its reply, as its `Reply`
/// carries it, or `Refused` for a leg the peer refuses.
pub(in crate::plane) enum Walked {
    Reply(OwnedReply),
    Refused,
}

/// A parked scan leg's walk at its pace's fire (ADR-0241 D6), inside the
/// pace's walk, written into a reply buffer of its own, one chunk at most:
/// the frame's bytes, or the statement's error line with its outcome
/// `Error`; with the units the leg spent. A parked leg holds its program's
/// bytes, read here for the first time.
pub(in crate::plane) fn walk_parked<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    program: &[u8],
    ask: ScanAsk,
    paced: Paced<'_>,
) -> (Walked, u64) {
    let mut frame = shared.query.leg_frame.borrow_mut();
    let (answer, units) = scan_answer(shared, (program, ask), paced, &mut frame);
    let Some(answer) = answer else { return (Walked::Refused, units) };
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let mut w = RespWriter::new(reply.reply(), Protocol::Resp2);
    match answer {
        Answer::Error(text) => w.error(text),
        Answer::Frame(at) => w.encoded(&frame.bytes[at..]),
        // A scan leg opens no stream (ADR-0237 A2.3).
        Answer::Stream(..) => {
            debug_assert!(false, "a scan leg opens no stream");
            w.error(ERR_LEG_INTERNAL);
        }
    }
    (Walked::Reply(reply.finish()), units)
}

/// Whether this cell owns `key`, `cell_of(slot_of(key))`: a point is read
/// on its key's owner alone (ADR-0237 D8.2).
fn owns<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: &[u8],
) -> bool {
    // The plant: the point is read wherever its leg runs.
    cfg!(inf_canary_ql_point_runs_here)
        || shared.router.cell_of(SlotRouter::slot_of(key)) == shared.cell
}

/// A fetch leg's answer at a peer (ADR-0237 D8.2, D8.4): its record read
/// and judged at the read into the plane's leg frame; a match past one
/// leg's bytes opened as a read stream with no step between the judge and
/// the open, so the version streamed is the version judged. `None` for a
/// pairing of program and `at` no coordinator sends.
fn fetch_answer<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    program: &[u8],
    at: Option<LegPosition<'_>>,
    frame: &mut LegFrame,
    from: (CellId, FabricToken),
) -> Option<Answer> {
    let access = AccessProgram::from_bytes(program).ok()?.decode();
    let LegFrame { bytes, freeze } = frame;
    Some(match fetch_read(shared, &access, at, (bytes, freeze), &Allowance::OneLeg)? {
        Fetched::Page(start) => Answer::Frame(start),
        Fetched::Line(line) => dropped(bytes, line),
        Fetched::Unfit(record) => {
            bytes.clear();
            open_fetched(shared, from, access.ns, &record)
        }
    })
}

/// The coordinator's own fetch (ADR-0237 D8.4): its record read and judged
/// at the read into a reply buffer of its own under one leg's bytes, as a
/// peer's is. A match past them meets the reply limit as a peer's stream
/// does, at [`measure_fetched`], and within it is read again under one
/// whole document's allowance, with no step between, so it is held and
/// written as a local `JSON.GET` writes it: a document past the limit
/// answers `JSON.GET`'s line on every cell. `Ok` the page reply's bytes,
/// read within one leg's or whole with the limit's receipt, `Err` the
/// statement's line; `None` for a pairing no coordinator sends.
pub(super) fn fetch_here<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    program: &[u8],
    at: Option<LegPosition<'_>>,
) -> Option<Result<HereRead, &'static str>> {
    let access = AccessProgram::from_bytes(program).ok()?.decode();
    let mut frame = shared.query.leg_frame.borrow_mut();
    let mut bytes = shared.take_reply_buf();
    let freeze = &mut frame.freeze;
    let mut allowance = Allowance::OneLeg;
    let mut read = fetch_read(shared, &access, at, (&mut bytes, &mut *freeze), &allowance);
    if let Some(Fetched::Unfit(record)) = &read {
        read = match admit_whole(shared, access.ns, record) {
            Ok(within) => {
                allowance = Allowance::Whole(within);
                fetch_read(shared, &access, at, (&mut bytes, freeze), &allowance)
            }
            Err(line) => Some(Fetched::Line(line)),
        };
    }
    let answer = match read {
        Some(Fetched::Page(start)) => {
            // The head is right-aligned in its gap: the reply begins there.
            bytes.drain(..start);
            shared.query.note_leg();
            return Some(Ok(match allowance {
                Allowance::OneLeg => HereRead::OneLeg(bytes),
                Allowance::Whole(within) => HereRead::Whole(bytes, within),
            }));
        }
        Some(Fetched::Line(line)) => Some(Err(line)),
        Some(Fetched::Unfit(_)) => {
            debug_assert!(false, "no stored document's item passes the whole allowance");
            Some(Err(ERR_LEG_INTERNAL))
        }
        None => None,
    };
    shared.recycle_reply_buf(bytes);
    if answer.is_some() {
        shared.query.note_leg();
    }
    answer
}

/// A match past one leg's bytes on the coordinator's own cell against the
/// reply limit, at the one test a peer's open meets: the receipt for its
/// whole read, or the line it answers.
fn admit_whole<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    ns: NsId,
    record: &[u8],
) -> Result<WithinReplyLimit, &'static str> {
    let now = shared.now.get();
    let measured = match shared.store.borrow_mut().ns_store_mut(ns) {
        Some(mut store) => measure_fetched(&mut store, record, now),
        None => Err(Unmeasured::Gone),
    };
    match measured {
        Ok(measured) => Ok(measured.admitted()),
        Err(Unmeasured::TooLarge) => Err(crate::json::REPLY_TOO_LARGE),
        Err(Unmeasured::Gone) => {
            debug_assert!(false, "a record judged a match is measured with no step between");
            Err(ERR_LEG_INTERNAL)
        }
    }
}

/// What the coordinator's own fetch read (ADR-0241 D2.4): its page reply
/// within one leg's bytes, held as a receiver of one chunk, or read whole
/// with the reply limit's receipt, the one way to a bound past one chunk.
/// Its bytes are on no gauge until the gather bills them, so it is listed in
/// clippy.toml's `await-holding-invalid-types`: held across an `await`, it
/// is a lint error (ADR-0241 I2).
pub(super) enum HereRead {
    OneLeg(Vec<u8>),
    Whole(Vec<u8>, WithinReplyLimit),
}

/// A fetch's allowance on its one item's stored bytes (ADR-0237 D8.4).
enum Allowance {
    /// One leg's bytes, `QL_LEG_BYTES_MAX`, on every cell: a match past it
    /// is [`Fetched::Unfit`], which meets the reply limit before it travels.
    OneLeg,
    /// One item at its widest, a whole stored document's,
    /// `QL_FETCH_HERE_BYTES_MAX`: the coordinator's own fetch of a match the
    /// reply limit admitted, whose receipt is the one way here.
    Whole(WithinReplyLimit),
}

impl Allowance {
    fn bytes(&self) -> usize {
        match self {
            Allowance::OneLeg => QL_LEG_BYTES_MAX,
            Allowance::Whole(_) => QL_FETCH_HERE_BYTES_MAX,
        }
    }
}

/// A fetch's read: its page reply written into the bytes from the returned
/// start, the statement's line, or a match past its allowance with nothing
/// written, the record's key with it.
enum Fetched {
    Page(usize),
    Line(&'static str),
    Unfit(Vec<u8>),
}

/// A fetch's one read and judge (ADR-0237 D8.2, D8.3): a `$key` point on
/// its key's owner, or a stub's record `at` through the index gate on its
/// pk's owner, written by the leg writer into `bytes` under `allowance`.
/// `None` for every other pairing of program and `at`, a key out of the
/// stub's range among them: a broken coordinator.
fn fetch_read<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    access: &Access,
    at: Option<LegPosition<'_>>,
    (bytes, freeze): (&mut Vec<u8>, &mut FreezeScratch),
    allowance: &Allowance,
) -> Option<Fetched> {
    let allowance = allowance.bytes();
    let residual = access.residual.as_ref().map(PredicateVm::new);
    let mut meter = LegMeter::start(&shared.store.borrow(), access.ns);
    bytes.clear();
    let now = shared.now.get();
    let (record, read) = match (&access.step, access.projection, at) {
        (AccessStep::PkGet { key }, Projection::Documents, None) => {
            let into = (&mut *bytes, &mut *freeze, allowance);
            let read = point_read(shared, (access.ns, key), residual.as_ref(), &mut meter, into)?;
            (&key[..], read)
        }
        (
            AccessStep::IndexRange { index, generation, lo, hi, .. },
            Projection::Documents,
            Some(at),
        ) => {
            if !owns(shared, at.pk) {
                return None;
            }
            let binding = IndexBinding { id: *index, generation: *generation };
            let request =
                StubRequest { lo, hi, residual: residual.as_ref(), key: at.key, pk: at.pk };
            let read = shared.store.borrow_mut().with_index(access.ns, binding, now, |view| {
                let writer = PageReplyWriter::begin(bytes, QL_LEG_HEADER_BYTES_MAX, allowance);
                run_stub_fetch(view, &request, &mut meter, FrameSink { writer, freeze })
            });
            let read = match read {
                // No store of the namespace or no copy of the index here:
                // no entry, so the record is absent.
                Ok(None) => return Some(Fetched::Page(page_whole(bytes, LegEnd::Exhausted))),
                Ok(Some(Ok(Some(closed)))) => Ok(closed),
                Ok(Some(Ok(None))) => return None,
                Ok(Some(Err(error))) => Err(error),
                // The plant: the gate's refusal answered as an absent record,
                // so the stub is consumed and its page goes on without it.
                Err(_) if cfg!(inf_canary_ql_fetch_refused_absent) => {
                    return Some(Fetched::Page(page_whole(bytes, LegEnd::Exhausted)));
                }
                Err(refusal) => {
                    return Some(match leg_refusal(refusal) {
                        Ok(refusal) => Fetched::Page(page_whole(bytes, LegEnd::Refused(refusal))),
                        Err(line) => Fetched::Line(line),
                    });
                }
            };
            (at.pk, read)
        }
        // A scan page's stub, read as a point at `(b"", pk)` on its owner
        // (ADR-0237 A2, D8.2's `Scan` row). The plant refuses the row, as
        // every `Scan` fetch was refused before it.
        (AccessStep::Scan, Projection::Documents, Some(at))
            if at.key.is_empty() && !cfg!(inf_canary_ql_scan_fetch_refused) =>
        {
            let into = (&mut *bytes, &mut *freeze, allowance);
            let read = point_read(shared, (access.ns, at.pk), residual.as_ref(), &mut meter, into)?;
            (at.pk, read)
        }
        (AccessStep::PkGet { .. }, Projection::Documents, Some(_))
        | (AccessStep::IndexRange { .. }, Projection::Documents, None)
        | (AccessStep::PkGet { .. } | AccessStep::IndexRange { .. }, Projection::Count, _)
        | (AccessStep::Scan, Projection::Documents, _)
        | (AccessStep::Scan, Projection::Count, _) => return None,
    };
    Some(match read {
        Ok(Ok(start)) => Fetched::Page(start),
        Ok(Err(HeadOverGap)) => {
            debug_assert!(false, "a fetch's head fits its bound");
            Fetched::Line(ERR_LEG_INTERNAL)
        }
        Err(LegError::Unfit) => Fetched::Unfit(record.to_vec()),
        Err(error) => Fetched::Line(leg_error_line(&shared.query, error)),
    })
}

/// A record read and judged as a point on its key's owner, a `$key`
/// point's or a scan page's stub's (D8.2's `PkGet` and `Scan` rows),
/// written by the leg writer under `allowance`; `None` off its owner.
fn point_read<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    (ns, key): (NsId, &[u8]),
    residual: Option<&PredicateVm>,
    meter: &mut LegMeter,
    (bytes, freeze, allowance): (&mut Vec<u8>, &mut FreezeScratch, usize),
) -> Option<Result<Result<usize, HeadOverGap>, LegError>> {
    if !owns(shared, key) {
        return None;
    }
    let now = shared.now.get();
    Some(shared.store.borrow_mut().with_point(ns, key, now, |point| {
        let writer = PageReplyWriter::begin(bytes, QL_LEG_HEADER_BYTES_MAX, allowance);
        run_point(&point, key, residual, meter, FrameSink { writer, freeze })
    }))
}

/// A fetch's match past one leg's bytes opened as a read stream under the
/// fabric-origin mark of its `QueryOp`'s token (ADR-0237 D8.4; ADR-0229 D4,
/// D9): a read hold on the version just judged, its frame measured before
/// its first byte. A producer that cannot open answers its cause's line:
/// the caps' `-TRYAGAIN`, or `JSON.GET`'s line past the reply limit.
fn open_fetched<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    (from, token): (CellId, FabricToken),
    ns: NsId,
    record: &[u8],
) -> Answer {
    let now = shared.now.get();
    let mark = &shared.producer;
    // The mark's own record of the stream is taken with it: the open's
    // answer carries the stream, so no answer reads one without the other.
    let (open, _taken) = mark.under_mark(token, Lent::Named(ns), || {
        let open = match shared.store.borrow_mut().ns_store_mut(ns) {
            Some(mut store) => mark.open_fetched(&mut store, record, now),
            None => FetchOpen::Gone,
        };
        // The caps' ends and the open's `Begin`, as an apply's open has them.
        let argv: &[&[u8]] = &[b"INF.QL"];
        shared.observe_stream(ExecOrigin::Fabric(from), ExecScope::Ns(ns), argv, now);
        open
    });
    match open {
        FetchOpen::Opened(stream, length) => Answer::Stream(stream, length),
        FetchOpen::Refused => Answer::Error(Refusal::CapacityBusy(Domain::Reply).render()),
        FetchOpen::TooLarge => Answer::Error(crate::json::REPLY_TOO_LARGE),
        FetchOpen::Gone => {
            debug_assert!(false, "a record judged a match opens with no step between");
            Answer::Error(ERR_LEG_INTERNAL)
        }
    }
}

/// A `$key` point's count leg (ADR-0237 D8.6): its one record on its key's
/// owner, no resume, bound `QL_POINT_COUNT_BOUND`; `None` for any other.
fn point_count_answer<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    (ns, key, residual): (NsId, &[u8], Option<&inf_query::predicate::PredicateProgram>),
    resume: Option<LegPosition<'_>>,
    bound: NonZeroU32,
    frame: &mut LegFrame,
) -> Option<Answer> {
    if resume.is_some() || bound != QL_POINT_COUNT_BOUND || !owns(shared, key) {
        return None;
    }
    let residual = residual.map(PredicateVm::new);
    let mut meter = LegMeter::start(&shared.store.borrow(), ns);
    let now = shared.now.get();
    let counted = shared
        .store
        .borrow_mut()
        .with_point(ns, key, now, |point| count_point(&point, residual.as_ref(), &mut meter));
    let bytes = &mut frame.bytes;
    bytes.clear();
    let (matched, examined) = match counted {
        Ok(counts) => counts,
        Err(error) => return Some(dropped(bytes, leg_error_line(&shared.query, error))),
    };
    let position = (examined > 0).then_some(LegPosition { key: b"", pk: key });
    let reply = CountReply { end: CountEnd::Exhausted, position, matched, examined };
    encode_count_reply(&reply, bytes);
    Some(Answer::Frame(0))
}

/// A range leg's page, or `None` for bytes that are no leg of a documents
/// page over an index range.
fn range_answer<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    program: &[u8],
    resume: Option<QueryResume<'_>>,
    items: NonZeroU32,
    limit: Option<NonZeroU32>,
    frame: &mut LegFrame,
) -> Option<Answer> {
    let access = AccessProgram::from_bytes(program).ok()?.decode();
    let (binding, lo, hi) = match access.step {
        AccessStep::IndexRange { index, generation, lo, hi, .. } => {
            (IndexBinding { id: index, generation }, lo, hi)
        }
        AccessStep::PkGet { .. } | AccessStep::Scan => return None,
    };
    match access.projection {
        Projection::Documents => {}
        Projection::Count => return None,
    }
    let residual = access.residual.as_ref().map(PredicateVm::new);
    let request = LegRequest {
        lo: &lo,
        hi: &hi,
        residual: residual.as_ref(),
        resume: resume.map(|r| LegResume { seek: seek_of(r.seek), key: r.key, pk: r.pk }),
        items,
        limit_remaining: limit,
    };
    let mut meter = LegMeter::start(&shared.store.borrow(), access.ns);
    let LegFrame { bytes, freeze } = frame;
    bytes.clear();
    let now = shared.now.get();
    // The plant: a resumed leg reads under its binding's next generation, so
    // the binding check refuses a live binding stale.
    let binding = if cfg!(inf_canary_ql_live_binding_refused) && request.resume.is_some() {
        IndexBinding { generation: binding.generation + 1, ..binding }
    } else {
        binding
    };
    let read = shared.store.borrow_mut().with_index(access.ns, binding, now, |view| {
        let writer = PageReplyWriter::begin(bytes, QL_LEG_HEADER_BYTES_MAX, QL_LEG_BYTES_MAX);
        // An index leg is not paced (ADR-0241 D6 is `.SCAN`'s): its units
        // have no debit.
        run_leg(view, &request, &mut meter, FrameSink { writer, freeze }).outcome
    });
    Some(match read {
        // No store of the namespace or no copy of the index here: no entry.
        Ok(None) => whole(bytes, LegEnd::Exhausted),
        Ok(Some(Ok(Ok(start)))) => Answer::Frame(start),
        Ok(Some(Ok(Err(HeadOverGap)))) => {
            debug_assert!(false, "a leg's head fits its bound");
            dropped(bytes, ERR_LEG_INTERNAL)
        }
        Ok(Some(Err(error))) => dropped(bytes, leg_error_line(&shared.query, error)),
        Err(refusal) => match leg_refusal(refusal) {
            Ok(refusal) => whole(bytes, LegEnd::Refused(refusal)),
            Err(line) => dropped(bytes, line),
        },
    })
}

/// A count leg's reply (ADR-0237 D7), or `None` for a bound over the quota
/// or bytes that are no `COUNT(*)` over an index range.
fn count_answer<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    program: &[u8],
    resume: Option<LegPosition<'_>>,
    bound: NonZeroU32,
    frame: &mut LegFrame,
) -> Option<Answer> {
    if bound > QL_SCAN_QUOTA {
        return None;
    }
    let access = AccessProgram::from_bytes(program).ok()?.decode();
    if let AccessStep::PkGet { key } = &access.step {
        return match access.projection {
            Projection::Count => {
                let point = (access.ns, &key[..], access.residual.as_ref());
                point_count_answer(shared, point, resume, bound, frame)
            }
            Projection::Documents => None,
        };
    }
    let (binding, lo, hi) = match access.step {
        AccessStep::IndexRange { index, generation, lo, hi, .. } => {
            (IndexBinding { id: index, generation }, lo, hi)
        }
        AccessStep::PkGet { .. } | AccessStep::Scan => return None,
    };
    match access.projection {
        Projection::Count => {}
        Projection::Documents => return None,
    }
    let residual = access.residual.as_ref().map(PredicateVm::new);
    let request = CountRequest {
        lo: &lo,
        hi: &hi,
        residual: residual.as_ref(),
        resume: resume.map(|at| (at.key, at.pk)),
        bound,
    };
    let mut meter = LegMeter::start(&shared.store.borrow(), access.ns);
    let bytes = &mut frame.bytes;
    bytes.clear();
    let now = shared.now.get();
    let read = shared
        .store
        .borrow_mut()
        .with_index(access.ns, binding, now, |view| run_count_leg(view, &request, &mut meter));
    let none = CountReply { end: CountEnd::Exhausted, position: None, matched: 0, examined: 0 };
    let reply = match read {
        // No store of the namespace or no copy of the index here: no entry.
        Ok(None) => none,
        Ok(Some(Ok(leg))) => {
            let end = match leg.end {
                CountLegEnd::Exhausted => CountEnd::Exhausted,
                CountLegEnd::Budget => CountEnd::Budget,
            };
            let position = leg.position().map(|(key, pk)| LegPosition { key, pk });
            let reply = CountReply { end, position, matched: leg.matched, examined: leg.examined };
            encode_count_reply(&reply, bytes);
            return Some(Answer::Frame(0));
        }
        Ok(Some(Err(error))) => return Some(dropped(bytes, leg_error_line(&shared.query, error))),
        Err(refusal) => match leg_refusal(refusal) {
            Ok(refusal) => CountReply { end: CountEnd::Refused(refusal), ..none },
            Err(line) => return Some(dropped(bytes, line)),
        },
    };
    encode_count_reply(&reply, bytes);
    Some(Answer::Frame(0))
}

/// A page with no position as the frame's whole reply: an empty range, or a
/// refusal. What the leg wrote before is dropped.
fn whole(bytes: &mut Vec<u8>, end: LegEnd) -> Answer {
    Answer::Frame(page_whole(bytes, end))
}

/// [`whole`]'s bytes, from the returned start.
fn page_whole(bytes: &mut Vec<u8>, end: LegEnd) -> usize {
    bytes.clear();
    encode_page_reply(&PageReply { end, frontier: None, items: Vec::new() }, bytes);
    0
}

/// The statement's error line, the frame dropped whole: a store read or a
/// freeze that failed partway leaves nothing of the leg to paste.
fn dropped(bytes: &mut Vec<u8>, line: &'static str) -> Answer {
    bytes.clear();
    Answer::Error(line)
}

fn seek_of(seek: QuerySeek) -> Seek {
    match seek {
        QuerySeek::After => Seek::After,
        QuerySeek::Within => Seek::Within,
        QuerySeek::At => Seek::At,
    }
}

/// A gate's refusal as the leg's typed class: the binding gone is
/// `Unbound`, an index on its way out among them, and one this cell has yet
/// to flip to `Ready` is `NotReady`; a window's by its reply class
/// (`exec::index_refusal`); an alias walk past a limit `LimitReached`, the
/// index left open. `Err`: the internal line, for a window no read meets.
fn leg_refusal(refusal: IndexReadRefusal) -> Result<LegRefusal, &'static str> {
    Ok(match refusal {
        // The plant: an index not ready yet is answered as one that moved.
        IndexReadRefusal::Binding(_) if cfg!(inf_canary_ql_unready_as_moved) => LegRefusal::Unbound,
        IndexReadRefusal::Binding(
            IndexBindError::UnknownIndex
            | IndexBindError::StaleGeneration { .. }
            | IndexBindError::NotReady(IndexState::Ready | IndexState::Dropping),
        ) => LegRefusal::Unbound,
        IndexReadRefusal::Binding(IndexBindError::NotReady(
            IndexState::Declared | IndexState::Backfilling,
        )) => LegRefusal::NotReady,
        IndexReadRefusal::AliasOver { .. } => LegRefusal::LimitReached,
        IndexReadRefusal::Window(window) => match crate::exec::index_refusal(window) {
            Refusal::CapacityBusy(_) => LegRefusal::CapacityBusy,
            Refusal::LimitReached(_) => LegRefusal::LimitReached,
            // A read's window is a rebuild's: neither class answers one.
            Refusal::ResourceRefused(_) | Refusal::IdentityExhausted(_) => {
                debug_assert!(false, "a read's window refuses busy or at a limit");
                return Err(ERR_LEG_INTERNAL);
            }
        },
    })
}

pub(super) const ERR_LEG_INTERNAL: &str = "ERR internal: query leg";

/// The statement's error line for a leg's error, the one map from a
/// [`LegError`] to its line, counted on the cell that ran the leg: it takes
/// the cell's counters, so no caller reaches a line without them. The plant
/// answers the fuel line and counts nothing.
fn leg_error_line(query: &super::QueryCell, error: LegError) -> &'static str {
    use inf_query::predicate::PredicateEvalError;
    match error {
        LegError::BadResumeKey => "ERR invalid cursor",
        LegError::Predicate(PredicateEvalError::FuelExhausted) => {
            if !cfg!(inf_canary_ql_fuel_uncounted) {
                query.note_fuel_exhausted();
            }
            "ERR predicate fuel exhausted"
        }
        LegError::Predicate(PredicateEvalError::TooManyEntries) => {
            "ERR path examined too many entries"
        }
        LegError::Store(_) => "ERR document could not be read",
        // The gate answers a finding's refusal whatever the read returned;
        // only a planted resolver that records none reaches here.
        LegError::Found => ERR_LEG_INTERNAL,
        // The longest stub fits the allowance (`QL_LEG_BYTES_MAX`'s const
        // assertion), so no leg here reaches it.
        LegError::Unfit => ERR_LEG_INTERNAL,
        // The store wrote a match at another length than it measured: the
        // writer cut it back, and the frame is dropped before this line.
        LegError::BodyLength => ERR_LEG_INTERNAL,
    }
}

#[cfg(test)]
#[path = "query_leg_tests.rs"]
mod query_leg_tests;
