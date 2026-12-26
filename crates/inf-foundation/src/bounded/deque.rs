//! `CappedDeque<T, X>`: a FIFO over one fixed allocation of `slots × stride`
//! bytes (the cap's entries or more, at most `DEQUE_BACKING_BYTES_MAX`), the
//! one sanctioned holder of a std container in cell code (ADR-0151 D6). `X`
//! is the crossing at the cap: `Reserve` (a slot, or `Full` with no value
//! taken) or `Coalesce<M>` (`push` merges into the back under `M` and
//! counts). The deque is never `Assembly`: no site fills one before serving,
//! so a constructor refuses that cap, and a pop or a merge tests no fill.
//! `len <= entries_max` is held by this type's own compare, never by the
//! backing's capacity, and no allocator call follows construction: the
//! backing is reserved whole, exactly, once.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use core::marker::PhantomData;
use core::mem::{MaybeUninit, size_of};
use std::rc::Rc;

use super::census::{CapCensus, CapRowHandle, CensusPhase};
use super::{Cap, CapError, CapFill, Coalesce, Lossy, Merge, Reserve};
use crate::limits::{DEQUE_BACKING_BYTES_MAX, DEQUE_SERVING_BACKING_BYTES_MAX};

/// A capped FIFO. Growth is `reserve` then `publish` (`Reserve`), or `push`
/// (`Coalesce`); there is no other way in, so a caller writes what happens
/// at the cap.
///
/// ```compile_fail
/// # use inf_foundation::bounded::{Cap, CapCensus, CapFill, CappedDeque, Reserve};
/// # use inf_foundation::CellId;
/// let (census, _serve_mark) = CapCensus::new(CellId(0));
/// let Ok(mut deque) = CappedDeque::<u8, Reserve>::new(
///     Cap::entries::<4>("x", CapFill::Serving), &census) else { return };
/// deque.push_back(1u8); // no such method: growth needs a slot
/// ```
///
/// A `Reserved` is not a `Result`, so `.ok()` cannot discard it:
///
/// ```compile_fail
/// # use inf_foundation::bounded::{Cap, CapCensus, CapFill, CappedDeque, Reserve};
/// # use inf_foundation::CellId;
/// let (census, _serve_mark) = CapCensus::new(CellId(0));
/// let Ok(mut deque) = CappedDeque::<u8, Reserve>::new(
///     Cap::entries::<4>("x", CapFill::Serving), &census) else { return };
/// deque.reserve().ok();
/// ```
///
/// A slot publishes once: a second publish is a use after move.
///
/// ```compile_fail
/// # use inf_foundation::bounded::{Cap, CapCensus, CapFill, CappedDeque, Reserve, Reserved};
/// # use inf_foundation::CellId;
/// let (census, _serve_mark) = CapCensus::new(CellId(0));
/// let Ok(mut deque) = CappedDeque::<u8, Reserve>::new(
///     Cap::entries::<4>("x", CapFill::Serving), &census) else { return };
/// if let Reserved::Slot(slot) = deque.reserve() {
///     slot.publish(1);
///     slot.publish(2);
/// }
/// ```
#[allow(clippy::disallowed_types, reason = "container: capped-backing")]
pub struct CappedDeque<T, X> {
    backing: std::collections::VecDeque<T>,
    entries_max: u32,
    high_water: u32,
    row: CapRowHandle,
    crossing: PhantomData<X>,
}

/// An exclusive reservation of one entry of a `Reserve` deque: `publish`
/// consumes it exactly once and cannot allocate or refuse; dropping it
/// restores the capacity. It borrows the deque, so it cannot cross an
/// `await` (clippy's `await-holding-invalid-types` names it) or a reactor
/// iteration: a resumed step reserves again.
#[must_use = "a reservation publishes a value or is dropped; it carries none"]
pub struct DequeSlot<'a, T> {
    deque: &'a mut CappedDeque<T, Reserve>,
}

/// The answer to `reserve()`: a slot, or `Full`, which took no value and
/// changed nothing but the row's crossings. It carries the slot's borrow, so
/// it is matched in the step that reserved and cannot cross an `await`
/// (clippy's `await-holding-invalid-types` names it beside `DequeSlot`).
#[must_use = "a reservation publishes a value or is dropped; it carries none"]
pub enum Reserved<'a, T> {
    Slot(DequeSlot<'a, T>),
    Full,
}

