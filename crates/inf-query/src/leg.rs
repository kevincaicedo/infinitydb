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
//!
//! Every residual a leg runs is judged in one place, [`judge`], which takes
//! the leg's one work counter and charges it the record's steps at the
//! scale (ADR-0245 D7): a rows leg's is its pager's, a scan leg's its walk's.
//! The counter opens with the leg's reading of its program spent (A1.2).
//! A record the leg cannot pay from what it has left is left whole for the
//! next leg; one no leg can pay, its whole cap spent, is the statement's
//! error. A point, a stub's fetch and an index count leg judge under the
//! cap, uncharged by name.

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
    IndexMember, IndexView, Keyspace, LegStart, LegWork, NsId, OpError, PkRef, PointRead,
    PointView, Resolved, ScanBudget, ScanPos, ScanRecord, ScanStep, ScanStop, ScanView,
    ScanVisitor, ScanWork, SoftMark,
};

use crate::access::RangeEdge;
use crate::limits::{
    QL_PREDICATE_FUEL, QL_RESIDUAL_STEPS_PER_WORK, QL_SCAN_QUOTA, QL_SCAN_SOFT, residual_units,
};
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
    /// Its residual spent the hand-off, under the cap (ADR-0245 D7.3): the
    /// leg ends before it, not consumed, and the next leg judges it whole.
    Unpaid,
}

/// A charged leg's answer and its work counter at its end: the units it
/// spent, its program's reading, its walk's or its pager's and its
/// residual's, on its answer and on its error alike (ADR-0245 D7.6, A1.2).
/// The cell that ran a `.SCAN` leg paces its next leg by them (ADR-0241 D6);
/// they cross no wire.
#[must_use]
#[derive(Debug)]
pub struct Spent<T> {
    pub outcome: Result<T, LegError>,
    pub work: LegWork,
}

/// The work units a charged leg's reading of its program costs, spent before
/// its first group or entry (ADR-0245 A1.1): its residual's, and none with no
/// residual.
#[must_use]
pub fn reading_of(residual: Option<&PredicateVm>) -> u64 {
    residual.map_or(0, |vm| vm.program().reading_units())
}

/// Whose work a [`judge`] charges (ADR-0245 D7.2): a charged leg's one
/// counter with the record's start flag, or no counter, by name.
enum LegCharge<'w> {
    Leg(&'w mut LegWork, LegStart),
    Uncharged(Uncharged),
}

/// A judge that charges no counter, by its caller: a `$key` point and a
/// stub's fetch judge one record; an index count leg is not charged, its
/// bound entries alone (ADR-0245 D3).
#[derive(Clone, Copy)]
enum Uncharged {
    Point,
    StubFetch,
    IndexCount,
}

impl LegCharge<'_> {
    /// The fuel a record is handed (ADR-0245 D7.3): the cap at a leg's start
    /// and to an uncharged judge; else the less of the cap and what the
    /// leg's work has left, at the scale.
    fn hand_off(&self) -> u64 {
        match self {
            LegCharge::Uncharged(
                Uncharged::Point | Uncharged::StubFetch | Uncharged::IndexCount,
            ) => QL_PREDICATE_FUEL,
            // The plant: D7.3's third row removed, so a leg at its start is
            // handed what it has left, as any other.
            LegCharge::Leg(_, LegStart::At) if !cfg!(inf_canary_ql_unpaid_at_start) => {
                QL_PREDICATE_FUEL
            }
            LegCharge::Leg(work, LegStart::At | LegStart::Past) => {
                // A clamp (ADR-0165 D1): the cap governs a product past it.
                let left = work.left().saturating_mul(QL_RESIDUAL_STEPS_PER_WORK.get());
                QL_PREDICATE_FUEL.min(left)
            }
        }
    }

    /// Debits a record's steps, its fuel and its meter charges, as units
    /// (ADR-0245 D7.1); the meter's part is counted after the record ran.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: fuel is at most its hand-off, the cap, and the meter's part at most \
                  the command's meter, 2^22: far under u64"
    )]
    fn debit(self, fuel: u64, meter: u64) {
        let LegCharge::Leg(work, _) = self else { return };
        // The plant: the residual's units never reach the leg's work.
        if cfg!(inf_canary_ql_residual_uncharged) {
            return;
        }
        work.debit(residual_units(fuel + meter), residual_units(meter));
    }
}

