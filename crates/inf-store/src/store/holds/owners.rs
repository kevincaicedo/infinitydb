//! A producer cell's owner records in their stale order, and the cell's
//! stall clock (ADR-0229 D9, *Streams per producer cell*): one record a
//! stream, S of them on the cell's census, built whole before the cell
//! serves. A read stream's record is threaded on one intrusive order, the
//! stalest at its head; the count clause of an open's capacity test reads
//! that head alone, so no scan, timer or sweep finds a stalled stream.
//!
//! The order is kept by one rule: a read stream's record joins at the tail
//! in the step that opens it and moves to the tail, stamped, in each step
//! that serves its `Next`; a `Next` read and not yet served marks it
//! `Asked` and takes it off the order until that serve; it leaves in the
//! step that ends its stream. Stamps read the stall clock, never the
//! cell's clock, and the clock only grows, so stamps never fall along the
//! order and its head holds the least.

use std::rc::Rc;

use inf_foundation::bounded::{
    CapCensus, CapError, CappedSlab, Lookup, LookupMut, SlabReserved, SlotId, Taken, WrapWithProof,
};
use inf_foundation::time::Nanos;

use super::{EntryId, HoldList, build_slab};
use crate::limits::reply_stream_owners_cap;

const NANOS_PER_MS: u64 = 1_000_000;

/// What a producer cell's streams meet, passed at assembly from the
/// server's `limits` (ADR-0229 D9), which own their values: the store
/// keeps no second copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamLimits {
    /// S: the producer's stream slots, and so its owner records.
    pub streams_max: u32,
    /// A read stream whose consumer has owed a `Next` this long, on the
    /// stall clock, is stalled.
    pub stalled_ms: u64,
    /// The most one pass adds to the stall clock.
    pub pause_ms: u64,
}

/// What a stream's reply is, at its open: a read joins the stale order; an
/// own result (bytes its op owns) never does, and is never a cap's victim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    Read,
    /// A write row's snapshot read: a read stream on the stale order like
    /// any other, so once stalled the count clause may end it (a writer
    /// never waits on a reader). Its one hold is from the reserve outside
    /// L, so the reference clause neither refuses it nor counts it as room
    /// (ADR-0229 D9).
    Snapshot,
    OwnResult,
}

/// How a pass's FABRIC-IN ended (ADR-0229 D9's budget rule).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FabricIn {
    /// It read every frame it was sent: a `Next` sent before the pass is
    /// `Asked` before any capacity test of the pass.
    Drained,
    /// It stopped at its frame budget: a `Next` may still be in the ring,
    /// so the pass takes no stalled stream.
    Budgeted,
}

/// The cell's stall clock (ADR-0229 D9): the time the cell ran, in the
/// injected clock's unit. Each pass adds its gap since the previous pass,
/// at most `pause_ms`, so a pause of the whole process ends no stream
/// whose consumer could not ask, and a pass's gap is never floored before
/// it is added: ten thousand 50 µs passes are 500 ms.
#[derive(Clone, Copy, Debug)]
pub struct StallClock {
    last: Option<Nanos>,
    stall_ns: u64,
    pause_ns: u64,
    /// The latest pass's FABRIC-IN: only a drained pass takes a stalled
    /// stream.
    fabric_in: FabricIn,
}

impl StallClock {
    /// A clock that has read no pass, at zero.
    #[must_use]
    pub fn new(pause_ms: u64) -> StallClock {
        StallClock {
            last: None,
            stall_ns: 0,
            pause_ns: pause_ms.saturating_mul(NANOS_PER_MS),
            fabric_in: FabricIn::Budgeted,
        }
    }

    /// A pass's one reading of the cell's clock, `now`, and how its
    /// FABRIC-IN ended: one subtract, one `min`, one add.
    pub fn pass(&mut self, now: Nanos, fabric_in: FabricIn) {
        if let Some(last) = self.last {
            debug_assert!(now >= last, "the cell's clock never runs back");
            let gap = now.0.saturating_sub(last.0);
            // The plant: each pass's gap floored to whole milliseconds.
            let gap = if cfg!(inf_canary_reply_stream_pass_gap_floored) {
                gap / NANOS_PER_MS * NANOS_PER_MS
            } else {
                gap
            };
            self.stall_ns = self.stall_ns.saturating_add(gap.min(self.pause_ns));
        }
        self.last = Some(now);
        self.fabric_in = fabric_in;
    }