impl<T, X> CappedDeque<T, X> {
    /// A deque of `cap` on `census` whose backing is the cap's entries, by
    /// [`new_unwritten`](Self::new_unwritten) with the loan declined; its refusals are that
    /// one's. A backing over `DEQUE_SERVING_BACKING_BYTES_MAX` built while the cell serves is a
    /// debug assertion: its pages would stay as the heap last wrote them, resident under a deque
    /// that writes none.
    pub fn new(cap: Cap, census: &Rc<CapCensus>) -> Result<Self, CapError> {
        let entries = usize::try_from(cap.entries_max()).map_err(|_| CapError::Layout)?;
        let deque = Self::new_unwritten(cap, entries, census, |_| {})?;
        let bytes = entries.checked_mul(size_of::<T>());
        // Canary: the size is never asked, so a large backing keeps its pages unseen.
        debug_assert!(
            cfg!(inf_canary_serving_backing_unasked)
                || census.phase() != CensusPhase::Serving
                || bytes.is_some_and(|bytes| bytes <= DEQUE_SERVING_BACKING_BYTES_MAX),
            "serving-backing-unlent: {} reserves {entries} entries while its cell serves: build \
             it by `new_unwritten`, whose loan gives the pages back",
            cap.name()
        );
        Ok(deque)
    }

    /// A deque of `cap` on `census` over a backing of `backing_entries` slots, at least the cap's.
    /// `lend` gets every slot once, before the deque or an entry exists: how a host gives the
    /// pages under a reserve it will not write soon back to the kernel. The cap stays the type's
    /// own compare, whatever the backing holds.
    ///
    /// The fill is checked first (an `Assembly` cap is `CapError::Census`, and no row is
    /// registered), then the layout (a backing under the cap, or over `DEQUE_BACKING_BYTES_MAX`
    /// bytes, is `CapError::Layout`), then the row is registered, then the one allocation is made
    /// (`CapError::Alloc` if refused). Nothing is built or lent on any refusal.
    pub fn new_unwritten(
        cap: Cap,
        backing_entries: usize,
        census: &Rc<CapCensus>,
        lend: impl FnOnce(&mut [MaybeUninit<T>]),
    ) -> Result<Self, CapError> {
        if cap.fill() == CapFill::Assembly {
            return Err(CapError::Census);
        }
        let entries = usize::try_from(cap.entries_max()).map_err(|_| CapError::Layout)?;
        let bytes = backing_entries.checked_mul(size_of::<T>()).ok_or(CapError::Layout)?;
        if backing_entries < entries || bytes > DEQUE_BACKING_BYTES_MAX {
            return Err(CapError::Layout);
        }
        let row = census.register(cap)?;
        let mut slots = Vec::new();
        slots.try_reserve_exact(backing_entries).map_err(|_| CapError::Alloc)?;
        // Canary: the slots are not lent, so the host gives nothing back.
        if cfg!(inf_canary_deque_lends_no_slot) {
            lend(&mut []);
        } else {
            lend(slots.spare_capacity_mut());
        }
        Ok(CappedDeque {
            // The vector's own allocation: neither a copy nor a second request.
            backing: slots.into(),
            entries_max: cap.entries_max(),
            high_water: 0,
            row,
            crossing: PhantomData,
        })
    }

    /// Published entries, at most `entries_max`.
    #[must_use]
    #[inline]
    pub fn len(&self) -> usize {
        self.backing.len()
    }