/// Runs one leg on `view`'s tree into `sink`. `meter` is the command's,
/// one a leg. On `Ok` the sink was closed, and its answer is returned; on
/// an error it is dropped unclosed. Either way the leg's work counter comes
/// back with its units, its program's reading, its entries and its residual's.
///
/// # Errors
/// [`LegError`]: the statement's typed error, or `Found` for the gate.
pub fn run_leg<S: LegSink>(
    view: &mut IndexView<'_>,
    request: &LegRequest<'_>,
    meter: &mut LegMeter,
    sink: S,
) -> Spent<S::Closed> {
    let meter = meter.entries();
    let resume = request.resume.map(|r| {
        let position = PagePosition { key: r.key.to_vec(), entry_ref: view.entry_ref_of(r.pk) };
        (position, r.seek)
    });
    let resume_at = resume.as_ref().map(|(position, seek)| (position, *seek));
    let reading = reading_of(request.residual);
    let (lo, hi, key_type) = (request.lo, request.hi, view.key_type());
    let mut pager = match RangePager::new(lo, hi, resume_at, key_type, QL_SCAN_QUOTA, reading) {
        Ok(pager) => pager,
        Err(PageError::BadResumeKey) => {
            let work = LegWork::new(u64::from(QL_SCAN_QUOTA.get()), reading);
            return Spent { outcome: Err(LegError::BadResumeKey), work };
        }
    };
    let within = request
        .resume
        .filter(|r| r.seek == Seek::Within)
        .zip(resume.as_ref())
        .map(|(r, (position, _))| (position.entry_ref, r.key, r.pk));
    let mut leg = Leg::new(sink);
    let end = rows(view, request, meter, (&mut pager, &mut leg), within);
    let work = pager.work().clone();
    // ADR-0245 I1, a rows leg's first record at its start; the cap's plant
    // pays that record past the quota and the reading.
    debug_assert!(
        cfg!(inf_canary_ql_fuel_cap_built) || within_work(&work, true),
        "a rows leg past its work"
    );
    Spent { outcome: end.map(|end| leg.ended(end)), work }
}

/// A rows leg's walk over its pager: each entry's members judged, each
/// charged to the pager's counter, each match handed to the sink, until the
/// range's end, the quota, the leg's chunk or `LIMIT`, or a member the leg
/// cannot pay. `within`: the resume entry and the pk its members are passed
/// to.
fn rows<S: LegSink>(
    view: &mut IndexView<'_>,
    request: &LegRequest<'_>,
    meter: &mut EntryMeter,
    (pager, leg): (&mut RangePager, &mut Leg<S>),
    within: Option<(PkRef, &[u8], &[u8])>,
) -> Result<PageEnd, LegError> {
    loop {
        let peeked = match pager.peek(view.tree()) {
            Ok(peeked) => peeked,
            Err(end) => return Ok(PageEnd::from(end)),
        };
        let (key, work) = pager.shown_with_work(&peeked);
        let members = match view.resolve(key, peeked.entry_ref(), meter)? {
            Resolved::Members(members) => members,
            Resolved::Empty | Resolved::Over(_) => return Err(LegError::Found),
        };
        for member in members.iter() {
            let resumed =
                within.filter(|(entry_ref, at, _)| *entry_ref == peeked.entry_ref() && *at == key);
            let resumed_pk = resumed.map(|(_, _, pk)| pk);
            // A rows leg is at its start until it consumes a record.
            let start = if leg.consumed { LegStart::Past } else { LegStart::At };
            let charge = LegCharge::Leg(&mut *work, start);
            match judge(&member, resumed_pk, request.residual, meter, charge)? {
                Record::Before => continue,
                Record::Expired | Record::Rejected => leg.pass(key, member.key()),
                Record::Matched => {
                    if let Some(end) = leg.buffer(view, &member, key)? {
                        return Ok(end);
                    }
                }
                // Not consumed: `F` stays at the last record consumed, so the
                // next page resumes `Within` its entry and judges this member
                // whole, first (ADR-0245 D3, D7.3).
                Record::Unpaid => return Ok(PageEnd::Budget),
            }
            if let Some(end) = leg.full(request) {
                return Ok(end);
            }
        }
        pager.consume(peeked);
    }
}