    /// The stall clock in milliseconds, by floor: what stamps and the
    /// stalled test read.
    #[must_use]
    pub fn stall_ms(&self) -> u64 {
        // The plant: stamps read the cell's clock, so a pause counts whole.
        if cfg!(inf_canary_reply_stream_pause_takes_stalled) {
            return self.last.map_or(0, |now| now.0 / NANOS_PER_MS);
        }
        self.stall_ns / NANOS_PER_MS
    }
}

/// A stream's owner record, its handle in the producer cell's hold table:
/// the one thing its producer slot keeps. Not `Copy`: a record ends once.
#[derive(Debug, PartialEq, Eq)]
pub struct StreamOwner(OwnerId);

impl StreamOwner {
    /// The record's handle, for a comparison that ends nothing.
    #[must_use]
    pub fn same(&self, other: &StreamOwner) -> bool {
        self.0 == other.0
    }

    /// The record's slot, below S: one producer slot a record, so the
    /// producer's slot table is indexed by it.
    #[must_use]
    pub fn index(&self) -> u32 {
        self.0.index()
    }

    pub(super) fn id(&self) -> OwnerId {
        self.0
    }
}

/// What a writer's or a cap's step left on a stream's record, read at the
/// stream's own next step (ADR-0229 D9 rule 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OwnerMark {
    None,
    /// The reference clause took its holds: it ends in the capture's
    /// Prepared.
    Revoked,
    /// Its own bytes were revoked (a writer's cap rule, a flush, a drop):
    /// their entry is free and the stream answers `Released`.
    OwnLost,
}

/// What the count clause of an open's capacity test decides (ADR-0229
/// D9). It decides alone and acts nothing: the open acts only once every
/// clause has decided, so a refused open ends no stream.
#[derive(Debug, PartialEq, Eq)]
pub enum CountClause {
    /// A record is free.
    Free,
    /// Every record is in use and the order's head is stalled: the open
    /// ends it, then takes its slot and record.
    Victim(StreamOwner),
    /// Every record is in use and no read stream is stalled, or the pass's
    /// FABRIC-IN spent its frame budget: the open is refused before any
    /// effect.
    Refused,
}

pub(super) type OwnerId = SlotId<u32>;

/// Owner records: a slot is taken back only at its stream's end, in the
/// step that frees its producer slot, which keeps the one handle: a
/// generation wraps with no holder of an old handle (`WrapWithProof`).
type Owners = CappedSlab<OwnerRecord, u32, WrapWithProof>;

/// One owner record's slot bytes, for the idle bill.
pub(super) const OWNER_SLOT_BYTES: usize = Owners::SLOT_BYTES;

#[derive(Debug)]
struct OwnerRecord {
    /// A read stream joins the stale order; an own result never does.
    read: bool,
    /// Its `Next` was read and is not yet served: off the order.
    asked: bool,
    /// The stall clock at its open or its latest served `Next`.
    stamp_ms: u64,
    /// Its hold list (ADR-0229 D9): every hold the stream has, returned at
    /// its end.
    holds: HoldList,
    /// One of its holds is from the reserve outside L (a write row's
    /// snapshot, one a stream): no reference, and no room for a capture.
    reserve: bool,
    /// Its own-bytes entry: no hold and no reference, freed at its end.
    own: Option<EntryId>,
    mark: OwnerMark,
    prev: Option<OwnerId>,
    next: Option<OwnerId>,
}

fn record(records: &Owners, at: OwnerId) -> &OwnerRecord {
    let found = match records.get(at) {
        Lookup::Live(it) => Some(it),
        Lookup::Stale | Lookup::Vacant => None,
    };
    found.expect("an order link or a stream names a live owner record")
}

fn record_mut(records: &mut Owners, at: OwnerId) -> &mut OwnerRecord {
    let found = match records.get_mut(at) {
        LookupMut::Live(it) => Some(it),
        LookupMut::Stale | LookupMut::Vacant => None,
    };
    found.expect("an order link or a stream names a live owner record")
}

/// A producer cell's owner records and their stale order, with the cell's
/// stall clock (ADR-0229 D9).
pub struct StaleOrder {
    records: Owners,
    head: Option<OwnerId>,
    tail: Option<OwnerId>,
    /// Read streams on the order: not `Asked`, not ended.
    ordered: u32,
    /// Read streams holding a record, and those of them `Asked`: the order
    /// lists each of the rest once (I17).
    reads: u32,
    asked: u32,
    clock: StallClock,
    stalled_ms: u64,
}