    #[must_use]
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.backing.is_empty()
    }

    #[must_use]
    pub fn entries_max(&self) -> u32 {
        self.entries_max
    }

    /// The most entries this instance has held at once.
    #[must_use]
    pub fn high_water(&self) -> u32 {
        self.high_water
    }

    #[must_use]
    #[inline]
    pub fn front(&self) -> Option<&T> {
        self.backing.front()
    }

    #[must_use]
    #[inline]
    pub fn back(&self) -> Option<&T> {
        self.backing.back()
    }

    #[must_use]
    #[inline]
    pub fn back_mut(&mut self) -> Option<&mut T> {
        self.backing.back_mut()
    }

    /// The entry `index` places from the front, if `index < len`:
    /// positional, so a holder that names its entries by their order
    /// reads one without a walk; the deque neither grows nor reorders.
    #[must_use]
    #[inline]
    pub fn get(&self, index: usize) -> Option<&T> {
        self.backing.get(index)
    }

    /// The entry `index` places from the front, mutably, if `index < len`:
    /// an in-place edit of a published entry, never a growth path.
    #[must_use]
    #[inline]
    pub fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        self.backing.get_mut(index)
    }

    /// The front entry returns to its owner; capacity is restored. An emptied
    /// deque starts again at its first slot, so one that stays shallow writes
    /// the backing's first entries alone, whatever its cap.
    #[must_use = "the popped entry returns to its owner"]
    #[inline]
    pub fn pop_front(&mut self) -> Option<T> {
        let front = self.backing.pop_front();
        if self.backing.is_empty() {
            self.backing.clear();
        }
        front
    }

    /// The back entry returns to its owner; capacity is restored: how a
    /// holder takes back an entry it published for work that then did not
    /// go ahead (a placeholder, ADR-0177 D6), leaving the deque as it was
    /// before that publish.
    #[must_use = "the popped entry returns to its owner"]
    #[inline]
    pub fn pop_back(&mut self) -> Option<T> {
        self.backing.pop_back()
    }

    /// Front to back, at most `entries_max` entries.
    pub fn iter(&self) -> impl Iterator<Item = &T> + '_ {
        self.backing.iter()
    }

    #[allow(
        clippy::cast_possible_truncation,
        reason = "bound: len <= entries_max, a u32, held by every growth path's compare"
    )]
    #[inline]
    fn published_count(&self) -> u32 {
        self.backing.len() as u32
    }

    /// Whether one more entry fits: the type's one admission compare,
    /// `len < entries_max`, which holds `len <= entries_max` on both
    /// crossings. Two canaries plant it: one admits one entry fewer on a
    /// `Serving` row (it reads the row's fill), the other admits at the cap.
    #[inline]
    fn has_room(&self) -> bool {
        #[cfg(inf_canary_cap_minus_one)]
        {
            let serving = self.row.fill() == CapFill::Serving;
            let one_short = self.entries_max.checked_sub(1).unwrap_or_default();
            self.published_count() < if serving { one_short } else { self.entries_max }
        }
        #[cfg(inf_canary_cap_admits_at_cap)]
        {
            self.published_count() <= self.entries_max
        }
        #[cfg(not(any(inf_canary_cap_minus_one, inf_canary_cap_admits_at_cap)))]
        {
            self.published_count() < self.entries_max
        }
    }

    /// After a publish: the one compare a publish pays. A rise is reported
    /// to the row, at most `entries_max` times over the instance's life.
    #[inline]
    fn published(&mut self) {
        let live = self.published_count();
        if live > self.high_water {
            self.high_water_rose(live);
        }
    }

    /// A new high water, off the hot path: kept here and reported.
    #[cold]
    #[inline(never)]
    fn high_water_rose(&mut self, live: u32) {
        self.high_water = live;
        self.row.report_publish(live);
    }
}

impl<T> CappedDeque<T, Reserve> {
    /// A slot when `len < entries_max`; else `Full`, with no value taken, and
    /// the row's crossings up by one.
    #[inline]
    pub fn reserve(&mut self) -> Reserved<'_, T> {
        if self.has_room() { Reserved::Slot(DequeSlot { deque: self }) } else { self.full() }
    }

    /// The pacing crossing, off the hot path.
    #[cold]
    #[inline(never)]
    fn full(&mut self) -> Reserved<'_, T> {
        self.row.report_full();
        Reserved::Full
    }
}

impl<T> DequeSlot<'_, T> {
    /// The entry is appended at the back. Cannot allocate or refuse: the
    /// backing was reserved whole at construction and the slot proved room.
    #[inline]
    pub fn publish(self, value: T) {
        self.deque.backing.push_back(value);
        self.deque.published();
    }
}

impl<T: Lossy, M: Merge<T>> CappedDeque<T, Coalesce<M>> {
    /// Appended when `len < entries_max`; at the cap `M::merge(back, value)`
    /// folds it into the last entry and the row's crossings go up by one.
    #[inline]
    pub fn push(&mut self, value: T) {
        if self.has_room() {
            self.backing.push_back(value);
            self.published();
        } else {
            self.merge_at_cap(value);
        }
    }

    /// The coalescing crossing, off the hot path: `value` folds into the back.
    #[cold]
    #[inline(never)]
    fn merge_at_cap(&mut self, value: T) {
        // At the cap the deque holds an entry (the cap is nonzero), so the
        // back is there. Were it not, `value` drops: a `Lossy` payload may be
        // dropped at a cap, while a push here would be the one path past it
        // (`len <= entries_max` is this type's own compare, not the backing's).
        debug_assert!(!self.backing.is_empty(), "a Coalesce deque at its cap has a back");
        if let Some(back) = self.backing.back_mut() {
            M::merge(back, value);
        }
        self.row.report_full();
    }
}

