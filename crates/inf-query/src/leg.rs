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
//!
//! A count leg ([`run_count_leg`], ADR-0237 D7) walks the same pager and
//! buffers nothing: it judges every member of each entry it examines and
//! ends only at `peek`, between entries, so its position is the last member
//! of an entry it read whole and a next page resumes strictly after it.

#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use core::num::NonZeroU32;

use inf_doc::FreezeScratch;
use inf_doc::path::{EntryMeter, EvalError};
use inf_store::{
    IndexMember, IndexView, Keyspace, NsId, OpError, PointRead, PointView, Resolved, ScanBudget,
    ScanPos, ScanRecord, ScanStep, ScanStop, ScanView, ScanVisitor, ScanWork, SoftMark,
};

use crate::access::RangeEdge;
use crate::limits::{QL_PREDICATE_FUEL, QL_SCAN_QUOTA, QL_SCAN_SOFT};
use crate::page::{PageEnd, PageError, PagePosition, RangePager, ScanEnd, Seek};
use crate::predicate::{PredicateEvalError, PredicateVm};

/// A leg's entry meter on its cell, the one meter every runner here takes:
/// started once a leg at its namespace's path entry limit as the cell's store
/// holds it (ADR-0244 D1; ADR-0217 D6). [`LegMeter::start`] is its one
/// constructor, so no leg meters at another limit: a meter started any other
/// way is a bare [`EntryMeter`], which no runner takes.
///
/// ```compile_fail,E0308
/// fn leg(view: &mut inf_store::IndexView<'_>, request: &inf_query::leg::CountRequest<'_>) {
///     let mut meter = inf_doc::path::EntryMeter::new();
///     let _ = inf_query::leg::run_count_leg(view, request, &mut meter);
/// }
/// ```
#[derive(Debug)]
pub struct LegMeter(EntryMeter);

impl LegMeter {
    /// The meter of one leg over `ns` on `keyspace`'s cell.
    #[must_use]
    pub fn start(keyspace: &Keyspace, ns: NsId) -> LegMeter {
        // The planted canary starts every leg at the ceiling.
        let entries_max = if cfg!(inf_canary_ns_limit_ql_ignored) {
            inf_doc::limits::PATH_WALK_ENTRIES_MAX
        } else {
            keyspace.doc_max_path_entries(ns)
        };
        #[allow(clippy::disallowed_methods, reason = "meter: one a leg on its cell (ADR-0217 D6)")]
        let meter = EntryMeter::with_limit(entries_max);
        LegMeter(meter)
    }

    /// The meter the leg's reads charge.
    fn entries(&mut self) -> &mut EntryMeter {
        &mut self.0
    }
}

/// Where a leg starts: a position `(key, pk)`, the whole of one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LegResume<'r> {
    /// By [`seek_for`](crate::merge::seek_for): `Within` on the position's
    /// own cell.
    pub seek: Seek,
    pub key: &'r [u8],
    pub pk: &'r [u8],
}

/// One leg's question.
pub struct LegRequest<'r> {
    pub lo: &'r RangeEdge,
    pub hi: &'r RangeEdge,
    pub residual: Option<&'r PredicateVm>,
    pub resume: Option<LegResume<'r>>,
    /// The leg's chunk, ⌈2p ÷ c⌉ items: at least one, by type.
    pub items: NonZeroU32,
    /// The statement's `LIMIT` left; `None`: no `LIMIT`. A spent `LIMIT`
    /// asks no leg, so it is nonzero by type.
    pub limit_remaining: Option<NonZeroU32>,
}

/// Where a leg writes its page: each match as the leg consumes it, then
/// its end and `F` once. The server's sink is the codec's step writer over
/// one frame a leg, so a match's stored bytes are copied once, by the
/// store, into the reply, and the leg allocates nothing a match. The sink
/// holds the reply's allowance (ADR-0142 A1.3): it charges each match
/// before a byte of it is written and refuses one past it.
pub trait LegSink {
    /// What the sink answers once its page is closed.
    type Closed;