impl core::fmt::Debug for StaleOrder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StaleOrder")
            .field("records", &self.records.len())
            .field("ordered", &self.ordered)
            .field("stall_ms", &self.clock.stall_ms())
            .finish_non_exhaustive()
    }
}

impl StaleOrder {
    /// S owner records on `census`, built whole by steps before the cell
    /// serves, and a stall clock at zero.
    ///
    /// # Errors
    /// `CapError::Layout` for an S of zero or past `REPLY_STREAM_OWNERS`'s
    /// ceiling, `Alloc` for a refused step; what was built retires by
    /// steps first.
    pub fn new(limits: StreamLimits, census: &Rc<CapCensus>) -> Result<StaleOrder, CapError> {
        let cap = reply_stream_owners_cap(limits.streams_max)?;
        Ok(StaleOrder {
            records: build_slab(cap, census)?,
            head: None,
            tail: None,
            ordered: 0,
            reads: 0,
            asked: 0,
            clock: StallClock::new(limits.pause_ms),
            stalled_ms: limits.stalled_ms,
        })
    }

    /// A pass's reading of the cell's clock (see [`StallClock::pass`]).
    pub fn pass(&mut self, now: Nanos, fabric_in: FabricIn) {
        self.clock.pass(now, fabric_in);
    }

    /// The stall clock, in milliseconds.
    #[must_use]
    pub fn stall_ms(&self) -> u64 {
        self.clock.stall_ms()
    }

    /// Records in use, and S.
    #[must_use]
    pub fn records(&self) -> (u32, u32) {
        (self.records.len(), self.records.capacity_now())
    }

    /// The count clause: a free record, else the order's head if it is
    /// stalled, else a refusal. One record is read and compared once: the
    /// head that is not stalled means no read stream is.
    #[must_use]
    pub fn count_clause(&self) -> CountClause {
        if self.records.len() < self.records.capacity_now() {
            return CountClause::Free;
        }
        if self.clock.fabric_in == FabricIn::Budgeted {
            return CountClause::Refused;
        }
        // The plant: the release reads the order's tail.
        let end =
            if cfg!(inf_canary_reply_stream_victim_not_stalest) { self.tail } else { self.head };
        match end {
            Some(at) if self.stalled(record(&self.records, at)) => {
                CountClause::Victim(StreamOwner(at))
            }
            Some(_) | None => CountClause::Refused,
        }
    }

    /// Stalled: on the order (so not `Asked`), and its consumer has owed
    /// its `Next` for the threshold on the stall clock.
    fn stalled(&self, it: &OwnerRecord) -> bool {
        debug_assert!(it.read && !it.asked, "only a read stream on the order is tested");
        // The plant: the threshold's compare removed.
        if cfg!(inf_canary_reply_stream_victim_fresh) {
            return true;
        }
        self.clock.stall_ms().saturating_sub(it.stamp_ms) >= self.stalled_ms
    }

    /// Takes a free record for an open the capacity test admitted: a read
    /// stream joins the order's tail, stamped now; an own result never
    /// joins. `None` when no record is free, which the count clause
    /// answered `Free` for: the caller's defect, never the client's.
    pub fn open(&mut self, kind: StreamKind) -> Option<StreamOwner> {
        let read = match kind {
            StreamKind::Read => true,
            // The plant: a snapshot kept off the order, so no cap ends it.
            StreamKind::Snapshot => !cfg!(inf_canary_reply_stream_snapshot_off_order),
            StreamKind::OwnResult => false,
        };
        let fresh = OwnerRecord {
            read,
            asked: false,
            stamp_ms: self.clock.stall_ms(),
            holds: HoldList::default(),
            reserve: false,
            own: None,
            mark: OwnerMark::None,
            prev: None,
            next: None,
        };
        let at = match self.records.reserve() {
            SlabReserved::Slot(slot) => slot.publish(fresh),
            SlabReserved::Full | SlabReserved::Exhausted => return None,
        };
        if read {
            self.reads += 1;
            // The plant: an opened stream joins at the head.
            if cfg!(inf_canary_reply_stream_open_joins_head) {
                self.link_after(None, at);
            } else {
                self.link_after(self.tail, at);
            }
        }
        Some(StreamOwner(at))
    }