impl<T: Lossy, X> CappedDeque<T, X> {
    /// One shrinking pass of at most `entries_max` steps: of each adjacent
    /// pair `same` calls one, the later entry stays and the earlier is
    /// dropped. `same` is handed the later entry to write, so a rule can carry
    /// a fact of the dropped one into it; a rule that answers no leaves it
    /// alone. Exact by the payload's own rule, so not a crossing. Order is
    /// kept, and each pair is asked once.
    ///
    /// A run that folds at the front moves no entry that stays: a landed
    /// frame's pass over the cell's acks is one pair of it, most often. Past
    /// the first pair that stands the entries rotate once.
    pub fn merge_adjacent(&mut self, mut same: impl FnMut(&T, &mut T) -> bool) {
        for behind in (1..self.backing.len()).rev() {
            let Some(front) = self.backing.pop_front() else { return };
            if !self.backing.front_mut().is_some_and(|next| same(&front, next)) {
                self.backing.push_back(front);
                return self.merge_rotating(behind, same);
            }
        }
    }

    /// The rest of a pass whose front entry stood and went to the back: each
    /// of the `behind` entries ahead of it is folded into the last re-pushed
    /// or re-pushed. The first of them has been asked against it.
    fn merge_rotating(&mut self, behind: usize, mut same: impl FnMut(&T, &mut T) -> bool) {
        if let Some(first) = self.backing.pop_front() {
            self.backing.push_back(first);
        }
        for _ in 1..behind {
            let Some(mut entry) = self.backing.pop_front() else { return };
            match self.backing.back_mut() {
                Some(back) if same(back, &mut entry) => *back = entry,
                _ => self.backing.push_back(entry),
            }
        }
    }
}