    /// A match at `(key, pk)` whose stored bytes are `stored_len` long,
    /// written by `write`, the store's writer, into the sink's frame with
    /// the freeze frames beside it. The sink measures what `write` wrote
    /// against `stored_len`.
    ///
    /// # Errors
    /// [`Unheld`]: past the allowance (nothing written), or the store's
    /// write failed or wrote another length (the match cut back).
    fn inline(
        &mut self,
        key: &[u8],
        pk: &[u8],
        stored_len: usize,
        write: impl FnOnce(&mut Vec<u8>, &mut FreezeScratch) -> Result<(), OpError>,
    ) -> Result<(), Unheld>;

    /// A stub at `(key, pk)`: a first match over the leg's allowance, its
    /// stored length alone.
    ///
    /// # Errors
    /// [`Unfit`]: the page holds an item, or the stub is past the allowance.
    fn stub(&mut self, key: &[u8], pk: &[u8], stored_len: u64) -> Result<(), Unfit>;

    /// The leg's end and its frontier `F`, `(key, pk)` of the last record it
    /// consumed (`None` while it consumed none), after its last match. It
    /// takes the sink, so a page closes once.
    fn close(self, end: PageEnd, frontier: Option<(&[u8], &[u8])>) -> Self::Closed;
}

/// A match the sink refused before writing a byte of it: past the reply's
/// allowance, or a stub beside an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unfit;

/// Why the sink holds no part of an inline match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unheld {
    /// Refused before a byte of it was written: [`Unfit`]'s case.
    Unfit,
    /// The store could not write its bytes.
    Store(OpError),
    /// The store wrote other than the length it measured, so no page can
    /// state its body.
    BodyLength,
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
    /// A leg's first match its sink refused even as a stub: an allowance
    /// under the longest stub. No page can carry it, so the leg answers no
    /// page rather than one that holds nothing it consumed.
    Unfit,
    /// A match whose stored bytes the store wrote at another length than it
    /// measured: no page can state its body. The caller drops the frame.
    BodyLength,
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
    /// Past its deadline at the read's clock: a range or count leg consumes
    /// it as rejected, a point reads it absent (ADR-0237 D8.3).
    Expired,
    /// Refused by the residual: consumed.
    Rejected,
    Matched,
}

/// Runs one leg on `view`'s tree into `sink`. `meter` is the command's,
/// one a leg. On `Ok` the sink was closed, and its answer is returned; on
/// an error it is dropped unclosed.
///
/// # Errors
/// [`LegError`]: the statement's typed error, or `Found` for the gate.
pub fn run_leg<S: LegSink>(
    view: &mut IndexView<'_>,
    request: &LegRequest<'_>,
    meter: &mut LegMeter,
    sink: S,
) -> Result<S::Closed, LegError> {
    let meter = meter.entries();
    let resume = request.resume.map(|r| {
        let position = PagePosition { key: r.key.to_vec(), entry_ref: view.entry_ref_of(r.pk) };
        (position, r.seek)
    });
    let resume_at = resume.as_ref().map(|(position, seek)| (position, *seek));
    let mut pager =
        RangePager::new(request.lo, request.hi, resume_at, view.key_type(), QL_SCAN_QUOTA)
            .map_err(|PageError::BadResumeKey| LegError::BadResumeKey)?;
    let within = request
        .resume
        .filter(|r| r.seek == Seek::Within)
        .zip(resume.as_ref())
        .map(|(r, (position, _))| (position.entry_ref, r.key, r.pk));
    let mut leg = Leg::new(sink);
    loop {
        let peeked = match pager.peek(view.tree()) {
            Ok(peeked) => peeked,
            Err(end) => return Ok(leg.ended(PageEnd::from(end))),
        };
        let key = pager.key_of(&peeked);
        let members = match view.resolve(key, peeked.entry_ref(), meter)? {
            Resolved::Members(members) => members,
            Resolved::Empty | Resolved::Over(_) => return Err(LegError::Found),
        };
        for member in members.iter() {
            let resumed =
                within.filter(|(entry_ref, at, _)| *entry_ref == peeked.entry_ref() && *at == key);
            let resumed_pk = resumed.map(|(_, _, pk)| pk);
            match judge(&member, resumed_pk, request.residual, meter)? {
                Record::Before => continue,
                Record::Expired | Record::Rejected => leg.pass(key, member.key()),
                Record::Matched => {
                    if let Some(end) = leg.buffer(view, &member, key)? {
                        return Ok(leg.ended(end));
                    }
                }
            }
            if let Some(end) = leg.full(request) {
                return Ok(leg.ended(end));
            }
        }
        pager.consume(peeked);
    }
}