    /// A served `Next`: the stream moves to the tail, stamped now, its
    /// `Asked` mark cleared. The one function that relinks and stamps, so
    /// a stream's place and its stamp never part.
    pub fn served(&mut self, owner: &StreamOwner) {
        let at = owner.0;
        let it = record(&self.records, at);
        debug_assert!(it.read, "a served `Next` is a read stream's");
        // The plant: the relink and the stamp at a served `Next` removed.
        if cfg!(inf_canary_reply_stream_served_keeps_place) && !it.asked {
            return;
        }
        if it.asked {
            self.asked -= 1;
        } else {
            self.unlink(at);
        }
        let now = self.clock.stall_ms();
        let it = record_mut(&mut self.records, at);
        it.asked = false;
        it.stamp_ms = now;
        self.link_after(self.tail, at);
    }

    /// A `Next` read and not yet served: the stream leaves the order and
    /// is never stalled until its serve. A diagnosed `Next` marks nothing.
    pub fn asked(&mut self, owner: &StreamOwner) {
        let at = owner.0;
        let it = record(&self.records, at);
        debug_assert!(it.read, "a `Next` is a read stream's");
        // The plant: the mark removed, so a stream whose serve waits ages.
        if it.asked || cfg!(inf_canary_reply_stream_pending_next_stalled) {
            return;
        }
        self.unlink(at);
        record_mut(&mut self.records, at).asked = true;
        self.asked += 1;
    }

    /// The stream ends, whichever end it is: its record leaves the order
    /// and is free, in the step that ends it.
    pub fn end(&mut self, owner: StreamOwner) {
        let at = owner.0;
        let it = record(&self.records, at);
        // The plant: the unlink at an end removed.
        if it.read && !it.asked && !cfg!(inf_canary_reply_stream_victim_stays_on_order) {
            self.unlink(at);
        }
        let it = record(&self.records, at);
        if it.read {
            self.reads -= 1;
            self.asked -= u32::from(it.asked);
        }
        debug_assert_eq!(it.holds, HoldList::default(), "an ended stream returned its holds");
        debug_assert!(it.own.is_none(), "an ended stream's own bytes are freed");
        debug_assert!(it.prev.is_none(), "an ended stream leaves the stale order");
        debug_assert!(it.next.is_none(), "an ended stream leaves the stale order");
        debug_assert!(self.head != Some(at), "an ended stream leaves the stale order");
        debug_assert!(self.tail != Some(at), "an ended stream leaves the stale order");
        debug_assert_eq!(
            self.ordered + self.asked,
            self.reads,
            "an ended stream leaves the stale order: it lists each read stream once"
        );
        let taken = self.records.take(at);
        debug_assert!(matches!(taken, Taken::Value(_)), "a stream's record ends once");
    }

    /// The stream's hold list.
    pub(super) fn hold_list(&self, owner: &StreamOwner) -> HoldList {
        record(&self.records, owner.0).holds
    }

    /// Sets the stream's hold list, in the step that changed it.
    pub(super) fn set_hold_list(&mut self, owner: &StreamOwner, holds: HoldList) {
        record_mut(&mut self.records, owner.0).holds = holds;
    }

    /// The order's head, the stalest read stream not `Asked`.
    pub(super) fn head(&self) -> Option<OwnerId> {
        self.head
    }

    /// The record after `at` on the order.
    pub(super) fn next(&self, at: OwnerId) -> Option<OwnerId> {
        record(&self.records, at).next
    }

    /// Whether the record at `at`, on the order, is stalled in a pass whose
    /// FABRIC-IN drained: the reference clause's walk of the stalled
    /// prefix. `threshold` false is the plant that removes the compare.
    pub(super) fn stalled_at(&self, at: OwnerId, threshold: bool) -> bool {
        if self.clock.fabric_in == FabricIn::Budgeted {
            return false;
        }
        let it = record(&self.records, at);
        !threshold || self.stalled(it)
    }

    /// Whether a version or own-bytes entry stamped at `stamp_ms` and held
    /// by `asked` streams whose `Next` waits is stalled: no `Asked` holder,
    /// the stamp the threshold old on the stall clock, in a drained pass.
    /// `asked_read` false is the plant that reads the count nowhere.
    pub(super) fn entry_stalled(&self, stamp_ms: u64, asked: u16, asked_read: bool) -> bool {
        if self.clock.fabric_in == FabricIn::Budgeted || (asked_read && asked > 0) {
            return false;
        }
        self.clock.stall_ms().saturating_sub(stamp_ms) >= self.stalled_ms
    }