#[allow(clippy::disallowed_types, reason = "test-only: the std model the deque is checked against")]
#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::ids::CellId;
    use crate::rng::{Entropy, SplitMix64};

    const CELL: CellId = CellId(1);
    const FOUR: Cap = Cap::entries::<4>("four", CapFill::Serving);
    const ONE: Cap = Cap::entries::<1>("one", CapFill::Serving);
    const ASSEMBLY: Cap = Cap::entries::<4>("assembly", CapFill::Assembly);

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    struct Mark {
        seq: u64,
        epoch: u64,
    }

    impl Lossy for Mark {}

    struct LaterMark;

    impl Merge<Mark> for LaterMark {
        fn merge(back: &mut Mark, new: Mark) {
            *back = new;
        }
    }

    fn mark(seq: u64) -> Mark {
        Mark { seq, epoch: seq }
    }

    fn deque(cap: Cap) -> (Rc<CapCensus>, CappedDeque<u32, Reserve>) {
        let (census, _serve_mark) = CapCensus::new(CELL);
        let deque = CappedDeque::new(cap, &census).expect("built");
        (census, deque)
    }

    fn publish(deque: &mut CappedDeque<u32, Reserve>, value: u32) -> bool {
        match deque.reserve() {
            Reserved::Slot(slot) => {
                slot.publish(value);
                true
            }
            Reserved::Full => false,
        }
    }

    #[test]
    fn zero_one_cap_minus_one_cap_and_cap_plus_one() {
        let (census, mut deque) = deque(FOUR);
        assert!(deque.is_empty());
        assert_eq!((deque.len(), deque.entries_max(), deque.high_water()), (0, 4, 0));
        assert!(publish(&mut deque, 1));
        assert_eq!((deque.len(), deque.high_water()), (1, 1));
        assert!(publish(&mut deque, 2));
        assert!(publish(&mut deque, 3));
        assert_eq!((deque.len(), deque.high_water()), (3, 3));
        assert!(publish(&mut deque, 4), "reaching the cap is legal");
        assert_eq!((deque.len(), deque.high_water()), (4, 4));
        assert!(!publish(&mut deque, 5), "the fifth is Full");
        assert_eq!(deque.len(), 4);
        assert_eq!(deque.iter().copied().collect::<Vec<_>>(), [1, 2, 3, 4]);
        let row = census.row("four").expect("row");
        assert_eq!((row.high_water, row.crossings), (4, 1));
        assert_eq!(deque.pop_front(), Some(1));
        assert!(publish(&mut deque, 5), "a pop restores capacity");
        assert_eq!((deque.front(), deque.back()), (Some(&2), Some(&5)));
        assert_eq!(census.row("four").expect("row").high_water, 4);
    }

    /// A deque that stays shallow writes its first slots alone: once empty it starts again there.
    #[test]
    fn an_emptied_deque_starts_again_at_its_first_slot() {
        let (_census, mut deque) = deque(FOUR);
        assert!(publish(&mut deque, 0));
        let first: *const u32 = deque.front().expect("an entry");
        for value in 1..9 {
            assert!(publish(&mut deque, value) && deque.pop_front().is_some());
            assert!(deque.pop_front().is_some() && deque.pop_front().is_none());
            assert!(publish(&mut deque, value));
            assert!(core::ptr::eq(first, deque.front().expect("an entry")), "head-reset: {value}");
        }
    }

    #[test]
    fn a_cap_of_one_holds_one() {
        let (census, mut deque) = deque(ONE);
        assert!(publish(&mut deque, 7));
        assert!(!publish(&mut deque, 8));
        assert_eq!(deque.pop_front(), Some(7));
        assert_eq!(deque.pop_front(), None);
        assert!(publish(&mut deque, 8));
        assert_eq!(census.row("one").expect("row").crossings, 1);
    }

    #[test]
    fn a_dropped_slot_restores_capacity_and_publishes_nothing() {
        let (census, mut deque) = deque(ONE);
        match deque.reserve() {
            Reserved::Slot(slot) => drop(slot),
            Reserved::Full => panic!("room for one"),
        }
        assert!(deque.is_empty());
        assert!(publish(&mut deque, 1));
        assert_eq!(census.row("one").expect("row").crossings, 0);
    }

    #[test]
    fn discard_spellings_lose_nothing() {
        // ADR-0144 A2's spellings applied to a reservation discard only an
        // unused slot: no value was taken. Applied to a publish they do not
        // build under `-D warnings` (`let _ =` and `_ =` draw
        // `let_unit_value`, `drop` draws `dropping_copy_types`), and `.ok()`
        // has no receiver (the `compile_fail` doctest above): the lint-scopes
        // probe plants each of those.
        let (census, mut deque) = deque(FOUR);
        let _ = deque.reserve();
        _ = deque.reserve();
        drop(deque.reserve());
        match deque.reserve() {
            Reserved::Slot(_unused) => {}
            Reserved::Full => {}
        }
        let unused_binding = deque.reserve();
        drop(unused_binding);
        assert!(deque.is_empty(), "no spelling took a value");
        if let Reserved::Slot(slot) = deque.reserve() {
            slot.publish(1);
        }
        assert_eq!(deque.iter().copied().collect::<Vec<_>>(), [1]);
        assert_eq!(census.row("four").expect("row").crossings, 0);
    }

    #[test]
    fn pop_back_takes_the_last_entry_and_restores_capacity() {
        let (census, mut one) = deque(ONE);
        assert_eq!(one.pop_back(), None, "an empty deque has no back");
        assert!(publish(&mut one, 7));
        assert!(!publish(&mut one, 8), "full at one");
        assert_eq!(one.pop_back(), Some(7));
        assert!(one.is_empty());
        assert!(publish(&mut one, 9), "a pop at the back restores capacity");
        let (_census, mut four) = deque(FOUR);
        for value in [1, 2, 3] {
            assert!(publish(&mut four, value));
        }
        assert_eq!(four.pop_back(), Some(3));
        assert_eq!(four.iter().copied().collect::<Vec<_>>(), [1, 2], "the front is untouched");
        assert_eq!((four.len(), four.high_water()), (2, 3), "a pop leaves the high water");
        assert_eq!(census.row("one").expect("row").crossings, 1);
    }

    #[test]
    fn back_mut_edits_the_last_entry() {
        let (_census, mut deque) = deque(FOUR);
        assert_eq!(deque.back_mut(), None);
        assert!(publish(&mut deque, 1));
        assert!(publish(&mut deque, 2));
        if let Some(back) = deque.back_mut() {
            *back = 20;
        }
        assert_eq!(deque.iter().copied().collect::<Vec<_>>(), [1, 20]);
    }

    #[test]
    fn get_and_get_mut_name_an_entry_by_its_place_and_never_grow() {
        let (census, mut deque) = deque(FOUR);
        assert_eq!(deque.get(0), None, "an empty deque has no entry");
        assert_eq!(deque.get_mut(0), None);
        for value in [10, 20, 30, 40] {
            assert!(publish(&mut deque, value));
        }
        assert_eq!((deque.get(0), deque.get(3)), (Some(&10), Some(&40)), "front and back");
        assert_eq!((deque.get(4), deque.get(usize::MAX)), (None, None), "past the length");
        if let Some(entry) = deque.get_mut(2) {
            *entry = 33;
        }
        assert_eq!(deque.get_mut(4), None, "len is no place");
        assert_eq!(deque.iter().copied().collect::<Vec<_>>(), [10, 20, 33, 40]);
        assert_eq!(deque.pop_front(), Some(10));
        assert_eq!(deque.get(0), Some(&20), "places follow the front");
        assert_eq!(deque.get(3), None);
        assert_eq!((deque.len(), deque.high_water()), (3, 4), "an edit is no publish");
        assert_eq!(census.row("four").expect("row").crossings, 0);
    }

    #[test]
    fn an_assembly_cap_is_refused_and_registers_no_row() {
        let (census, _serve_mark) = CapCensus::new(CELL);
        let refused = CappedDeque::<u32, Reserve>::new(ASSEMBLY, &census);
        assert!(matches!(refused, Err(CapError::Census)));
        assert_eq!(census.rows().count(), 0);
        let refused = CappedDeque::<Mark, Coalesce<LaterMark>>::new(ASSEMBLY, &census);
        assert!(matches!(refused, Err(CapError::Census)));
        assert_eq!(census.rows().count(), 0);
    }

    #[test]
    fn a_second_cap_under_one_name_is_census() {
        let (census, _deque) = deque(FOUR);
        const FOUR_AGAIN: Cap = Cap::entries::<5>("four", CapFill::Serving);
        let refused = CappedDeque::<u32, Reserve>::new(FOUR_AGAIN, &census);
        assert!(matches!(refused, Err(CapError::Census)));
        let shared = CappedDeque::<u32, Reserve>::new(FOUR, &census).expect("shares the row");
        assert_eq!(shared.entries_max(), 4);
        assert_eq!(census.rows().count(), 1);
    }

    #[test]
    fn a_layout_past_the_backing_bound_is_refused() {
        let (census, _serve_mark) = CapCensus::new(CELL);
        const PAGES_64: Cap = Cap::entries::<64>("pages", CapFill::Serving);
        const PAGES_65: Cap = Cap::entries::<65>("pages-over", CapFill::Serving);
        let fits = CappedDeque::<[u8; 1024], Reserve>::new(PAGES_64, &census);
        assert!(fits.is_ok(), "64 × 1 KiB is the bound exactly");
        let over = CappedDeque::<[u8; 1024], Reserve>::new(PAGES_65, &census);
        assert!(matches!(over, Err(CapError::Layout)));
        assert_eq!(census.row("pages-over"), None, "refused before registration");
    }

    /// The loan is the whole backing, once, before an entry; the cap is still the type's own
    /// compare, so the slots past it are never filled; and a backing under the cap, or over the
    /// allocation's bound, is refused with no loan and no row.
    #[test]
    fn the_loan_is_every_slot_and_the_cap_is_not_the_backing() {
        let four = Cap::entries::<4>("loan", CapFill::Serving);
        let (census, _serve_mark) = CapCensus::new(CellId(0));
        let mut lent = Vec::new();
        let built = CappedDeque::<u32, Reserve>::new_unwritten(four, 6, &census, |slots| {
            lent.push(slots.len());
        });
        let mut deque = built.expect("built");
        assert_eq!(lent, [6], "slots-unlent: the loan is every slot, once");
        assert!((0..4).all(|value| publish(&mut deque, value)), "the cap's entries fit");
        assert!(!publish(&mut deque, 4), "Full at the cap, two slots of the backing unused");
        assert_eq!((deque.len(), deque.entries_max()), (4, 4));

        let (census, _serve_mark) = CapCensus::new(CellId(0));
        for slots in [0, 3, DEQUE_BACKING_BYTES_MAX / 4 + 1, usize::MAX] {
            let refused = CappedDeque::<u32, Reserve>::new_unwritten(four, slots, &census, |_| {
                panic!("a refused backing was lent");
            });
            assert_eq!(refused.err(), Some(CapError::Layout), "a backing of {slots}");
        }
        assert_eq!(census.rows().count(), 0, "a refused layout registers no row");
    }

    /// `new` lends to nobody, so over `DEQUE_SERVING_BACKING_BYTES_MAX` it is refused by assertion
    /// once the cell serves, and only then; the constructor that lends is not.
    #[cfg(debug_assertions)]
    #[test]
    fn a_large_backing_made_while_serving_lends_its_slots() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        const SLOTS: usize = DEQUE_SERVING_BACKING_BYTES_MAX / size_of::<u32>();
        let at = Cap::entries::<{ SLOTS as u32 }>("at", CapFill::Serving);
        let past = Cap::entries::<{ SLOTS as u32 + 1 }>("past", CapFill::Serving);
        let (census, serve_mark) = CapCensus::new(CellId(0));
        let builds = |cap: Cap| {
            let built = || CappedDeque::<u32, Reserve>::new(cap, &census).map(drop);
            catch_unwind(AssertUnwindSafe(built)).map_err(|_| "asserted")
        };
        assert_eq!((builds(at), builds(past)), (Ok(Ok(())), Ok(Ok(()))), "before the serve mark");
        serve_mark.take();
        assert_eq!(builds(at), Ok(Ok(())), "at the limit, serving");
        assert_eq!(builds(past), Err("asserted"), "backing-unasked: a slot past it, serving");
        let lent = CappedDeque::<u32, Reserve>::new_unwritten(past, SLOTS + 1, &census, |_| {});
        assert!(lent.is_ok(), "the constructor that lends its slots");
        census.mark_stopping();
        assert_eq!(builds(past), Ok(Ok(())), "stopping");
    }

    #[test]
    fn coalesce_appends_below_the_cap_and_merges_at_it() {
        let (census, _serve_mark) = CapCensus::new(CELL);
        const MARKS: Cap = Cap::entries::<3>("marks", CapFill::Serving);
        let mut deque =
            CappedDeque::<Mark, Coalesce<LaterMark>>::new(MARKS, &census).expect("built");
        deque.push(mark(1));
        deque.push(mark(2));
        deque.push(mark(3));
        assert_eq!(deque.len(), 3);
        deque.push(mark(4));
        assert_eq!(deque.len(), 3, "the fourth merged into the back");
        assert_eq!(deque.back(), Some(&mark(4)));
        let row = census.row("marks").expect("row");
        assert_eq!((row.high_water, row.crossings), (3, 1));
        assert_eq!(deque.pop_front(), Some(mark(1)));
        deque.push(mark(5));
        assert_eq!(deque.iter().copied().collect::<Vec<_>>(), [mark(2), mark(4), mark(5)]);
        assert_eq!(census.row("marks").expect("row").crossings, 1);
    }

    #[test]
    fn merge_adjacent_keeps_the_later_entry_of_each_pair() {
        let (census, _serve_mark) = CapCensus::new(CELL);
        const MARKS: Cap = Cap::entries::<8>("marks", CapFill::Serving);
        let mut deque =
            CappedDeque::<Mark, Coalesce<LaterMark>>::new(MARKS, &census).expect("built");
        for seq in [1, 2, 3, 10, 11, 20, 30, 31] {
            deque.push(mark(seq));
        }
        // Marks of one class share a decade.
        deque.merge_adjacent(|a, b| a.seq / 10 == b.seq / 10);
        let seqs: Vec<u64> = deque.iter().map(|m| m.seq).collect();
        assert_eq!(seqs, [3, 11, 20, 31]);
        deque.merge_adjacent(|a, b| a.seq / 10 == b.seq / 10);
        assert_eq!(deque.iter().map(|m| m.seq).collect::<Vec<_>>(), [3, 11, 20, 31], "idempotent");
        deque.merge_adjacent(|_, _| true);
        assert_eq!(deque.iter().map(|m| m.seq).collect::<Vec<_>>(), [31], "all into the last");
        let mut empty =
            CappedDeque::<Mark, Coalesce<LaterMark>>::new(MARKS, &census).expect("built");
        empty.merge_adjacent(|_, _| true);
        assert!(empty.is_empty());
        assert_eq!(
            census.row("marks").expect("row").crossings,
            0,
            "a merge pass is not a crossing"
        );
    }

    /// The later entry is the rule's to write, so what it carries over
    /// outlives the entry a merge drops, through a run of merges.
    #[test]
    fn merge_adjacent_carries_what_the_rule_writes_into_the_later_entry() {
        let (census, _serve_mark) = CapCensus::new(CELL);
        const MARKS: Cap = Cap::entries::<8>("marks", CapFill::Serving);
        let mut deque =
            CappedDeque::<Mark, Coalesce<LaterMark>>::new(MARKS, &census).expect("built");
        for seq in [1, 2, 3, 10, 11, 20] {
            deque.push(mark(seq));
        }
        deque.merge_adjacent(|earlier, later| {
            let same = earlier.seq / 10 == later.seq / 10;
            if same {
                later.epoch = earlier.epoch;
            }
            same
        });
        let kept: Vec<(u64, u64)> = deque.iter().map(|mark| (mark.seq, mark.epoch)).collect();
        assert_eq!(kept, [(3, 1), (11, 10), (20, 20)]);
    }

    /// The pass against a fold over a list: the same entries stay, in order,
    /// with what the rule wrote, and the rule is asked of the same pairs in
    /// the same order, each once.
    #[test]
    fn merge_adjacent_equals_a_fold_over_a_list() {
        const MARKS: Cap = Cap::entries::<6>("marks", CapFill::Serving);
        /// One class merges, and the epoch it carries is the earlier one's.
        fn rule(asked: &mut Vec<(u64, u64)>, earlier: &Mark, later: &mut Mark) -> bool {
            asked.push((earlier.seq, later.seq));
            let same = earlier.seq / 10 == later.seq / 10;
            if same {
                later.epoch = earlier.epoch;
            }
            same
        }
        let mut front_runs = 0;
        for seed in 0..2_000 {
            let mut rng = SplitMix64::new(seed);
            let (census, _serve_mark) = CapCensus::new(CELL);
            let mut deque =
                CappedDeque::<Mark, Coalesce<LaterMark>>::new(MARKS, &census).expect("built");
            // Entries popped behind the first one kept move the head, so the
            // pass runs over a backing that wraps too.
            let (popped, len) = (rng.next_below(6), rng.next_below(7));
            (0..popped).for_each(|_| deque.push(mark(0)));
            let mut seq = 0;
            for place in 0..len {
                seq += 1 + rng.next_below(5);
                deque.push(mark(seq));
                if place == 0 {
                    (0..popped).for_each(|_| assert_eq!(deque.pop_front(), Some(mark(0))));
                }
            }
            if len == 0 {
                (0..popped).for_each(|_| assert_eq!(deque.pop_front(), Some(mark(0))));
            }
            let (mut model, mut model_asked) = (Vec::<Mark>::new(), Vec::new());
            for mut next in deque.iter().copied() {
                match model.last_mut() {
                    Some(last) if rule(&mut model_asked, last, &mut next) => *last = next,
                    _ => model.push(next),
                }
            }
            let mut asked = Vec::new();
            deque.merge_adjacent(|earlier, later| rule(&mut asked, earlier, later));
            assert_eq!(deque.iter().copied().collect::<Vec<_>>(), model, "seed {seed}");
            assert_eq!(asked, model_asked, "pair-asked-again: seed {seed}");
            front_runs += u32::from(asked.len() > 1 && model.len() == 1);
        }
        assert!(front_runs > 50, "passes that fold a whole run at the front: {front_runs}");
    }

    /// The seeded model test (ADR-0151 D6): op sequences on both crossings
    /// against `std::collections::VecDeque`, which shares no code with this
    /// module, equal after every op.
    #[test]
    fn a_seeded_history_equals_the_std_model_after_every_op() {
        for seed in 0..64 {
            model_run(seed, 400);
        }
    }

    fn model_run(seed: u64, ops: u32) {
        const CAP: Cap = Cap::entries::<6>("model", CapFill::Serving);
        let (census, _serve_mark) = CapCensus::new(CellId(2));
        let mut deque = CappedDeque::<u32, Reserve>::new(CAP, &census).expect("built");
        let mut model: VecDeque<u32> = VecDeque::new();
        let (mut full, mut high) = (0u64, 0u32);
        let mut rng = SplitMix64::new(seed);
        for value in 0..ops {
            match rng.next_below(5) {
                0 | 1 => {
                    let took = publish(&mut deque, value);
                    if model.len() < 6 {
                        model.push_back(value);
                        assert!(took);
                    } else {
                        full += 1;
                        assert!(!took);
                    }
                }
                2 => assert_eq!(deque.pop_front(), model.pop_front()),
                3 => assert_eq!(deque.pop_back(), model.pop_back()),
                _ => {
                    let edit = rng.next_below(1000) as u32;
                    // Half the edits name the back, half a place from the
                    // front, `len` included (no entry there).
                    if rng.next_below(2) == 0 {
                        if let Some(back) = model.back_mut() {
                            *back = edit;
                        }
                        if let Some(back) = deque.back_mut() {
                            *back = edit;
                        }
                    } else {
                        let index = rng.next_below(model.len() as u64 + 1) as usize;
                        assert_eq!(deque.get_mut(index).is_some(), index < model.len());
                        if let Some(entry) = model.get_mut(index) {
                            *entry = edit;
                        }
                        if let Some(entry) = deque.get_mut(index) {
                            *entry = edit;
                        }
                    }
                }
            }
            for index in 0..=6 {
                assert_eq!(deque.get(index), model.get(index), "seed {seed} place {index}");
            }
            high = high.max(model.len() as u32);
            assert_eq!(deque.len(), model.len(), "seed {seed}");
            assert!(deque.iter().eq(model.iter()), "seed {seed}");
            assert_eq!(deque.front(), model.front());
            assert_eq!(deque.back(), model.back());
            assert!(deque.len() <= 6);
        }
        let row = census.row("model").expect("row");
        assert_eq!((row.high_water, row.crossings, deque.high_water()), (high, full, high));
    }
}
