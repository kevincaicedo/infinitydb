//! `CappedLists<T>`: one fixed allocation of entries shared by many FIFO
//! lists, each entry linked to the next by a `u16` in an array beside the
//! entries, so a link costs an entry no padding and an entry moves from one
//! list to another without a copy. The caller holds the lists' ends
//! ([`ListEnds`]); the cap counts the entries of every list together, the
//! slots of entries taken and not yet freed included. As in a
//! `CappedDeque`, `len <= entries_max` is held by this type's own compare,
//! no allocator call follows construction, and construction writes no slot:
//! a slot's page is resident once an entry has used it.

use core::mem::size_of;
use std::rc::Rc;

use super::census::{CapCensus, CapRowHandle};
use super::{Cap, CapError, CapFill};
use crate::limits::DEQUE_BACKING_BYTES_MAX;

/// No slot: a list's end when it is empty, the last entry's link.
const NONE: u16 = u16::MAX;

/// The two ends of one list of a [`CappedLists`]: 4 bytes, held by the list's
/// owner. Not `Copy`, so one list has one pair of ends.
#[derive(Debug, PartialEq, Eq)]
pub struct ListEnds {
    head: u16,
    tail: u16,
}

impl ListEnds {
    /// An empty list.
    pub const EMPTY: ListEnds = ListEnds { head: NONE, tail: NONE };

    /// Whether the list has no entry.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.head == NONE
    }
}

/// The slot of an entry that was taken out: it stays the entry's, counted,
/// until [`CappedLists::free`] or [`CappedLists::put_back`] takes this.
#[derive(Debug)]
#[must_use = "a slot neither freed nor filled again is lost to the cap"]
pub struct TakenSlot(u16);

/// A full pool: nothing was built, linked or counted but the row's crossing.
#[derive(Debug, PartialEq, Eq)]
pub struct ListsFull;

/// The pool. See the module's header.
pub struct CappedLists<T> {
    entries: Vec<Option<T>>,
    links: Vec<u16>,
    /// The freed slots, linked as a list is, last freed first.
    free: u16,
    len: u32,
    entries_max: u32,
    high_water: u32,
    row: CapRowHandle,
}

impl<T> CappedLists<T> {
    /// An empty pool of `cap` on `census`.
    ///
    /// # Errors
    /// `CapError::Census` for an `Assembly` cap, `CapError::Layout` for a cap
    /// that a `u16` cannot link or whose entries pass
    /// `DEQUE_BACKING_BYTES_MAX`, each before a row is registered;
    /// `CapError::Alloc` when the allocator refuses.
    pub fn new(cap: Cap, census: &Rc<CapCensus>) -> Result<CappedLists<T>, CapError> {
        if cap.fill() == CapFill::Assembly {
            return Err(CapError::Census);
        }
        let entries_max = usize::from(
            u16::try_from(cap.entries_max()).ok().filter(|&n| n < NONE).ok_or(CapError::Layout)?,
        );
        let bytes = entries_max.checked_mul(size_of::<Option<T>>()).ok_or(CapError::Layout)?;
        if bytes > DEQUE_BACKING_BYTES_MAX {
            return Err(CapError::Layout);
        }
        let row = census.register(cap)?;
        let (mut entries, mut links) = (Vec::new(), Vec::new());
        entries.try_reserve_exact(entries_max).map_err(|_| CapError::Alloc)?;
        links.try_reserve_exact(entries_max).map_err(|_| CapError::Alloc)?;
        Ok(CappedLists {
            entries,
            links,
            free: NONE,
            len: 0,
            entries_max: cap.entries_max(),
            high_water: 0,
            row,
        })
    }

    /// Entries of every list, and the taken slots.
    #[must_use]
    pub fn len(&self) -> u32 {
        self.len
    }

    /// Whether no slot is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Takes a slot, then builds an entry with `make` and links it at the back
    /// of `list`: nothing is built for an entry that finds the pool full.
    ///
    /// # Errors
    /// [`ListsFull`] when every slot is held.
    pub fn push_with(
        &mut self,
        list: &mut ListEnds,
        make: impl FnOnce() -> T,
    ) -> Result<(), ListsFull> {
        if self.len >= self.entries_max {
            self.row.report_full();
            return Err(ListsFull);
        }
        let slot = self.slot();
        self.len = self.len.saturating_add(1);
        if self.len > self.high_water {
            self.high_water = self.len;
            self.row.report_publish(self.len);
        }
        self.entries[usize::from(slot)] = Some(make());
        self.link_back(list, slot);
        Ok(())
    }