    /// The references the stream holds: its holds less a reserve one.
    pub(super) fn references_at(&self, at: OwnerId) -> u32 {
        let it = record(&self.records, at);
        it.holds.count - u32::from(it.reserve)
    }

    /// Whether the stream's `Next` was read and not yet served.
    pub(super) fn is_asked(&self, owner: &StreamOwner) -> bool {
        record(&self.records, owner.0).asked
    }

    /// Whether the stream is a read, on the order unless `Asked`.
    pub(super) fn is_read(&self, owner: &StreamOwner) -> bool {
        record(&self.records, owner.0).read
    }

    pub(super) fn mark(&self, owner: &StreamOwner) -> OwnerMark {
        record(&self.records, owner.0).mark
    }

    pub(super) fn set_mark(&mut self, at: OwnerId, mark: OwnerMark) {
        record_mut(&mut self.records, at).mark = mark;
    }

    pub(super) fn own(&self, at: OwnerId) -> Option<EntryId> {
        record(&self.records, at).own
    }

    pub(super) fn set_own(&mut self, at: OwnerId, own: Option<EntryId>) {
        record_mut(&mut self.records, at).own = own;
    }

    pub(super) fn reserve(&self, at: OwnerId) -> bool {
        record(&self.records, at).reserve
    }

    pub(super) fn set_reserve(&mut self, at: OwnerId) {
        let it = record_mut(&mut self.records, at);
        debug_assert!(!it.reserve, "one reserve hold a stream");
        it.reserve = true;
    }

    /// The hold list of the record at `at`.
    pub(super) fn hold_list_at(&self, at: OwnerId) -> HoldList {
        record(&self.records, at).holds
    }

    /// Takes the record's slot back from a stream a cap ended in another
    /// stream's Prepared: the producer's slot keeps a handle no later step
    /// uses (ADR-0229 D9, a cap's end).
    pub(super) fn handle(at: OwnerId) -> StreamOwner {
        StreamOwner(at)
    }

    /// Moves the stall clock to `ms` in one drained pass: a test's clock.
    #[cfg(test)]
    pub(super) fn run_to_ms(&mut self, ms: u64) {
        let now = self.clock.stall_ms();
        debug_assert!(ms >= now, "a test's stall clock never runs back");
        self.clock.stall_ns += (ms - now) * NANOS_PER_MS;
        self.clock.fabric_in = FabricIn::Drained;
    }

    /// Threads `at` after `after` (`None`: at the head).
    fn link_after(&mut self, after: Option<OwnerId>, at: OwnerId) {
        let next = match after {
            None => self.head,
            Some(after) => record(&self.records, after).next,
        };
        {
            let it = record_mut(&mut self.records, at);
            debug_assert!(it.prev.is_none(), "a record is linked once");
            debug_assert!(it.next.is_none(), "a record is linked once");
            it.prev = after;
            it.next = next;
        }
        match after {
            None => self.head = Some(at),
            Some(after) => record_mut(&mut self.records, after).next = Some(at),
        }
        match next {
            None => self.tail = Some(at),
            Some(next) => record_mut(&mut self.records, next).prev = Some(at),
        }
        self.ordered += 1;
    }

