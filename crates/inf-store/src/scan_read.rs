//! A `.SCAN` leg's read of one cell's record table (ADR-0245 D5;
//! ADR-0241 D4.1, D7): home groups in reverse-binary order, each home's
//! probe chain walked to its end, under a work budget the walk charges
//! itself and a soft mark that ends a leg at a home-group boundary. Its
//! one output is a [`ScanPos`] issued by the live table, or the table's
//! end, with the leg's one work counter, which the walk hands the leg with
//! each record for its residual's units (ADR-0245 D7.2).
//!
//! A position is honoured only by the table that issued it, and inside a
//! group only at the epoch it was cut under: [`ScanPos`]'s constructors
//! judge it against the live table and answer [`ScanRestart`] otherwise,
//! and the position borrows the view it was judged in, so none outlives
//! its read.

use core::marker::PhantomData;
use core::num::{NonZeroU32, NonZeroU64};

use inf_alloc::{Arena, ArenaAddr};
use inf_foundation::KeyHasher;
use inf_foundation::time::Nanos;

use crate::doc::{DocStore, doc_root_at};
use crate::index::{ChainPos, GROUP_WORK, Index, LegWork};
use crate::limits::{IDX_READ_REAPS_MAX, INDEX_GROUP_SLOTS};
use crate::store::{next_rev_cursor, record_at};
use crate::{IndexMember, PointView};

/// Why the position a cursor named is not this table's (ADR-0141 A1.2):
/// the statement's cursor is void (ADR-0141 D6); nothing was read. One
/// variant a cause, so a leg's counter matches each with no wildcard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanRestart {
    /// Another table instance issued it.
    Instance,
    /// An in-group position cut under another epoch of its instance.
    Epoch,
    /// An in-group position whose stride is past the live mask: at one
    /// instance and epoch the mask is the issuer's, so a forged cursor's.
    Stride,
    /// An in-group position whose slot is past a group: no table issues
    /// one, and a leg's peer refuses it before the walk (ADR-0237 A2.2).
    Slot,
}

/// Where a `.SCAN` leg starts or stopped in one record table (ADR-0141
/// A1.1): before a home group, nothing of it walked, or inside a home's
/// chain before one slot. Built only by a constructor that judges it
/// against the live table, or by the walk, so a position this table did
/// not issue never reaches a walk; `'v` is the view it was judged in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanPos<'v> {
    instance: NonZeroU64,
    home: u64,
    within: Option<ScanWithin>,
    view: PhantomData<&'v ()>,
}

/// An in-group position's place: the epoch it was cut under and the slot
/// of its home's chain it stops before. Width: a table's stride is a
/// `usize` under its group mask and the wire's is a `u32`; no table within
/// the envelope has 2^32 groups, so a stride past `u32` is never issued, and
/// a leg sent one past the live mask answers `Restart`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanWithin {
    pub epoch: u64,
    pub stride: u32,
    pub slot: u8,
}

impl<'v> ScanPos<'v> {
    /// A boundary position judged against `view`'s table: honoured at any
    /// epoch of the instance that issued it, `home` read under the live
    /// mask (ADR-0141 A1.2).
    ///
    /// # Errors
    /// [`ScanRestart::Instance`]: another instance issued it.
    pub fn boundary(view: &ScanView<'v>, instance: u64, home: u64) -> Result<Self, ScanRestart> {
        let live = view.index.instance_value();
        // The plant: a boundary's instance is never compared, so a position
        // cut before a replacement pages the new table.
        if instance != live.get()
            && !cfg!(inf_canary_scan_instance_ignored)
            && !cfg!(inf_canary_scan_boundary_instance_ignored)
        {
            return Err(ScanRestart::Instance);
        }
        Ok(ScanPos {
            instance: live,
            home: home & view.index.scan_mask(),
            within: None,
            view: PhantomData,
        })
    }