/// ADR-0245 I1: a charged leg spends at most its counter's limit, or the
/// quota and its program's reading if it paid a record at its start, which is
/// judged under the whole cap whatever the reading left; but for one record's
/// late units, its meter part (D7.6, A1.3).
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: a leg's limit is a u32 quota, or its reading and a group's work, a reading \
              under the quota (const-asserted in `limits`), and a debit's late part at most the \
              command's meter, 2^22: far under u64"
)]
fn within_work(work: &LegWork, paid_at_start: bool) -> bool {
    let whole = u64::from(QL_SCAN_QUOTA.get()) + work.reading();
    let bound = if paid_at_start { work.limit().max(whole) } else { work.limit() };
    work.spent() <= bound + work.late()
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
    // Its bound counts entries, exact by its reader's check, so its reading is
    // not charged (ADR-0245 A1.2).
    let (lo, hi, uncharged) = (request.lo, request.hi, LegWork::READING_UNCHARGED);
    let pager = RangePager::new(lo, hi, resume_at, view.key_type(), request.bound, uncharged);
    let mut pager = pager.map_err(|PageError::BadResumeKey| LegError::BadResumeKey)?;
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
            let uncharged = LegCharge::Uncharged(Uncharged::IndexCount);
            let matched = match judge(&member, None, request.residual, meter, uncharged)? {
                // A count leg resumes `After` an entry, so no member is before.
                Record::Before => continue,
                Record::Expired | Record::Rejected => false,
                Record::Matched => true,
                Record::Unpaid => return Err(unpaid_uncharged()),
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
/// residual, a match, or unpaid. The one place a leg's residual runs
/// (ADR-0245 D7.2): it hands the record its fuel by `charge` and debits the
/// record's steps there, on a verdict and on an error alike, so no caller
/// sees a record's units and none can drop them.
fn judge(
    member: &IndexMember<'_>,
    resumed_pk: Option<&[u8]>,
    residual: Option<&PredicateVm>,
    meter: &mut EntryMeter,
    charge: LegCharge<'_>,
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
    let handed = charge.hand_off();
    let before = meter.left();
    let outcome = residual.eval(member.root(), handed, meter);
    let metered = metered(before, meter.left());
    let error = match outcome {
        Ok(outcome) => {
            charge.debit(outcome.fuel_used, metered);
            return Ok(if outcome.verdict { Record::Matched } else { Record::Rejected });
        }
        Err(error) => error,
    };
    // An error carries no fuel used: its charge is the fuel it was handed
    // and the meter's difference (ADR-0245 D7.1). The plant: the hand-off
    // alone, so an unpaid record's meter part goes uncharged.
    let metered = if cfg!(inf_canary_ql_unpaid_meter_uncharged) { 0 } else { metered };
    charge.debit(handed, metered);
    match error {
        // A hand-off below the cap spent is the leg's own budget.
        PredicateEvalError::FuelExhausted if handed < QL_PREDICATE_FUEL => {
            // The plant: an unpaid record consumed as rejected, so a match
            // the next leg would find is lost.
            Ok(if cfg!(inf_canary_ql_unpaid_consumed) { Record::Rejected } else { Record::Unpaid })
        }
        PredicateEvalError::FuelExhausted | PredicateEvalError::TooManyEntries => {
            Err(LegError::Predicate(error))
        }
    }
}

/// The charges an evaluation made to the meter: what it had left before
/// less what it has after.
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: an evaluation only charges the meter, so it has at most as much left after"
)]
fn metered(before: u64, after: u64) -> u64 {
    debug_assert!(after <= before, "the meter's left grew under an evaluation");
    before - after
}

