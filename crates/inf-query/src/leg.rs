//! One leg of an `INF.QL` index range on its cell (ADR-0141 D2 to D4;
//! ADR-0142 D1, A1.3): the page step over the serving tree of one
//! [`IndexView`], each entry resolved to the records it denotes, each
//! record filtered by its deadline and the residual, and each match
//! handed to the leg's [`LegSink`] as it is consumed: its stored bytes,
//! written once by the store into the sink's frame, inside the leg's
//! allowance or, first and over it, as a stub.
//!
//! A leg counts at the record, not the entry: inside an alias group order
//! and resume go by the full primary key (ADR-0141 D2), so the frontier `F`
//! it reports is the last record it consumed, `(key, pk)`, and a leg that
//! stops inside a group leaves the group's entry unconsumed for the next
//! leg's `Within` seek. It never serializes: the coordinator emits.

#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use inf_doc::FreezeScratch;
use inf_doc::path::{EntryMeter, EvalError};
use inf_store::{IndexMember, IndexView, OpError, Resolved};

use crate::access::RangeEdge;
use crate::limits::{QL_PREDICATE_FUEL, QL_SCAN_QUOTA};
use crate::page::{PageEnd, PageError, PagePosition, RangePager, Seek, Verdict};
use crate::predicate::{PredicateEvalError, PredicateVm};

/// Where a leg starts: a position `(key, pk)`, the whole of one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LegResume<'r> {
    /// By [`seek_for`](crate::merge::seek_for): `Within` on the position's
    /// own cell.
    pub seek: Seek,
    pub key: &'r [u8],
    pub pk: &'r [u8],
}

/// What a leg's reply charges for one item, in the reply's own bytes: the
/// codec's measure, from the item's key, pk and stored lengths (`None` for
/// a stub), so the allowance is counted in the frame that carries it.
pub type ItemBytes = fn(key_len: usize, pk_len: usize, stored_len: Option<usize>) -> usize;

/// One leg's question.
pub struct LegRequest<'r> {
    pub lo: &'r RangeEdge,
    pub hi: &'r RangeEdge,
    pub residual: Option<&'r PredicateVm>,
    pub resume: Option<LegResume<'r>>,
    /// The leg's chunk, ⌈2p ÷ c⌉ items: at least one.
    pub items: u32,
    /// The statement's `LIMIT` left; `None`: no `LIMIT`.
    pub limit_remaining: Option<u32>,
    /// The items' bytes the leg's reply may carry (ADR-0142 A1.3).
    pub bytes_max: usize,
    pub item_bytes: ItemBytes,
    /// The leg's clock, in ms: a record whose deadline is before it is
    /// absent (TTL truth beats index staleness).
    pub now_ms: u64,
}

/// Where a leg writes its page: each match as the leg consumes it, then
/// its end and `F` once. The server's sink is the codec's step writer over
/// one frame a leg, so a match's stored bytes are copied once, by the
/// store, into the reply, and the leg allocates nothing a match.
pub trait LegSink {
    /// Opens a match at `(key, pk)` whose stored bytes are `stored_len`
    /// long. The leg appends exactly those bytes to the frame returned,
    /// through the store's writer and the freeze frames beside it.
    fn inline(
        &mut self,
        key: &[u8],
        pk: &[u8],
        stored_len: usize,
    ) -> (&mut Vec<u8>, &mut FreezeScratch);

    /// A stub at `(key, pk)`: a first match over the leg's allowance, its
    /// stored length alone.
    fn stub(&mut self, key: &[u8], pk: &[u8], stored_len: u64);

    /// The leg's end and its frontier `F`, `(key, pk)` of the last record it
    /// consumed (`None` while it consumed none): once, after its last match.
    fn close(&mut self, end: PageEnd, frontier: Option<(&[u8], &[u8])>);
}