    /// The first entry of `list`.
    #[must_use]
    pub fn front(&self, list: &ListEnds) -> Option<&T> {
        self.entries.get(usize::from(list.head))?.as_ref()
    }

    /// Takes the first entry of `list` out. Its slot stays held: the entry can
    /// come back whatever arrives meanwhile.
    pub fn take_front(&mut self, list: &mut ListEnds) -> Option<(TakenSlot, T)> {
        let slot = self.unlink_front(list)?;
        let entry = self.entries[usize::from(slot)].take();
        debug_assert!(entry.is_some(), "a linked slot holds an entry");
        Some((TakenSlot(slot), entry?))
    }

    /// Moves the first entry of `from` to the back of `to`, in place.
    pub fn move_front(&mut self, from: &mut ListEnds, to: &mut ListEnds) {
        if let Some(slot) = self.unlink_front(from) {
            self.link_back(to, slot);
        }
    }

    /// Puts a taken entry in its own slot again, at the back of `list`.
    pub fn put_back(&mut self, list: &mut ListEnds, slot: TakenSlot, entry: T) {
        self.entries[usize::from(slot.0)] = Some(entry);
        self.link_back(list, slot.0);
    }

    /// Frees a taken entry's slot.
    pub fn free(&mut self, slot: TakenSlot) {
        debug_assert!(self.len > 0, "a taken slot is counted");
        self.links[usize::from(slot.0)] = self.free;
        self.free = slot.0;
        self.len = self.len.saturating_sub(1);
    }

    /// An unheld slot: the last one freed, else one never used.
    fn slot(&mut self) -> u16 {
        let slot = self.free;
        if slot != NONE {
            self.free = self.links[usize::from(slot)];
            return slot;
        }
        let reserved = self.entries.capacity().min(self.links.capacity());
        debug_assert!(self.entries.len() < reserved, "reserved whole");
        self.entries.push(None);
        self.links.push(NONE);
        u16::try_from(self.entries.len().saturating_sub(1)).unwrap_or(NONE)
    }

    fn link_back(&mut self, list: &mut ListEnds, slot: u16) {
        self.links[usize::from(slot)] = NONE;
        match list.tail {
            NONE => list.head = slot,
            tail => self.links[usize::from(tail)] = slot,
        }
        list.tail = slot;
    }