/// A count leg's question (ADR-0237 D7.1): no items and no `LIMIT`.
pub struct CountRequest<'r> {
    pub lo: &'r RangeEdge,
    pub hi: &'r RangeEdge,
    pub residual: Option<&'r PredicateVm>,
    /// The last record a page's earlier leg consumed on this cell, `(key,
    /// pk)`, sought strictly after its entry; `None`: the lower edge.
    pub resume: Option<(&'r [u8], &'r [u8])>,
    /// The entries the leg may examine: what its page has left of the quota.
    pub bound: NonZeroU32,
}

/// Why a count leg ended: it has no `LIMIT`, so no `Limit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountLegEnd {
    Exhausted,
    /// The bound is spent.
    Budget,
}

/// A count leg's answer: its end, its counts and its position, the last
/// record it consumed, in one buffer a leg.
#[derive(Debug)]
pub struct CountLeg {
    pub end: CountLegEnd,
    /// Group members matched (ADR-0141 D2), not entries.
    pub matched: u32,
    /// Entries charged against the bound.
    pub examined: u32,
    key: Vec<u8>,
    pk: Vec<u8>,
    consumed: bool,
}

impl CountLeg {
    /// `(key, pk)` of the last record consumed, `None` while none was.
    #[must_use]
    pub fn position(&self) -> Option<(&[u8], &[u8])> {
        self.consumed.then_some((&self.key[..], &self.pk[..]))
    }

    fn pass(&mut self, key: &[u8], pk: &[u8]) {
        self.key.clear();
        self.key.extend_from_slice(key);
        self.pk.clear();
        self.pk.extend_from_slice(pk);
        self.consumed = true;
    }

    fn ended(mut self, end: ScanEnd, pager: &RangePager) -> CountLeg {
        self.end = match end {
            ScanEnd::Exhausted => CountLegEnd::Exhausted,
            ScanEnd::Budget => CountLegEnd::Budget,
        };
        self.examined = pager.examined();
        self
    }
}

/// Runs one count leg on `view`'s tree (ADR-0237 D7.2): every member of an
/// examined entry is judged, a match counted, and the position moved at
/// each; the leg ends only at the pager's `peek`, between entries, so no
/// member of a read entry is left for a resume `After` it to pass.
///
/// # Errors
/// [`LegError`]: the statement's typed error, or `Found` for the gate.
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: an entry holds at most the alias walk's members, so `matched` is at most \
              members × the bound, a `u32` product the store's limits keep far under 2^32"
)]
pub fn run_count_leg(
    view: &mut IndexView<'_>,
    request: &CountRequest<'_>,
    meter: &mut LegMeter,
) -> Result<CountLeg, LegError> {
    let meter = meter.entries();
    let resume = request
        .resume
        .map(|(key, pk)| PagePosition { key: key.to_vec(), entry_ref: view.entry_ref_of(pk) });
    let resume_at = resume.as_ref().map(|position| (position, Seek::After));
    let mut pager =
        RangePager::new(request.lo, request.hi, resume_at, view.key_type(), request.bound)
            .map_err(|PageError::BadResumeKey| LegError::BadResumeKey)?;
    let mut leg = CountLeg {
        end: CountLegEnd::Exhausted,
        matched: 0,
        examined: 0,
        key: Vec::new(),
        pk: Vec::new(),
        consumed: false,
    };
    loop {
        let peeked = match pager.peek(view.tree()) {
            Ok(peeked) => peeked,
            Err(end) => return Ok(leg.ended(end, &pager)),
        };
        let key = pager.key_of(&peeked);
        let members = match view.resolve(key, peeked.entry_ref(), meter)? {
            Resolved::Members(members) => members,
            Resolved::Empty | Resolved::Over(_) => return Err(LegError::Found),
        };
        let mut entry_matched = false;
        // No exit inside an entry: the member loop runs to the group's end.
        for member in members.iter() {
            let matched = match judge(&member, None, request.residual, meter)? {
                // A count leg resumes `After` an entry, so no member is before.
                Record::Before => continue,
                Record::Expired | Record::Rejected => false,
                Record::Matched => true,
            };
            leg.pass(key, member.key());
            // The plant: entries with a match counted for their members, so a
            // group's second match is lost.
            if matched && !(cfg!(inf_canary_count_leg_counts_entries) && entry_matched) {
                leg.matched += 1;
            }
            entry_matched |= matched;
            // The plant: the bound checked after each member, as the range
            // leg's `full` is, so a leg stops inside an entry.
            if cfg!(inf_canary_count_leg_stops_in_entry) && pager.examined() >= request.bound.get()
            {
                return Ok(leg.ended(ScanEnd::Budget, &pager));
            }
        }
        pager.consume(peeked);
    }
}