    /// An in-group position judged against `view`'s table: honoured only by
    /// its instance at its epoch, with a stride inside the live mask, which
    /// only the table can judge (ADR-0241 D4.1).
    ///
    /// # Errors
    /// [`ScanRestart`] by its cause: another instance, another epoch, a
    /// stride past the live mask, or a slot past a group.
    pub fn in_group(
        view: &ScanView<'v>,
        instance: u64,
        home: u64,
        within: ScanWithin,
    ) -> Result<Self, ScanRestart> {
        let live = view.index.instance_value();
        if instance != live.get() && !cfg!(inf_canary_scan_instance_ignored) {
            return Err(ScanRestart::Instance);
        }
        let mut within = within;
        if within.epoch != view.index.rebuilds() {
            if cfg!(inf_canary_scan_epoch_ignored) {
                // The plant: the slot is honoured under a moved epoch.
                within.epoch = view.index.rebuilds();
            } else if !cfg!(inf_canary_scan_in_group_restarts_at_head) {
                return Err(ScanRestart::Epoch);
            }
        }
        if u64::from(within.stride) > view.index.scan_mask() {
            return Err(ScanRestart::Stride);
        }
        // A slot past a group is the peer's protocol refusal, judged before
        // this; no table issues one.
        if usize::from(within.slot) >= INDEX_GROUP_SLOTS {
            return Err(ScanRestart::Slot);
        }
        let home = home & view.index.scan_mask();
        Ok(ScanPos { instance: live, home, within: Some(within), view: PhantomData })
    }

    /// The stamp of the table that issued it, never 0 (ADR-0213 D1).
    #[must_use]
    pub fn instance(&self) -> NonZeroU64 {
        self.instance
    }

    /// Its home group, under the issuing table's mask.
    #[must_use]
    pub fn home(&self) -> u64 {
        self.home
    }

    /// `None` at a home-group boundary; inside a group, its place.
    #[must_use]
    pub fn within(&self) -> Option<ScanWithin> {
        self.within
    }

    fn of_chain(index: &Index, pos: ChainPos) -> ScanPos<'v> {
        // A stride is at most the mask and a slot under a group: both fit
        // within the envelope (`ScanWithin`'s width); past it a leg sent the
        // saturated stride answers `Restart`, never a duplicate emission.
        debug_assert!(u32::try_from(pos.stride()).is_ok(), "a stride past the wire's u32");
        debug_assert!(pos.slot() < INDEX_GROUP_SLOTS, "a slot past a group");
        let within = ScanWithin {
            epoch: pos.rebuilds(),
            stride: u32::try_from(pos.stride()).unwrap_or(u32::MAX),
            slot: u8::try_from(pos.slot()).unwrap_or(u8::MAX),
        };
        ScanPos {
            instance: index.instance_value(),
            home: pos.home() as u64,
            within: Some(within),
            view: PhantomData,
        }
    }
}

/// The soft mark: a used share of a budget at or past which a leg ends at
/// the next home-group boundary (ADR-0141 D5). The leg hands it to the walk
/// with the work budget; the store names no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SoftMark {
    numerator: u32,
    denominator: NonZeroU32,
}

impl SoftMark {
    /// `numerator / denominator` of a budget; a share past the whole of
    /// it is the whole, reached when the budget is.
    #[must_use]
    pub const fn new(numerator: u32, denominator: NonZeroU32) -> SoftMark {
        let numerator = if numerator > denominator.get() { denominator.get() } else { numerator };
        SoftMark { numerator, denominator }
    }

    /// Whether `used` of `limit` is at or past the mark.
    #[must_use]
    pub fn reached(self, used: u64, limit: u64) -> bool {
        u128::from(used) * u128::from(self.denominator.get())
            >= u128::from(limit) * u128::from(self.numerator)
    }
}

/// A `.SCAN` leg's work: groups loaded and occupied slots examined, its
/// residual's units (ADR-0245 D5) and its program's reading (A1.1), at least
/// one group's load and its slots (ADR-0237 A2.2). A leg loads its group and
/// examines one occupied slot before it can stop, so with this much every
/// leg moves its position, a leg resumed inside a group too, whose first
/// unit is its group's load; a leg that read a program is given as much
/// beside its reading, by [`LegWork::new`]'s floor. Built only by
/// [`ScanWork::new`], which refuses less.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ScanWork(NonZeroU32);

impl ScanWork {
    /// The least work a leg is built with: one group's load and its slots.
    pub const MIN: ScanWork = ScanWork(NonZeroU32::MIN.saturating_add(GROUP_WORK - 1));

