//! An `INF.QL` leg on its cell (ADR-0141 D3, D4; ADR-0142 A1.3): a peer's
//! `QueryOp` answered by one synchronous call of the store's index gate,
//! its page encoded as the leg reply's bytes.
//!
//! The program is the peer's bytes, so it is validated here, where it
//! enters; a program that is not an index range of documents is a protocol
//! refusal, never a page. A leg that reads nothing answers its refusal's
//! class, typed, for the coordinator to compose the round's reply; a leg
//! that errs answers the statement's error line, its outcome `Error`.

use core::num::NonZeroU32;

use inf_doc::path::EntryMeter;
use inf_fabric::{
    ItemBody, LegEnd, LegPosition, LegRefusal, PageItem, PageReply, QueryLeg, QueryResume,
    QuerySeek, encode_page_reply, page_item_len,
};
use inf_query::access::{AccessProgram, AccessStep, Projection};
use inf_query::leg::{LegBody, LegError, LegPage, LegRequest, LegResume, run_leg};
use inf_query::page::{PageEnd, Seek};
use inf_query::predicate::PredicateVm;
use inf_store::{IdxMaintRefusal, IndexBinding, IndexReadRefusal};
use inf_wire::Refusal;

use super::*;
use crate::limits::QL_LEG_BYTES_MAX;

/// What a leg answers its coordinator.
enum Answer {
    Page(LegPage),
    Refused(LegRefusal),
    /// The statement's typed error, as its reply's line.
    Error(&'static str),
}

/// Answers a peer's `QueryOp` leg into `scratch`, staged for its `Reply`.
pub(super) fn handle_leg<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    from: CellId,
    token: FabricToken,
    leg: QueryLeg<'_>,
    scratch: &mut ReplyStream,
    staged: &mut Vec<(CellId, FabricToken, StagedReply)>,
) {
    let QueryLeg::Range { program, resume, items, limit } = leg;
    let Some(answer) = answer(shared, program, resume, items, limit) else {
        staged.push((from, token, StagedReply::Refused));
        return;
    };
    let start = scratch.len();
    let reply = scratch.open();
    let mut w = RespWriter::new(reply, Protocol::Resp2);
    match answer {
        Answer::Error(text) => w.error(text),
        Answer::Refused(refusal) => {
            let page = PageReply { end: LegEnd::Refused(refusal), frontier: None, items: vec![] };
            w.encoded(&encoded(&page));
        }
        Answer::Page(page) => w.encoded(&encoded(&reply_of(&page))),
    }
    let outcome = reply.outcome();
    staged.push((from, token, StagedReply::Bytes(start, scratch.len(), outcome)));
}

/// The leg's answer, or `None` for bytes that are no leg of a documents
/// page over an index range.
fn answer<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    program: &[u8],
    resume: Option<QueryResume<'_>>,
    items: u32,
    limit: Option<NonZeroU32>,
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
    if items == 0 {
        return None;
    }
    let residual = access.residual.as_ref().map(PredicateVm::new);
    let request = LegRequest {
        lo: &lo,
        hi: &hi,
        residual: residual.as_ref(),
        resume: resume.map(|r| LegResume { seek: seek_of(r.seek), key: r.key, pk: r.pk }),
        items,
        limit_remaining: limit.map(NonZeroU32::get),
        bytes_max: QL_LEG_BYTES_MAX,
        item_bytes: page_item_len,
        now_ms: shared.now.get().0 / 1_000_000,
    };
    #[allow(clippy::disallowed_methods, reason = "meter: one a command on its cell (ADR-0217 D6)")]
    let mut meter = EntryMeter::new();
    let read = shared
        .store
        .borrow_mut()
        .with_index(access.ns, binding, request.now_ms, |view| run_leg(view, &request, &mut meter));
    Some(match read {
        // No store of the namespace or no copy of the index here: no entry.
        Ok(None) => {
            Answer::Page(LegPage { end: PageEnd::Exhausted, frontier: None, items: vec![] })
        }
        Ok(Some(Ok(page))) => Answer::Page(page),
        Ok(Some(Err(error))) => Answer::Error(error_text(error)),
        Err(refusal) => refused(refusal),
    })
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
fn refused(refusal: IndexReadRefusal) -> Answer {
    match refusal {
        IndexReadRefusal::Binding(_) => Answer::Refused(LegRefusal::Unbound),
        IndexReadRefusal::AliasOver { .. } => Answer::Refused(LegRefusal::LimitReached),
        IndexReadRefusal::Window(window) => window_answer(window),
    }
}

fn window_answer(window: IdxMaintRefusal) -> Answer {
    match crate::exec::index_refusal(window) {
        Refusal::CapacityBusy(_) => Answer::Refused(LegRefusal::CapacityBusy),
        Refusal::LimitReached(_) => Answer::Refused(LegRefusal::LimitReached),
        // A read's window is a rebuild's: neither class answers one.
        Refusal::ResourceRefused(_) | Refusal::IdentityExhausted(_) => {
            debug_assert!(false, "a read's window refuses busy or at a limit");
            Answer::Error(ERR_LEG_INTERNAL)
        }
    }
}

const ERR_LEG_INTERNAL: &str = "ERR internal: query leg";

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
    }
}

/// The codec's form of a leg's page.
fn reply_of(page: &LegPage) -> PageReply<'_> {
    let end = match page.end {
        PageEnd::Exhausted => LegEnd::Exhausted,
        PageEnd::Limit => LegEnd::Limit,
        PageEnd::Budget => LegEnd::Budget,
    };
    let frontier = page.frontier.as_ref().map(|(key, pk)| LegPosition { key, pk });
    let items = page
        .items
        .iter()
        .map(|item| PageItem {
            at: LegPosition { key: &item.key, pk: &item.pk },
            body: match &item.body {
                LegBody::Inline(bytes) => ItemBody::Inline(bytes),
                LegBody::Stub { stored_len } => ItemBody::Stub { stored_len: *stored_len },
            },
        })
        .collect();
    PageReply { end, frontier, items }
}

fn encoded(page: &PageReply<'_>) -> Vec<u8> {
    let mut out = Vec::with_capacity(inf_fabric::page_reply_len(page));
    encode_page_reply(page, &mut out);
    debug_assert!(
        out.len() <= inf_fabric::limits::REPLY_CHUNK_BYTES_MAX,
        "a leg's reply travels inline, one chunk"
    );
    out
}

#[cfg(test)]
#[path = "query_leg_tests.rs"]
mod query_leg_tests;