/// A record's fate: before the resume position on its own entry, expired
/// (by the store's one predicate, at the read's clock), refused by the
/// residual, or a match.
fn judge(
    member: &IndexMember<'_>,
    resumed_pk: Option<&[u8]>,
    residual: Option<&PredicateVm>,
    meter: &mut EntryMeter,
) -> Result<Record, LegError> {
    if resumed_pk.is_some_and(|pk| member.key() <= pk) {
        return Ok(Record::Before);
    }
    let expired = member.is_expired();
    // The plant: an expired record is served under its stale entry.
    if expired && !cfg!(inf_canary_leg_serves_expired) {
        return Ok(Record::Expired);
    }
    // The plant: the residual is not judged, so every live record matches at
    // the range, count, point and fetch reads alike.
    let residual = if cfg!(inf_canary_leg_residual_unjudged) { None } else { residual };
    let Some(residual) = residual else { return Ok(Record::Matched) };
    let outcome =
        residual.eval(member.root(), QL_PREDICATE_FUEL, meter).map_err(LegError::Predicate)?;
    Ok(if outcome.verdict { Record::Matched } else { Record::Rejected })
}

/// A `$key` point's record judged (ADR-0237 D8.3): absent (no record, or
/// one past its deadline, whatever its type), read and rejected (a live
/// record the residual refuses, or a live record that is no document), or a
/// match.
#[derive(Debug)]
pub enum PointFate<'p, 'a> {
    Absent,
    Rejected,
    Matched(&'p PointView<'a>),
}

/// Judges a point's record by the legs' one [`judge`], its deadline before
/// its type: a record that is no document is absent once expired.
///
/// # Errors
/// The residual's [`LegError::Predicate`].
fn judge_point<'p, 'a>(
    read: &'p PointRead<'a>,
    residual: Option<&PredicateVm>,
    meter: &mut EntryMeter,
) -> Result<PointFate<'p, 'a>, LegError> {
    let view = match read {
        PointRead::Absent => return Ok(PointFate::Absent),
        // The plant: an expired record is judged live, so a string past its
        // deadline reads as a live record that is no document.
        PointRead::NotDocument { expired: true } if !cfg!(inf_canary_leg_serves_expired) => {
            return Ok(PointFate::Absent);
        }
        PointRead::NotDocument { .. } => return Ok(PointFate::Rejected),
        PointRead::Document(view) => view,
    };
    Ok(match judge(&view.member(), None, residual, meter)? {
        // `Before` needs a resume, which a point has none of.
        Record::Before | Record::Expired => PointFate::Absent,
        Record::Rejected => PointFate::Rejected,
        Record::Matched => PointFate::Matched(view),
    })
}

/// A `$key` point's fetch into `sink` (ADR-0237 D8.4): absent closes with
/// no position; read and rejected closes at the record, `(b"", key)`; a
/// match is its one inline item there, within the sink's allowance.
///
/// # Errors
/// [`LegError`]: the residual's, the store's, or `Unfit` for a match past
/// the sink's allowance.
pub fn run_point<S: LegSink>(
    read: &PointRead<'_>,
    key: &[u8],
    residual: Option<&PredicateVm>,
    meter: &mut LegMeter,
    mut sink: S,
) -> Result<S::Closed, LegError> {
    let at = Some((&b""[..], key));
    let view = match judge_point(read, residual, meter.entries())? {
        PointFate::Absent => return Ok(sink.close(PageEnd::Exhausted, None)),
        PointFate::Rejected => return Ok(sink.close(PageEnd::Exhausted, at)),
        PointFate::Matched(view) => view,
    };
    let stored = usize::try_from(view.stored_len()).unwrap_or(usize::MAX);
    let write = |frame: &mut Vec<u8>, freeze: &mut FreezeScratch| view.write_stored(frame, freeze);
    match sink.inline(b"", key, stored, write) {
        Ok(()) => Ok(sink.close(PageEnd::Exhausted, at)),
        Err(Unheld::Store(error)) => Err(LegError::Store(error)),
        Err(Unheld::BodyLength) => Err(LegError::BodyLength),
        Err(Unheld::Unfit) => Err(LegError::Unfit),
    }
}