    /// `work` units, or `None` under [`ScanWork::MIN`].
    #[must_use]
    pub const fn new(work: u32) -> Option<ScanWork> {
        if work < ScanWork::MIN.0.get() {
            return None;
        }
        match NonZeroU32::new(work) {
            Some(work) => Some(ScanWork(work)),
            None => None,
        }
    }

    /// Its units.
    #[must_use]
    pub const fn get(self) -> NonZeroU32 {
        self.0
    }
}

const _: () = assert!(
    ScanWork::MIN.0.get() as usize == INDEX_GROUP_SLOTS + 1,
    "a group's load and its slots"
);

/// A leg's work budget and its soft mark, built by the leg from its limits
/// and passed in (ADR-0241 D7): groups loaded and occupied slots examined,
/// the residual's units the leg debits, and its program's reading, spent as
/// the walk's counter opens (ADR-0245 D5, A1.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanBudget {
    pub work: ScanWork,
    /// The units the leg spent reading its program; 0 with no residual.
    pub reading: u64,
    pub soft: SoftMark,
}

/// A live record of the walked home, as the leg judges it.
#[derive(Debug)]
pub enum ScanRecord<'a> {
    /// A document, handed as a point's read hands its record: its member
    /// for the leg's judge, and its stored bytes' writer.
    Document(PointView<'a>),
    /// A live record that is no document: read, and never a match.
    NotDocument { key: &'a [u8] },
}

/// What the leg did with one record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanStep {
    /// Consumed; the walk goes on.
    Consumed,
    /// Consumed, and the leg is full (its items, or a stub): it ends before
    /// the next record of its home, or at the next boundary if the chain
    /// ends first.
    ConsumedLast,
    /// Not consumed: the leg ends before it, inside the group.
    Before,
}

/// Whether a record is its leg's first at the position the leg was sent
/// (ADR-0245 D7.3): no slot of the leg consumed, and the record's slot the
/// in-group position the leg resumed at. A leg sent a boundary, a cell's
/// start or no position is never at its start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegStart {
    /// At the leg's start: stopping before this record would answer the
    /// position the leg was sent.
    At,
    /// Past it.
    Past,
}

/// A leg's judge of each live record of the walked home.
pub trait ScanVisitor<'a> {
    /// One live record of the walked home, in walk order, with the leg's
    /// one work counter, the walk's own units already taken from it, and
    /// the start flag; the leg debits the record's residual units there.
    fn record(&mut self, record: ScanRecord<'a>, work: &mut LegWork, start: LegStart) -> ScanStep;

    /// At a home-group boundary: whether the leg's items or bytes are at
    /// their soft mark. A count leg's never are.
    fn soft_reached(&self, soft: SoftMark) -> bool;
}

/// How a walk ended: at the table's end, or at the position it issued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanStop<'v> {
    Exhausted,
    At(ScanPos<'v>),
}

/// What a `.SCAN` leg reads through: one namespace's record table on its
/// cell, for one call of [`Keyspace::with_scan`](crate::Keyspace::with_scan).
pub struct ScanView<'a> {
    arena: &'a Arena,
    index: &'a Index,
    docs: &'a DocStore,
    hasher: KeyHasher,
    /// The read's clock: a record is expired by it.
    now: Nanos,
    /// Expired records met, at most [`IDX_READ_REAPS_MAX`], reaped after
    /// the call; allocated at the first one.
    reaps: Vec<ArenaAddr>,
}

impl<'a> ScanView<'a> {
    pub(crate) fn new(
        (arena, index, docs): (&'a Arena, &'a Index, &'a DocStore),
        hasher: KeyHasher,
        now: Nanos,
    ) -> ScanView<'a> {
        ScanView { arena, index, docs, hasher, now, reaps: Vec::new() }
    }

    pub(crate) fn into_reaps(self) -> Vec<ArenaAddr> {
        self.reaps
    }

    /// The live table's stamp, which its positions carry.
    #[must_use]
    pub fn live_instance(&self) -> NonZeroU64 {
        self.index.instance_value()
    }

    /// The live table's epoch, its rebuild count, which an in-group
    /// position carries.
    #[must_use]
    pub fn live_epoch(&self) -> u64 {
        self.index.rebuilds()
    }