    fn unlink_front(&mut self, list: &mut ListEnds) -> Option<u16> {
        let slot = list.head;
        list.head = *self.links.get(usize::from(slot))?;
        if list.head == NONE {
            list.tail = NONE;
        }
        Some(slot)
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "test-only: the std model the linked lists are checked against"
)]
#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::CellId;
    use crate::rng::{Entropy, SplitMix64};

    const CAP: u32 = 7;
    const ROW: Cap = Cap::entries::<CAP>("lists-test", CapFill::Serving);
    /// Entries of 16 bytes whose backing is at its bound.
    const PAIRS: u32 = (DEQUE_BACKING_BYTES_MAX / size_of::<Option<u64>>()) as u32;

    fn pool() -> (CappedLists<Box<u64>>, Rc<CapCensus>) {
        let (census, mark) = CapCensus::new(CellId(0));
        mark.take();
        (CappedLists::new(ROW, &census).expect("the pool"), census)
    }

    /// Three lists over one pool against three std deques, by every operation:
    /// each list's order, the shared cap at its limit, and a taken slot that
    /// stays counted until it is freed or filled again.
    #[test]
    fn lists_of_one_pool_agree_with_std_deques_and_share_one_cap() {
        let (mut pool, census) = pool();
        let mut lists = [ListEnds::EMPTY, ListEnds::EMPTY, ListEnds::EMPTY];
        let mut model: [VecDeque<u64>; 3] = Default::default();
        let mut taken: Vec<(TakenSlot, Box<u64>)> = Vec::new();
        let mut rng = SplitMix64::new(0x11575);
        let (mut next, mut fulls, mut moves, mut returns) = (0, 0, 0, 0);
        for _ in 0..20_000 {
            let at = (rng.next_u64() % 3) as usize;
            let other = (at + 1) % 3;
            let held = model.iter().map(VecDeque::len).sum::<usize>() + taken.len();
            assert_eq!((pool.len() as usize, pool.is_empty()), (held, held == 0));
            match rng.next_u64() % 6 {
                0 | 1 => {
                    let pushed = pool.push_with(&mut lists[at], || {
                        next += 1;
                        Box::new(next)
                    });
                    assert_eq!(pushed.is_ok(), held < CAP as usize);
                    match pushed {
                        Ok(()) => model[at].push_back(next),
                        Err(ListsFull) => fulls += 1,
                    }
                }
                2 => {
                    let entry = pool.take_front(&mut lists[at]);
                    assert_eq!(entry.as_ref().map(|(_, e)| **e), model[at].pop_front());
                    taken.extend(entry);
                }
                3 => {
                    let [a, b] = lists.get_disjoint_mut([at, other]).expect("two lists");
                    pool.move_front(a, b);
                    let entry = model[at].pop_front();
                    moves += usize::from(entry.is_some());
                    model[other].extend(entry);
                }
                4 => {
                    if let Some((slot, entry)) = taken.pop() {
                        model[at].push_back(*entry);
                        pool.put_back(&mut lists[at], slot, entry);
                        returns += 1;
                    }
                }
                _ => {
                    if let Some((slot, _)) = taken.pop() {
                        pool.free(slot);
                    }
                }
            }
            for (list, model) in lists.iter().zip(&model) {
                assert_eq!(list.is_empty(), model.is_empty());
                assert_eq!(pool.front(list).map(|e| **e), model.front().copied());
            }
        }
        assert!(fulls > 100 && moves > 100 && returns > 100, "{fulls} {moves} {returns}");
        let row = census.row("lists-test").expect("the row");
        assert_eq!((row.high_water, row.crossings), (CAP, fulls));
    }

    /// A list's order past its first slot reuse, read whole.
    #[test]
    fn a_list_keeps_its_order_over_reused_slots() {
        let (mut pool, _census) = pool();
        let (mut queue, mut lane) = (ListEnds::EMPTY, ListEnds::EMPTY);
        for n in 0..CAP.into() {
            pool.push_with(&mut queue, || Box::new(n)).expect("room");
        }
        assert_eq!(pool.push_with(&mut queue, || panic!("built for a full pool")), Err(ListsFull));
        for _ in 0..3 {
            pool.move_front(&mut queue, &mut lane);
        }
        let (slot, first) = pool.take_front(&mut lane).expect("the lane's first");
        assert_eq!(pool.push_with(&mut queue, || panic!("a taken slot is held")), Err(ListsFull));
        pool.free(slot);
        pool.push_with(&mut queue, || Box::new(70)).expect("the freed slot");
        let mut read = |list: &mut ListEnds| {
            core::iter::from_fn(|| pool.take_front(list).map(|(_, e)| *e)).collect::<Vec<_>>()
        };
        assert_eq!(
            (*first, read(&mut lane), read(&mut queue)),
            (0, vec![1, 2], vec![3, 4, 5, 6, 70])
        );
    }

    #[test]
    fn a_cap_no_link_or_backing_holds_is_refused_before_a_row() {
        let (_, census) = pool();
        const WIDE: Cap = Cap::entries::<65_535>("lists-wide", CapFill::Serving);
        const ASSEMBLY: Cap = Cap::entries::<4>("lists-assembly", CapFill::Assembly);
        const FULL: Cap = Cap::entries::<PAIRS>("lists-full", CapFill::Serving);
        const PAST: Cap = Cap::entries::<{ PAIRS + 1 }>("lists-past", CapFill::Serving);
        // An entry of a byte: the links refuse the cap, not the backing's bytes.
        assert_eq!(CappedLists::<()>::new(WIDE, &census).err(), Some(CapError::Layout));
        assert_eq!(CappedLists::<u64>::new(PAST, &census).err(), Some(CapError::Layout));
        assert_eq!(CappedLists::<u8>::new(ASSEMBLY, &census).err(), Some(CapError::Census));
        assert!(census.row("lists-wide").is_none() && census.row("lists-past").is_none());
        assert!(CappedLists::<u64>::new(FULL, &census).is_ok(), "a backing at its bound");
    }
}