/// Why a leg answered no page. Each is the statement's typed error; `Found`
/// is the gate's, which answers the refusal for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegError {
    /// The resume key does not fit the index's key type.
    BadResumeKey,
    /// The residual's fuel or the command's meter is spent (ADR-0079 D6).
    Predicate(PredicateEvalError),
    /// A tree-form document the store could not freeze. Part of the match
    /// may be in the sink's frame: the caller drops the frame whole.
    Store(OpError),
    /// An entry with no record, or an alias walk past a limit: the gate
    /// refuses the statement after the call returns.
    Found,
}

impl From<EvalError> for LegError {
    fn from(error: EvalError) -> LegError {
        LegError::Predicate(PredicateEvalError::from(error))
    }
}

/// What the leg does with one record, by its place, deadline and verdict.
enum Record {
    /// Consumed by an earlier leg (`Within`): not this leg's.
    Before,
    /// Expired, or refused by the residual: consumed.
    Rejected,
    Matched,
}

/// Runs one leg on `view`'s tree into `sink`. `meter` is the command's,
/// one a leg. On `Ok` the sink was closed once; on an error it was not.
///
/// # Errors
/// [`LegError`]: the statement's typed error, or `Found` for the gate.
pub fn run_leg<S: LegSink>(
    view: &mut IndexView<'_>,
    request: &LegRequest<'_>,
    meter: &mut EntryMeter,
    sink: &mut S,
) -> Result<(), LegError> {
    debug_assert!(request.items >= 1, "a leg asks for an item");
    debug_assert!(request.limit_remaining != Some(0), "a spent LIMIT asks no leg");
    let resume = request.resume.map(|r| {
        let position = PagePosition { key: r.key.to_vec(), entry_ref: view.entry_ref_of(r.pk) };
        (position, r.seek)
    });
    let resume_at = resume.as_ref().map(|(position, seek)| (position, *seek));
    let mut pager =
        RangePager::new(request.lo, request.hi, resume_at, view.key_type(), QL_SCAN_QUOTA, None)
            .map_err(|PageError::BadResumeKey| LegError::BadResumeKey)?;
    let within = request
        .resume
        .filter(|r| r.seek == Seek::Within)
        .zip(resume.as_ref())
        .map(|(r, (position, _))| (position.entry_ref, r.key, r.pk));
    let mut leg = Leg::new(sink, request.bytes_max);
    loop {
        let peeked = match pager.peek(view.tree()) {
            Ok(peeked) => peeked,
            Err(end) => {
                leg.ended(end);
                return Ok(());
            }
        };
        let members = match view.resolve(peeked.key(), peeked.entry_ref(), meter)? {
            Resolved::Members(members) => members,
            Resolved::Empty | Resolved::Over(_) => return Err(LegError::Found),
        };
        let mut verdict = Verdict::Rejected;
        for member in members.iter() {
            let resumed = within.filter(|(entry_ref, key, _)| {
                *entry_ref == peeked.entry_ref() && *key == peeked.key()
            });
            match judge(&member, resumed.map(|(_, _, pk)| pk), request, meter)? {
                Record::Before => continue,
                Record::Rejected => leg.pass(peeked.key(), member.key()),
                Record::Matched => {
                    if let Some(end) = leg.buffer(view, &member, peeked.key(), request)? {
                        leg.ended(end);
                        return Ok(());
                    }
                    verdict = Verdict::Matched;
                }
            }
            if let Some(end) = leg.full(request) {
                leg.ended(end);
                return Ok(());
            }
        }
        pager.consume(peeked, verdict);
    }
}

/// A record's fate: before the resume position on its own entry, expired,
/// refused by the residual, or a match.
fn judge(
    member: &IndexMember<'_>,
    resumed_pk: Option<&[u8]>,
    request: &LegRequest<'_>,
    meter: &mut EntryMeter,
) -> Result<Record, LegError> {
    if resumed_pk.is_some_and(|pk| member.key() <= pk) {
        return Ok(Record::Before);
    }
    // The store's rule: a record is expired once the clock is past its
    // deadline's millisecond.
    let expired = member.expire_at_ms().is_some_and(|at| request.now_ms > at);
    // The plant: an expired record is served under its stale entry.
    if expired && !cfg!(inf_canary_leg_serves_expired) {
        return Ok(Record::Rejected);
    }
    let Some(residual) = request.residual else { return Ok(Record::Matched) };
    let outcome =
        residual.eval(member.root(), QL_PREDICATE_FUEL, meter).map_err(LegError::Predicate)?;
    Ok(if outcome.verdict { Record::Matched } else { Record::Rejected })
}