    /// One leg's walk from `from` (`None`: the table's first home group)
    /// under `budget`, each live record of a walked home handed to `visit`
    /// with the leg's work counter and its start flag (ADR-0245 D5, D7.3):
    /// at a boundary after a home it walked, a budget at its soft mark, work
    /// read with the reading's and the residual's units, ends the leg there;
    /// work spent ends it before the group or slot it cannot pay for; `visit`
    /// ends it before a record, or after one that filled it. Expired records
    /// are passed as absent and listed. Answers where it stopped and the
    /// counter, its units spent.
    pub fn walk(
        &mut self,
        from: Option<ScanPos<'a>>,
        budget: ScanBudget,
        visit: &mut impl ScanVisitor<'a>,
    ) -> (ScanStop<'a>, LegWork) {
        let index = self.index;
        let mask = index.scan_mask();
        let (mut home, mut resume) = match from {
            None => (0, None),
            Some(ScanPos { home, within: None, .. }) => (home, None),
            // An epoch other than the live one is the plant's alone: the
            // chain then restarts at its head.
            Some(ScanPos { home, within: Some(at), .. }) if at.epoch != index.rebuilds() => {
                (home, None)
            }
            Some(ScanPos { home, within: Some(at), .. }) => {
                let resume = index.chain_pos_at(home, at.stride.into(), at.slot.into());
                // The constructor judged stride and slot against this table.
                debug_assert!(resume.is_some(), "a judged position the table refuses");
                (home, resume)
            }
        };
        let mut work = LegWork::new(u64::from(budget.work.get().get()), budget.reading);
        let mut leg = LegState { start: resume, fresh: true, seeking_end: false };
        let mut walked_home = false;
        loop {
            if walked_home
                && (leg.seeking_end
                    || budget.soft.reached(work.spent(), work.limit())
                    || visit.soft_reached(budget.soft))
            {
                return (ScanStop::At(self.boundary_at(home)), work);
            }
            match self.walk_home(home, resume.take(), &mut work, &mut leg, visit) {
                Some(pos) => return (ScanStop::At(ScanPos::of_chain(index, pos)), work),
                None => walked_home = true,
            }
            // The position the leg was sent is its first home's: a later
            // home's chain may pass the same slot, never as the leg's start.
            leg.start = None;
            // The plant: homes in forward order, which a doubling between
            // two legs breaks.
            home = if cfg!(inf_canary_scan_forward_cursor) {
                home.wrapping_add(1) & mask
            } else {
                next_rev_cursor(home, mask)
            };
            if home == 0 {
                return (ScanStop::Exhausted, work);
            }
        }
    }

    fn boundary_at(&self, home: u64) -> ScanPos<'a> {
        ScanPos { instance: self.index.instance_value(), home, within: None, view: PhantomData }
    }

    /// One home's chain from `resume`, or its head. `Some`: the leg ends
    /// before that position; `None`: the chain ended.
    fn walk_home(
        &mut self,
        home: u64,
        resume: Option<ChainPos>,
        work: &mut LegWork,
        leg: &mut LegState,
        visit: &mut impl ScanVisitor<'a>,
    ) -> Option<ChainPos> {
        let (arena, docs, hasher, now) = (self.arena, self.docs, self.hasher, self.now);
        let reaps = &mut self.reaps;
        // The plant's charge: a home slot alone, so a chain of other homes'
        // slots or tombstones is walked unbudgeted.
        let in_visitor = cfg!(inf_canary_scan_work_in_visitor);
        // The plant: the cap is read as no cap at the listing site.
        let cap =
            if cfg!(inf_canary_read_reaps_uncapped) { usize::MAX } else { IDX_READ_REAPS_MAX };
        let home_group = usize::try_from(home).unwrap_or(usize::MAX);
        let mut unbudgeted = LegWork::new(u64::MAX, LegWork::READING_UNCHARGED);
        let (walk_work, mut planted) =
            if in_visitor { (&mut unbudgeted, Some(work)) } else { (work, None) };
        self.index.scan_home_group_charged(
            home_group,
            resume,
            walk_work,
            |addr| hasher.hash(record_at(arena, addr).key()),
            |addr, pos, walked| {
                let work = match planted.as_deref_mut() {
                    Some(real) => {
                        if !real.spend_one() {
                            return false;
                        }
                        real
                    }
                    None => walked,
                };
                if leg.seeking_end {
                    return false;
                }
                let record = record_at(arena, addr);
                if record.is_expired(now) {
                    if reaps.len() < cap {
                        reaps.push(addr);
                    }
                    leg.fresh = false;
                    return true;
                }
                let read = match doc_root_at(arena, docs, addr, record.encoded_len()) {
                    Some(root) => {
                        ScanRecord::Document(PointView::of(IndexMember::live(record, root), docs))
                    }
                    None => ScanRecord::NotDocument { key: record.key() },
                };
                match visit.record(read, work, leg.start_of(pos)) {
                    ScanStep::Consumed => {
                        leg.fresh = false;
                        true
                    }
                    ScanStep::ConsumedLast => {
                        leg.fresh = false;
                        leg.seeking_end = true;
                        true
                    }
                    ScanStep::Before => false,
                }
            },
        )
    }
}

