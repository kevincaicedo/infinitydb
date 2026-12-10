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
//! enters; a program that is not an index range of documents is a protocol
//! refusal, never a page. A leg that reads nothing answers its refusal's
//! class, typed, for the coordinator to compose the round's reply; a leg
//! that errs answers the statement's error line, its outcome `Error`.

use core::num::NonZeroU32;

use inf_doc::FreezeScratch;
use inf_doc::path::EntryMeter;
use inf_fabric::{
    HeadOverGap, LegEnd, LegPosition, LegRefusal, PageReply, PageReplyWriter, QueryLeg,
    QueryResume, QuerySeek, encode_page_reply,
};
use inf_query::access::{AccessProgram, AccessStep, Projection};
use inf_query::leg::{LegError, LegRequest, LegResume, LegSink, Unfit, run_leg};
use inf_query::page::{PageEnd, Seek};
use inf_query::predicate::PredicateVm;
use inf_store::{IndexBinding, IndexReadRefusal};
use inf_wire::Refusal;

use super::*;
use crate::limits::{QL_LEG_BYTES_MAX, QL_LEG_FRAME_BYTES_MAX, QL_LEG_HEADER_BYTES_MAX};

/// The plane's one leg frame, reused leg after leg on its cell: the reply's
/// bytes and the freeze frames a tree-form match borrows. Both are reserved
/// when the plane is built and never grow: the bytes at
/// `QL_LEG_FRAME_BYTES_MAX`, which no leg passes since the step writer
/// refuses an item past the allowance; the stacks at a stored document's
/// depth.
pub(in crate::plane) struct LegFrame {
    bytes: Vec<u8>,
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
enum Answer {
    /// The leg's page reply, `bytes[start..]` of the frame.
    Frame(usize),
    /// The statement's typed error, as its reply's line; the frame dropped.
    Error(&'static str),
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
    ) -> Result<(&mut Vec<u8>, &mut FreezeScratch), Unfit> {
        let frame = self.writer.inline_item(LegPosition { key, pk }, stored_len);
        Ok((frame.map_err(|_| Unfit)?, &mut *self.freeze))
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
    let QueryLeg::Range { program, resume, items, limit } = leg;
    let mut frame = shared.query_leg_frame.borrow_mut();
    let Some(answer) = answer(shared, program, resume, items, limit, &mut frame) else {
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
    }
    let outcome = reply.outcome();
    staged.push((from, token, StagedReply::Bytes(start, scratch.len(), outcome)));
}

/// Runs a leg on this cell for its own coordinator: the answer a peer's
/// `QueryOp` gets, its reply's bytes read in place from the frame by
/// `read`, or the statement's error line. The frame is borrowed for the
/// call alone, so `read` decodes what it keeps before the leg returns.
/// `None`: a program that is no leg of a documents page over an index range.
pub(super) fn run_here<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, T>(
    shared: &Shared<O, F>,
    leg: QueryLeg<'_>,
    read: impl FnOnce(Result<&[u8], &'static str>) -> T,
) -> Option<T> {
    let QueryLeg::Range { program, resume, items, limit } = leg;
    let mut frame = shared.query_leg_frame.borrow_mut();
    let answer = answer(shared, program, resume, items, limit, &mut frame)?;
    Some(match answer {
        Answer::Error(line) => read(Err(line)),
        Answer::Frame(at) => read(Ok(&frame.bytes[at..])),
    })
}

/// The leg's answer, or `None` for bytes that are no leg of a documents
/// page over an index range.
fn answer<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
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
        now_ms: shared.now.get().0 / 1_000_000,
    };
    #[allow(clippy::disallowed_methods, reason = "meter: one a command on its cell (ADR-0217 D6)")]
    let mut meter = EntryMeter::new();
    let LegFrame { bytes, freeze } = frame;
    bytes.clear();
    let read = shared.store.borrow_mut().with_index(access.ns, binding, request.now_ms, |view| {
        let writer = PageReplyWriter::begin(bytes, QL_LEG_HEADER_BYTES_MAX, QL_LEG_BYTES_MAX);
        run_leg(view, &request, &mut meter, FrameSink { writer, freeze })
    });
    Some(match read {
        // No store of the namespace or no copy of the index here: no entry.
        Ok(None) => whole(bytes, LegEnd::Exhausted),
        Ok(Some(Ok(Ok(start)))) => Answer::Frame(start),
        Ok(Some(Ok(Err(HeadOverGap)))) => {
            debug_assert!(false, "a leg's head fits its bound");
            dropped(bytes, ERR_LEG_INTERNAL)
        }
        Ok(Some(Err(error))) => dropped(bytes, error_text(error)),
        Err(refusal) => refused(refusal, bytes),
    })
}

/// A page with no position as the frame's whole reply: an empty range, or a
/// refusal. What the leg wrote before is dropped.
fn whole(bytes: &mut Vec<u8>, end: LegEnd) -> Answer {
    bytes.clear();
    encode_page_reply(&PageReply { end, frontier: None, items: Vec::new() }, bytes);
    Answer::Frame(0)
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

/// A gate's refusal as the leg's typed end: the binding gone is `Unbound`;
/// a window's by its reply class (`exec::index_refusal`); an alias walk
/// past a limit `LimitReached`, the index left open.
fn refused(refusal: IndexReadRefusal, bytes: &mut Vec<u8>) -> Answer {
    let refusal = match refusal {
        IndexReadRefusal::Binding(_) => LegRefusal::Unbound,
        IndexReadRefusal::AliasOver { .. } => LegRefusal::LimitReached,
        IndexReadRefusal::Window(window) => match crate::exec::index_refusal(window) {
            Refusal::CapacityBusy(_) => LegRefusal::CapacityBusy,
            Refusal::LimitReached(_) => LegRefusal::LimitReached,
            // A read's window is a rebuild's: neither class answers one.
            Refusal::ResourceRefused(_) | Refusal::IdentityExhausted(_) => {
                debug_assert!(false, "a read's window refuses busy or at a limit");
                return dropped(bytes, ERR_LEG_INTERNAL);
            }
        },
    };
    whole(bytes, LegEnd::Refused(refusal))
}

pub(super) const ERR_LEG_INTERNAL: &str = "ERR internal: query leg";

/// The statement's error line for a leg's error.
fn error_text(error: LegError) -> &'static str {
    use inf_query::predicate::PredicateEvalError;
    match error {
        LegError::BadResumeKey => "ERR invalid cursor",
        LegError::Predicate(PredicateEvalError::FuelExhausted) => "ERR predicate fuel exhausted",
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
    }
}

#[cfg(test)]
#[path = "query_leg_tests.rs"]
mod query_leg_tests;