/// A `$key` point's count (ADR-0237 D8.6): `(matched, examined)`, a live
/// record examined and a match counted, so `(1, 1)`, `(0, 1)` or, absent or
/// expired, `(0, 0)`.
///
/// # Errors
/// The residual's [`LegError::Predicate`].
pub fn count_point(
    read: &PointRead<'_>,
    residual: Option<&PredicateVm>,
    meter: &mut LegMeter,
) -> Result<(u32, u32), LegError> {
    Ok(match judge_point(read, residual, meter.entries())? {
        PointFate::Absent => (0, 0),
        PointFate::Rejected => (0, 1),
        PointFate::Matched(_) => (1, 1),
    })
}

/// A stub's fetch (ADR-0237 D8.2): the record `pk` of the entry `(key,
/// ref(pk))` the stub named, in the range its leg read.
pub struct StubRequest<'r> {
    pub lo: &'r RangeEdge,
    pub hi: &'r RangeEdge,
    pub residual: Option<&'r PredicateVm>,
    pub key: &'r [u8],
    pub pk: &'r [u8],
}

/// A stub's fetch into `sink` (ADR-0237 D8.2 to D8.4): the entry `(key,
/// ref(pk))` and its member `pk` alone, found by its full key, never by the
/// group's first member, so an alias that holds `key` is never served for a
/// `pk` gone from it. No entry, no such member, or an expired one close
/// with no position; a member the residual refuses closes at `(key, pk)`;
/// a match is its one inline item there. `Ok(None)`: a key outside the
/// range or past the index's key gate, which no stub's leg read, the peer's
/// protocol refusal.
///
/// # Errors
/// [`LegError`]: the residual's or the store's, `Found` for an entry the
/// gate refuses, `Unfit` for a match past the sink's allowance.
pub fn run_stub_fetch<S: LegSink>(
    view: &mut IndexView<'_>,
    request: &StubRequest<'_>,
    meter: &mut LegMeter,
    mut sink: S,
) -> Result<Option<S::Closed>, LegError> {
    let meter = meter.entries();
    let (key, pk) = (request.key, request.pk);
    let in_range = request.lo.admits_from_below(key) && request.hi.admits_from_above(key);
    if !crate::access::edge_len_ok(key.len(), view.key_type()) || !in_range {
        return Ok(None);
    }
    let entry_ref = view.entry_ref_of(pk);
    if !view.tree().contains(key, entry_ref) {
        return Ok(Some(sink.close(PageEnd::Exhausted, None)));
    }
    let members = match view.resolve(key, entry_ref, meter)? {
        Resolved::Members(members) => members,
        Resolved::Empty | Resolved::Over(_) => return Err(LegError::Found),
    };
    // The full-key compare: a group of one is taken to hold its entry's
    // key, so its member is served only when it is the stub's own record.
    // The plant: the group's first member is served, whoever it is.
    let member = if cfg!(inf_canary_ql_fetch_any_member) {
        members.iter().next()
    } else {
        members.iter().find(|member| member.key() == pk)
    };
    let Some(member) = member else { return Ok(Some(sink.close(PageEnd::Exhausted, None))) };
    let at = Some((key, pk));
    // The plant: the fetch skips the residual, so a version rewritten to
    // fail it between the stub's leg and its fetch is served.
    let residual = if cfg!(inf_canary_ql_fetch_unjudged) { None } else { request.residual };
    match judge(&member, None, residual, meter)? {
        // `Before` needs a resume, which a fetch has none of.
        Record::Before | Record::Expired => return Ok(Some(sink.close(PageEnd::Exhausted, None))),
        Record::Rejected => return Ok(Some(sink.close(PageEnd::Exhausted, at))),
        Record::Matched => {}
    }
    let stored = usize::try_from(view.stored_len(&member)).unwrap_or(usize::MAX);
    let write =
        |frame: &mut Vec<u8>, freeze: &mut FreezeScratch| view.write_stored(&member, frame, freeze);
    match sink.inline(key, pk, stored, write) {
        Ok(()) => Ok(Some(sink.close(PageEnd::Exhausted, at))),
        Err(Unheld::Store(error)) => Err(LegError::Store(error)),
        Err(Unheld::BodyLength) => Err(LegError::BodyLength),
        Err(Unheld::Unfit) => Err(LegError::Unfit),
    }
}