/// What one leg's walk carries from record to record.
struct LegState {
    /// The in-group position the leg was sent, if any: its start's slot.
    start: Option<ChainPos>,
    /// No record of this leg consumed yet.
    fresh: bool,
    /// The leg is full: it ends before its next record, or at the next
    /// boundary if the chain ends first.
    seeking_end: bool,
}

impl LegState {
    /// The start flag of a record at `pos` (ADR-0245 D7.3): no record of the
    /// leg consumed, and `pos` the position the leg was sent.
    fn start_of(&self, pos: ChainPos) -> LegStart {
        // The plant: the flag set at a leg's first record wherever it was
        // sent, a boundary's or no position's too.
        let sent_here = cfg!(inf_canary_scan_start_flag_at_boundary) || self.start == Some(pos);
        if self.fresh && sent_here { LegStart::At } else { LegStart::Past }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Keyspace, NsId, SetExpire, SetOptions, StoreConfig};

    const T0: Nanos = Nanos(1_000_000_000);

    struct Live(u32);

    impl<'a> ScanVisitor<'a> for Live {
        fn record(&mut self, _: ScanRecord<'a>, _: &mut LegWork, _: LegStart) -> ScanStep {
            self.0 += 1;
            ScanStep::Consumed
        }

        fn soft_reached(&self, _: SoftMark) -> bool {
            false
        }
    }

    /// A scan leg lists at most `IDX_READ_REAPS_MAX` expired records to reap
    /// after its read (ADR-0241 D7): over 257, 256 are reaped by the expiry
    /// path and the 257th stays for the wheel, passed as absent all the same.
    /// Planted (`read_reaps_uncapped`), the cap is no cap at the listing
    /// site, and the 257th is reaped.
    #[test]
    fn a_scan_leg_reaps_at_most_its_cap_of_expired_records() {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(StoreConfig::default(), &census);
        let expire = SetExpire::At(Nanos(T0.0 + 1_000_000));
        let options = SetOptions { expire, ..SetOptions::default() };
        let over = IDX_READ_REAPS_MAX + 1;
        for i in 0..over {
            let key = format!("k:{i}");
            ks.db_mut(0).set(key.as_bytes(), b"v", options, T0).expect("set");
        }
        let later = Nanos(T0.0 + 2_000_000_000);
        let work = ScanWork::new(u32::MAX).expect("past a group");
        let budget = ScanBudget {
            work,
            reading: LegWork::READING_UNCHARGED,
            soft: SoftMark::new(1, NonZeroU32::MIN),
        };
        let mut live = Live(0);
        let stop = ks.with_scan(NsId(0), later, |view| {
            matches!(view.walk(None, budget, &mut live).0, ScanStop::Exhausted)
        });
        assert_eq!(stop, Some(true), "the leg walked the table");
        assert_eq!(live.0, 0, "an expired record is passed as absent");
        let db = ks.db(0).expect("db 0");
        assert_eq!(db.stats().expired_lazy, IDX_READ_REAPS_MAX as u64, "the list's reaps");
        assert_eq!(db.len(), 1, "the 257th is reaped by the wheel, not the read");
    }
}