    fn unlink(&mut self, at: OwnerId) {
        let (prev, next) = {
            let it = record_mut(&mut self.records, at);
            (it.prev.take(), it.next.take())
        };
        match prev {
            None => self.head = next,
            Some(prev) => record_mut(&mut self.records, prev).next = next,
        }
        match next {
            None => self.tail = prev,
            Some(next) => record_mut(&mut self.records, next).prev = prev,
        }
        self.ordered -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inf_foundation::CellId;

    const LIMITS: StreamLimits =
        StreamLimits { streams_max: 3, stalled_ms: 10_000, pause_ms: 1_000 };
    const MS: u64 = NANOS_PER_MS;

    /// Three records, the cell's clock read once at zero.
    fn order() -> StaleOrder {
        let census = CapCensus::new(CellId(0)).0;
        let mut order = StaleOrder::new(LIMITS, &census).expect("three records");
        order.pass(Nanos(0), FabricIn::Drained);
        order
    }

    /// Passes of `step_ns` each, every one drained, until the cell's clock
    /// reads `to_ns`.
    fn run_to(order: &mut StaleOrder, clock_ns: &mut u64, to_ns: u64, step_ns: u64) {
        while *clock_ns < to_ns {
            *clock_ns = (*clock_ns + step_ns).min(to_ns);
            order.pass(Nanos(*clock_ns), FabricIn::Drained);
        }
    }

    fn open(order: &mut StaleOrder) -> StreamOwner {
        order.open(StreamKind::Read).expect("a free record")
    }

    fn victim(order: &StaleOrder, what: &str) -> StreamOwner {
        match order.count_clause() {
            CountClause::Victim(victim) => victim,
            other => panic!("{what}: {other:?}"),
        }
    }

    /// At S records in use the count clause names the read stream longest
    /// without a served `Next`, opened first here, and an open takes its
    /// record once it ends.
    #[test]
    fn the_count_clause_names_the_stalest_stream_at_s() {
        let (mut order, mut clock) = (order(), 0);
        let first = open(&mut order);
        run_to(&mut order, &mut clock, 1_000 * MS, 1_000 * MS);
        let _second = open(&mut order);
        assert_eq!(order.count_clause(), CountClause::Free, "a record is free");
        run_to(&mut order, &mut clock, 2_000 * MS, 1_000 * MS);
        let _third = open(&mut order);
        run_to(&mut order, &mut clock, 11_000 * MS, 1_000 * MS);
        let ended = victim(&order, "the stalest stream is the victim");
        assert!(ended.same(&first), "the stalest stream is the victim");
        order.end(ended);
        assert_eq!(order.records(), (2, 3));
        assert_eq!(order.count_clause(), CountClause::Free, "the victim's record is free");
        let _fourth = open(&mut order);
        let next = victim(&order, "the next stalest");
        assert!(!next.same(&first), "an ended stream is never named again");
    }

    /// A head pulled 9,999 ms ago is live: the open is refused, and 1 ms
    /// later the head is the victim.
    #[test]
    fn a_head_unpulled_for_less_than_the_threshold_refuses_the_open() {
        let (mut order, mut clock) = (order(), 0);
        let first = open(&mut order);
        let (_second, _third) = (open(&mut order), open(&mut order));
        run_to(&mut order, &mut clock, 9_999 * MS, 1_000 * MS);
        assert_eq!(order.stall_ms(), 9_999);
        assert_eq!(
            order.count_clause(),
            CountClause::Refused,
            "a stream pulled 9,999 ms ago is live"
        );
        run_to(&mut order, &mut clock, 10_000 * MS, MS);
        assert!(victim(&order, "stalled at 10,000 ms").same(&first));
    }

    /// A served `Next` moves its stream to the tail, stamped: the stream
    /// opened first but served since is not the victim.
    #[test]
    fn a_served_stream_moves_to_the_tail_with_its_stamp() {
        let (mut order, mut clock) = (order(), 0);
        let first = open(&mut order);
        run_to(&mut order, &mut clock, 1_000 * MS, 1_000 * MS);
        let second = open(&mut order);
        let _third = open(&mut order);
        run_to(&mut order, &mut clock, 5_000 * MS, 1_000 * MS);
        order.served(&first);
        run_to(&mut order, &mut clock, 11_000 * MS, 1_000 * MS);
        let ended = victim(&order, "a served stream moved to the tail");
        assert!(ended.same(&second), "a served stream moved to the tail");
    }

    /// A `Next` read and not served takes its stream off the order however
    /// long its serve: the stream behind it is the victim, and the serve
    /// puts the first back at the tail.
    #[test]
    fn a_stream_whose_next_waits_is_never_stalled() {
        let (mut order, mut clock) = (order(), 0);
        let first = open(&mut order);
        run_to(&mut order, &mut clock, 1_000 * MS, 1_000 * MS);
        let second = open(&mut order);
        let third = open(&mut order);
        order.asked(&first);
        run_to(&mut order, &mut clock, 12_000 * MS, 1_000 * MS);
        let ended = victim(&order, "a stream whose `Next` waits is never stalled");
        assert!(ended.same(&second), "a stream whose `Next` waits is never stalled");
        order.end(ended);
        order.end(third);
        order.served(&first);
        let (_fourth, _fifth) = (open(&mut order), open(&mut order));
        run_to(&mut order, &mut clock, 21_999 * MS, 1_000 * MS);
        assert_eq!(order.count_clause(), CountClause::Refused, "served at 12,000 ms");
        run_to(&mut order, &mut clock, 22_000 * MS, MS);
        assert!(victim(&order, "the served stream stalls again").same(&first));
    }

    /// A whole-process pause of 60,000 ms adds one pass's bound, 1,000 ms:
    /// no consumer could ask, so no stream is stalled.
    #[test]
    fn a_pause_adds_at_most_one_passes_bound() {
        let (mut order, mut clock) = (order(), 0);
        let (_first, _second, _third) = (open(&mut order), open(&mut order), open(&mut order));
        run_to(&mut order, &mut clock, 60_000 * MS, 60_000 * MS);
        assert_eq!(order.stall_ms(), 1_000, "a pause adds one pass's bound");
        assert_eq!(order.count_clause(), CountClause::Refused, "a pause adds one pass's bound");
    }

    /// Ten thousand milliseconds of 50 µs passes are ten thousand
    /// milliseconds on the stall clock: a gap is added in the clock's unit.
    #[test]
    fn short_passes_add_their_whole_gaps() {
        let (mut order, mut clock) = (order(), 0);
        let first = open(&mut order);
        let (_second, _third) = (open(&mut order), open(&mut order));
        run_to(&mut order, &mut clock, 10_000 * MS - 50_000, 50_000);
        assert_eq!(order.count_clause(), CountClause::Refused, "at 9,999.95 ms");
        run_to(&mut order, &mut clock, 10_000 * MS, 50_000);
        let ended = victim(&order, "ten thousand ms of 50 us passes stall the head");
        assert!(ended.same(&first));
    }

    /// An ended stream leaves the order in the step that ends it: the next
    /// release names a live record.
    #[test]
    fn an_ended_stream_leaves_the_stale_order() {
        let (mut order, mut clock) = (order(), 0);
        let (first, second) = (open(&mut order), open(&mut order));
        let _third = open(&mut order);
        run_to(&mut order, &mut clock, 10_000 * MS, 1_000 * MS);
        let ended = victim(&order, "the head is stalled");
        assert!(ended.same(&first));
        order.end(ended);
        let _fourth = open(&mut order);
        assert!(victim(&order, "the next head").same(&second), "the next release is live");
    }

    /// A pass whose FABRIC-IN spent its frame budget takes no stalled
    /// stream: a `Next` still in the ring may be the head's.
    #[test]
    fn a_pass_that_spent_its_frame_budget_takes_no_stalled_stream() {
        let (mut order, mut clock) = (order(), 0);
        let first = open(&mut order);
        let (_second, _third) = (open(&mut order), open(&mut order));
        run_to(&mut order, &mut clock, 10_000 * MS, 1_000 * MS);
        clock += MS;
        order.pass(Nanos(clock), FabricIn::Budgeted);
        assert_eq!(order.count_clause(), CountClause::Refused, "the ring may hold its `Next`");
        clock += MS;
        order.pass(Nanos(clock), FabricIn::Drained);
        assert!(victim(&order, "a drained pass").same(&first));
    }

    /// Own results take records and never join the order: S of them refuse
    /// every open, for ever. The records are the census's row, and an S of
    /// zero is no table.
    #[test]
    fn own_results_are_never_victims_and_the_records_are_on_the_census() {
        let census = CapCensus::new(CellId(0)).0;
        let mut order = StaleOrder::new(LIMITS, &census).expect("three records");
        order.pass(Nanos(0), FabricIn::Drained);
        let owned: Vec<_> =
            (0..3).map(|_| order.open(StreamKind::OwnResult).expect("a free record")).collect();
        assert!(order.open(StreamKind::Read).is_none(), "no fourth record");
        order.pass(Nanos(60_000 * MS), FabricIn::Drained);
        order.pass(Nanos(120_000 * MS), FabricIn::Drained);
        order.pass(Nanos(180_000 * MS), FabricIn::Drained);
        assert_eq!(order.count_clause(), CountClause::Refused, "an own result is no victim");
        let row = census.row("reply-stream-owners").expect("the records' census row");
        assert_eq!((row.entries_max, row.high_water), (3, 3));
        for owner in owned {
            order.end(owner);
        }
        assert_eq!(order.records(), (0, 3));
        let none = StreamLimits { streams_max: 0, ..LIMITS };
        assert!(matches!(StaleOrder::new(none, &census), Err(CapError::Layout)));
    }
}