/// A leg in flight: its sink, `F` in one buffer a leg, and the matches it
/// handed the sink, whose allowance is the sink's.
struct Leg<S: LegSink> {
    sink: S,
    /// `F`'s key and pk, rewritten in place as records are consumed.
    frontier_key: Vec<u8>,
    frontier_pk: Vec<u8>,
    consumed: bool,
    held: u32,
}

impl<S: LegSink> Leg<S> {
    fn new(sink: S) -> Leg<S> {
        Leg { sink, frontier_key: Vec::new(), frontier_pk: Vec::new(), consumed: false, held: 0 }
    }

    /// Closes the sink with the leg's end and `F`: the leg is taken, so a
    /// leg ends once.
    fn ended(self, end: PageEnd) -> S::Closed {
        let frontier = self.consumed.then_some((&self.frontier_key[..], &self.frontier_pk[..]));
        self.sink.close(end, frontier)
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
        if request.limit_remaining.is_some_and(|left| self.held >= left.get()) {
            return Some(PageEnd::Limit);
        }
        (self.held >= request.items.get()).then_some(PageEnd::Budget)
    }

    /// Hands a match to the sink: its bytes inside the sink's allowance,
    /// written by the store into the sink's frame; a stub when it is the
    /// leg's first and over it (consumed, the leg ends); else the leg ends
    /// before it, `F` behind it.
    fn buffer(
        &mut self,
        view: &IndexView<'_>,
        member: &IndexMember<'_>,
        key: &[u8],
    ) -> Result<Option<PageEnd>, LegError> {
        let stored_len = view.stored_len(member);
        // A length past `usize` is past every allowance: the sink refuses it.
        let stored = usize::try_from(stored_len).unwrap_or(usize::MAX);
        let write = |frame: &mut Vec<u8>, freeze: &mut FreezeScratch| {
            view.write_stored(member, frame, freeze)
        };
        match self.sink.inline(key, member.key(), stored, write) {
            Ok(()) => {
                self.handed(key, member.key());
                return Ok(None);
            }
            Err(Unheld::Store(error)) => return Err(LegError::Store(error)),
            Err(Unheld::BodyLength) => return Err(LegError::BodyLength),
            Err(Unheld::Unfit) => {}
        }
        if self.held > 0 {
            // The plant: `F` passes the match that did not fit, so the
            // coordinator's resume skips it.
            if cfg!(inf_canary_leg_passes_unfit) {
                self.pass(key, member.key());
            }
            return Ok(Some(PageEnd::Budget));
        }
        self.sink
            .stub(key, member.key(), u64::from(stored_len))
            .map_err(|Unfit| LegError::Unfit)?;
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

/// A `.SCAN` documents leg's question (ADR-0237 A2.1, A2.2): at most
/// `items` matches under `work`, the peer's checked bounds.
pub struct ScanRequest<'r> {
    pub residual: Option<&'r PredicateVm>,
    pub items: NonZeroU32,
    pub work: ScanWork,
}

/// How a scan leg ended (ADR-0237 A2.3): its cell's table walked to its end,
/// or a budget reached where its walk stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanLegEnd {
    Exhausted,
    Budget,
}

/// Where a scan leg writes its matches, each at `(b"", pk)`, then its end
/// and next position once. As [`LegSink`], the sink holds the reply's
/// allowance and charges each match before a byte of it is written.
pub trait ScanSink {
    /// What the sink answers once its reply is closed.
    type Closed;

    /// A match at `pk`, its stored bytes `stored_len` long, written by
    /// `write` into the sink's frame.
    ///
    /// # Errors
    /// [`Unheld`], as [`LegSink::inline`].
    fn inline(
        &mut self,
        pk: &[u8],
        stored_len: usize,
        write: impl FnOnce(&mut Vec<u8>, &mut FreezeScratch) -> Result<(), OpError>,
    ) -> Result<(), Unheld>;