/// A leg in flight: its sink, `F` in one buffer a leg, the matches it
/// handed the sink, and the allowance they left.
struct Leg<'s, S: LegSink> {
    sink: &'s mut S,
    /// `F`'s key and pk, rewritten in place as records are consumed.
    frontier_key: Vec<u8>,
    frontier_pk: Vec<u8>,
    consumed: bool,
    held: u32,
    /// The reply's allowance its items have left.
    room: usize,
}

impl<'s, S: LegSink> Leg<'s, S> {
    fn new(sink: &'s mut S, room: usize) -> Leg<'s, S> {
        Leg {
            sink,
            frontier_key: Vec::new(),
            frontier_pk: Vec::new(),
            consumed: false,
            held: 0,
            room,
        }
    }

    fn ended(self, end: PageEnd) {
        let frontier = self.consumed.then_some((&self.frontier_key[..], &self.frontier_pk[..]));
        self.sink.close(end, frontier);
    }

    /// `F` passes a consumed record.
    fn pass(&mut self, key: &[u8], pk: &[u8]) {
        self.frontier_key.clear();
        self.frontier_key.extend_from_slice(key);
        self.frontier_pk.clear();
        self.frontier_pk.extend_from_slice(pk);
        self.consumed = true;
    }

    /// The leg holds its `LIMIT` left, or its chunk.
    fn full(&self, request: &LegRequest<'_>) -> Option<PageEnd> {
        if request.limit_remaining.is_some_and(|left| self.held >= left) {
            return Some(PageEnd::Limit);
        }
        (self.held >= request.items).then_some(PageEnd::Budget)
    }

    /// Hands a match to the sink: its bytes inside the allowance, written
    /// by the store into the sink's frame; a stub when it is the leg's first
    /// and over it (consumed, the leg ends); else the leg ends before it,
    /// `F` behind it.
    fn buffer(
        &mut self,
        view: &IndexView<'_>,
        member: &IndexMember<'_>,
        key: &[u8],
        request: &LegRequest<'_>,
    ) -> Result<Option<PageEnd>, LegError> {
        let stored_len = view.stored_len(member);
        let stored = usize::try_from(stored_len).unwrap_or(usize::MAX);
        let cost = (request.item_bytes)(key.len(), member.key().len(), Some(stored));
        if let Some(left) = self.room.checked_sub(cost) {
            let (frame, freeze) = self.sink.inline(key, member.key(), stored);
            let before = frame.len();
            view.write_stored(member, frame, freeze).map_err(LegError::Store)?;
            let written = frame.len().checked_sub(before);
            debug_assert_eq!(written, Some(stored), "the stored length is the bytes'");
            self.room = left;
            self.handed(key, member.key());
            return Ok(None);
        }
        if self.held > 0 {
            // The plant: `F` passes the match that did not fit, so the
            // coordinator's resume skips it.
            if cfg!(inf_canary_leg_passes_unfit) {
                self.pass(key, member.key());
            }
            return Ok(Some(PageEnd::Budget));
        }
        self.sink.stub(key, member.key(), u64::from(stored_len));
        self.handed(key, member.key());
        Ok(Some(PageEnd::Budget))
    }

    /// A match the sink holds: consumed, and counted toward the chunk.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: `full` ends the leg once `held` reaches `items`, a `u32`"
    )]
    fn handed(&mut self, key: &[u8], pk: &[u8]) {
        self.pass(key, pk);
        self.held += 1;
    }
}