/// An uncharged judge's `Unpaid`: never answered, since it is handed the
/// cap, whose spending is the statement's error.
fn unpaid_uncharged() -> LegError {
    debug_assert!(false, "an uncharged judge is handed the whole cap");
    LegError::Predicate(PredicateEvalError::FuelExhausted)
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
    let uncharged = LegCharge::Uncharged(Uncharged::Point);
    Ok(match judge(&view.member(), None, residual, meter, uncharged)? {
        // `Before` needs a resume, which a point has none of.
        Record::Before | Record::Expired => PointFate::Absent,
        Record::Rejected => PointFate::Rejected,
        Record::Matched => PointFate::Matched(view),
        Record::Unpaid => return Err(unpaid_uncharged()),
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
    match judge(&member, None, residual, meter, LegCharge::Uncharged(Uncharged::StubFetch))? {
        // `Before` needs a resume, which a fetch has none of.
        Record::Before | Record::Expired => return Ok(Some(sink.close(PageEnd::Exhausted, None))),
        Record::Rejected => return Ok(Some(sink.close(PageEnd::Exhausted, at))),
        Record::Matched => {}
        Record::Unpaid => return Err(unpaid_uncharged()),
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

/// A scan documents leg in flight: its sink, the matches it holds, the
/// first error its judge met, which ends the walk, and whether it paid a
/// record at its start.
struct ScanLeg<'r, 'm, S: ScanSink> {
    sink: S,
    request: &'r ScanRequest<'r>,
    meter: &'m mut EntryMeter,
    held: u32,
    error: Option<LegError>,
    started: bool,
}

impl<'a, S: ScanSink> ScanVisitor<'a> for ScanLeg<'_, '_, S> {
    fn record(&mut self, record: ScanRecord<'a>, work: &mut LegWork, start: LegStart) -> ScanStep {
        let ScanRecord::Document(doc) = record else { return ScanStep::Consumed };
        self.started |= start == LegStart::At;
        let charge = LegCharge::Leg(work, start);
        match judge(&doc.member(), None, self.request.residual, self.meter, charge) {
            Err(error) => self.failed(error),
            // A walk hands live records alone: `Before` and `Expired` need a
            // resume or a deadline it never hands.
            Ok(Record::Before | Record::Expired | Record::Rejected) => ScanStep::Consumed,
            Ok(Record::Matched) => self.buffer(&doc),
            // Not consumed: the walk stops before its slot, and the next leg,
            // at its start there, judges it whole (ADR-0245 D7.3).
            Ok(Record::Unpaid) => ScanStep::Before,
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
/// (ADR-0245 D5; ADR-0237 A2.2): its matches at `(b"", pk)`, then its end
/// and the position its walk stopped at, issued by the live table; with
/// its work counter, the units it spent, on its answer and its error alike.
///
/// # Errors
/// [`LegError`]: the residual's, the store's, or `Unfit`.
pub fn run_scan_leg<'a, S: ScanSink>(
    view: &mut ScanView<'a>,
    from: Option<ScanPos<'a>>,
    request: &ScanRequest<'_>,
    meter: &mut LegMeter,
    sink: S,
) -> Spent<S::Closed> {
    let reading = reading_of(request.residual);
    let budget = ScanBudget { work: request.work, reading, soft: QL_SCAN_SOFT };
    let meter = meter.entries();
    let mut leg = ScanLeg { sink, request, meter, held: 0, error: None, started: false };
    let (stop, work) = view.walk(from, budget, &mut leg);
    debug_assert!(scan_within_work(&work, leg.started), "a scan leg past its work");
    if let Some(error) = leg.error {
        return Spent { outcome: Err(error), work };
    }
    // A leg holds at most its items, the reader's bound (ADR-0237 A2.4); the
    // item plant breaks it on purpose, so the leg's oracle must be what sees it.
    debug_assert!(
        cfg!(inf_canary_scan_quota_to_group_end) || leg.held <= request.items.get(),
        "a scan leg past its items"
    );
    debug_assert!(stop_moved(from, stop), "a scan leg stopped where it started");
    let outcome = Ok(match stop {
        ScanStop::Exhausted => leg.sink.close(ScanLegEnd::Exhausted, None),
        ScanStop::At(next) => leg.sink.close(ScanLegEnd::Budget, Some(next)),
    });
    Spent { outcome, work }
}

/// ADR-0245 I1 at a scan leg's end. Two plants break it on purpose, so the
/// leg's test must be what sees them: the cap read as its old value pays a
/// record at its start past the quota and the reading, and the start flag at
/// a boundary pays one past what the leg was sent.
fn scan_within_work(work: &LegWork, started: bool) -> bool {
    cfg!(inf_canary_ql_fuel_cap_built)
        || cfg!(inf_canary_scan_start_flag_at_boundary)
        || within_work(work, started)
}

/// Whether a walk moved its leg's position (ADR-0237 A2.2; ADR-0245 D7.4):
/// with a [`ScanWork`] a leg loads its group and examines a record before it
/// can stop, a leg at its start pays its record whole, and one past it that
/// stops before a record it cannot pay stops at another slot than it was
/// sent, so it never stops where it started. The plant that hands a leg at
/// its start what it has left breaks it on purpose, for the leg's test to
/// see.
fn stop_moved(from: Option<ScanPos<'_>>, stop: ScanStop<'_>) -> bool {
    if cfg!(inf_canary_ql_unpaid_at_start) {
        return true;
    }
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
    started: bool,
}

impl<'a> ScanVisitor<'a> for ScanCountLeg<'_, '_> {
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: each record examined costs a unit of the leg's `u32` work"
    )]
    fn record(&mut self, record: ScanRecord<'a>, work: &mut LegWork, start: LegStart) -> ScanStep {
        // The plant: a record counted before its verdict, so an unpaid one is
        // counted by its leg and again by the next.
        let early = cfg!(inf_canary_ql_unpaid_counted);
        if early {
            self.examined += 1;
        }
        let consumed = u32::from(!early);
        let ScanRecord::Document(doc) = record else {
            self.examined += consumed;
            return ScanStep::Consumed;
        };
        self.started |= start == LegStart::At;
        let charge = LegCharge::Leg(work, start);
        // A record is examined once consumed (ADR-0245 D7.4): an unpaid one
        // is the next leg's, so a drain's `ScannedCount` counts it once.
        match judge(&doc.member(), None, self.residual, self.meter, charge) {
            Err(error) => {
                self.error = Some(error);
                ScanStep::Before
            }
            Ok(Record::Matched) => {
                self.matched += 1;
                self.examined += consumed;
                ScanStep::Consumed
            }
            Ok(Record::Before | Record::Expired | Record::Rejected) => {
                self.examined += consumed;
                ScanStep::Consumed
            }
            Ok(Record::Unpaid) => ScanStep::Before,
        }
    }

    /// A count leg is bounded by work alone, its reading and its residual's
    /// units among it, which the walk's own soft mark reads (ADR-0245 D5).
    fn soft_reached(&self, _: SoftMark) -> bool {
        false
    }
}

/// Runs one `.SCAN` `COUNT(*)` leg on `view`'s table from `from` under
/// `work`: it buffers nothing and is bounded by work alone, its program's
/// reading and its residual's units among it; with its work counter, the
/// units it spent, on its answer and its error alike.
///
/// # Errors
/// The residual's [`LegError::Predicate`].
pub fn run_scan_count_leg<'a>(
    view: &mut ScanView<'a>,
    from: Option<ScanPos<'a>>,
    residual: Option<&PredicateVm>,
    work: ScanWork,
    meter: &mut LegMeter,
) -> Spent<ScanCount<'a>> {
    let budget = ScanBudget { work, reading: reading_of(residual), soft: QL_SCAN_SOFT };
    let meter = meter.entries();
    let mut leg =
        ScanCountLeg { residual, meter, matched: 0, examined: 0, error: None, started: false };
    let (stop, spent) = view.walk(from, budget, &mut leg);
    debug_assert!(scan_within_work(&spent, leg.started), "a count leg past its work");
    if let Some(error) = leg.error {
        return Spent { outcome: Err(error), work: spent };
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
    let outcome = Ok(ScanCount { matched: leg.matched, examined: leg.examined, next });
    Spent { outcome, work: spent }
}