    /// A stub at `pk`: a first match over the leg's allowance.
    ///
    /// # Errors
    /// [`Unfit`]: the reply holds an item, or the stub is past the allowance.
    fn stub(&mut self, pk: &[u8], stored_len: u64) -> Result<(), Unfit>;

    /// The stored bytes the reply holds and its allowance, for the soft mark.
    fn bytes(&self) -> (u64, u64);

    /// The leg's end and where its walk stopped; it takes the sink.
    fn close(self, end: ScanLegEnd, next: Option<ScanPos<'_>>) -> Self::Closed;
}

/// A scan documents leg in flight: its sink, the matches it holds, and the
/// first error its judge met, which ends the walk.
struct ScanLeg<'r, 'm, S: ScanSink> {
    sink: S,
    request: &'r ScanRequest<'r>,
    meter: &'m mut EntryMeter,
    held: u32,
    error: Option<LegError>,
}

impl<'a, S: ScanSink> ScanVisitor<'a> for ScanLeg<'_, '_, S> {
    fn record(&mut self, record: ScanRecord<'a>) -> ScanStep {
        let ScanRecord::Document(doc) = record else { return ScanStep::Consumed };
        match judge(&doc.member(), None, self.request.residual, self.meter) {
            Err(error) => self.failed(error),
            // A walk hands live records alone: `Before` and `Expired` need a
            // resume or a deadline it never hands.
            Ok(Record::Before | Record::Expired | Record::Rejected) => ScanStep::Consumed,
            Ok(Record::Matched) => self.buffer(&doc),
        }
    }

    fn soft_reached(&self, soft: SoftMark) -> bool {
        let (bytes, allowance) = self.sink.bytes();
        soft.reached(u64::from(self.held), u64::from(self.request.items.get()))
            || soft.reached(bytes, allowance)
    }
}

impl<S: ScanSink> ScanLeg<'_, '_, S> {
    fn failed(&mut self, error: LegError) -> ScanStep {
        self.error = Some(error);
        ScanStep::Before
    }

    /// Hands a match to the sink at `(b"", pk)`: inside the allowance, or a
    /// stub when it is the leg's first; else the leg ends before it.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: the leg ends once `held` reaches `items`, a `u32`"
    )]
    fn buffer(&mut self, doc: &PointView<'_>) -> ScanStep {
        let pk = doc.member().key();
        let stored_len = doc.stored_len();
        let stored = usize::try_from(stored_len).unwrap_or(usize::MAX);
        let write =
            |frame: &mut Vec<u8>, freeze: &mut FreezeScratch| doc.write_stored(frame, freeze);
        match self.sink.inline(pk, stored, write) {
            Ok(()) => {
                self.held += 1;
                // The plant: the item budget rounds up to the group's end.
                let full = self.held >= self.request.items.get();
                if full && !cfg!(inf_canary_scan_quota_to_group_end) {
                    return ScanStep::ConsumedLast;
                }
                return ScanStep::Consumed;
            }
            Err(Unheld::Store(error)) => return self.failed(LegError::Store(error)),
            Err(Unheld::BodyLength) => return self.failed(LegError::BodyLength),
            Err(Unheld::Unfit) => {}
        }
        if self.held > 0 {
            return ScanStep::Before;
        }
        if self.sink.stub(pk, u64::from(stored_len)).is_err() {
            return self.failed(LegError::Unfit);
        }
        self.held = 1;
        ScanStep::ConsumedLast
    }
}

/// Runs one `.SCAN` documents leg on `view`'s table from `from` into `sink`
/// (ADR-0141 D5; ADR-0237 A2.2): its matches at `(b"", pk)`, then its end
/// and the position its walk stopped at, issued by the live table.
///
/// # Errors
/// [`LegError`]: the residual's, the store's, or `Unfit`.
pub fn run_scan_leg<'a, S: ScanSink>(
    view: &mut ScanView<'a>,
    from: Option<ScanPos<'a>>,
    request: &ScanRequest<'_>,
    meter: &mut LegMeter,
    sink: S,
) -> Result<S::Closed, LegError> {
    let budget = ScanBudget { work: request.work, soft: QL_SCAN_SOFT };
    let mut leg = ScanLeg { sink, request, meter: meter.entries(), held: 0, error: None };
    let stop = view.walk(from, budget, &mut leg);
    if let Some(error) = leg.error {
        return Err(error);
    }
    // A leg holds at most its items, the reader's bound (ADR-0237 A2.4); the
    // item plant breaks it on purpose, so the leg's oracle must be what sees it.
    debug_assert!(
        cfg!(inf_canary_scan_quota_to_group_end) || leg.held <= request.items.get(),
        "a scan leg past its items"
    );
    debug_assert!(stop_moved(from, stop), "a scan leg stopped where it started");
    Ok(match stop {
        ScanStop::Exhausted => leg.sink.close(ScanLegEnd::Exhausted, None),
        ScanStop::At(next) => leg.sink.close(ScanLegEnd::Budget, Some(next)),
    })
}

/// Whether a walk moved its leg's position (ADR-0237 A2.2): with a [`ScanWork`] a leg
/// loads its group and examines a record before it can stop, so it never
/// stops where it started.
fn stop_moved(from: Option<ScanPos<'_>>, stop: ScanStop<'_>) -> bool {
    match stop {
        ScanStop::Exhausted => true,
        ScanStop::At(next) => from != Some(next),
    }
}

/// A `.SCAN` `COUNT(*)` leg's answer (ADR-0237 A2.3): the records the
/// residual matched, the records live at the read whose home it walked,
/// and where its walk stopped (`None`: the table's end).
#[derive(Debug)]
pub struct ScanCount<'a> {
    pub matched: u32,
    pub examined: u32,
    pub next: Option<ScanPos<'a>>,
}

struct ScanCountLeg<'r, 'm> {
    residual: Option<&'r PredicateVm>,
    meter: &'m mut EntryMeter,
    matched: u32,
    examined: u32,
    error: Option<LegError>,
}

impl<'a> ScanVisitor<'a> for ScanCountLeg<'_, '_> {
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: each record examined costs a unit of the leg's `u32` work"
    )]
    fn record(&mut self, record: ScanRecord<'a>) -> ScanStep {
        self.examined += 1;
        let ScanRecord::Document(doc) = record else { return ScanStep::Consumed };
        match judge(&doc.member(), None, self.residual, self.meter) {
            Err(error) => {
                self.error = Some(error);
                ScanStep::Before
            }
            Ok(Record::Matched) => {
                self.matched += 1;
                ScanStep::Consumed
            }
            Ok(Record::Before | Record::Expired | Record::Rejected) => ScanStep::Consumed,
        }
    }

    /// A count leg is bounded by work alone (ADR-0141 D5).
    fn soft_reached(&self, _: SoftMark) -> bool {
        false
    }
}

/// Runs one `.SCAN` `COUNT(*)` leg on `view`'s table from `from` under
/// `work`: it buffers nothing and is bounded by work alone.
///
/// # Errors
/// The residual's [`LegError::Predicate`].
pub fn run_scan_count_leg<'a>(
    view: &mut ScanView<'a>,
    from: Option<ScanPos<'a>>,
    residual: Option<&PredicateVm>,
    work: ScanWork,
    meter: &mut LegMeter,
) -> Result<ScanCount<'a>, LegError> {
    let budget = ScanBudget { work, soft: QL_SCAN_SOFT };
    let meter = meter.entries();
    let mut leg = ScanCountLeg { residual, meter, matched: 0, examined: 0, error: None };
    let stop = view.walk(from, budget, &mut leg);
    if let Some(error) = leg.error {
        return Err(error);
    }
    // Each record examined paid a unit of the work, and a match is one of
    // them: the reader's two bounds (ADR-0237 A2.4).
    debug_assert!(leg.examined <= work.get().get(), "a count leg examined past its work");
    debug_assert!(leg.matched <= leg.examined, "a count leg matched past what it examined");
    debug_assert!(stop_moved(from, stop), "a scan leg stopped where it started");
    let next = match stop {
        ScanStop::Exhausted => None,
        ScanStop::At(next) => Some(next),
    };
    Ok(ScanCount { matched: leg.matched, examined: leg.examined, next })
}
