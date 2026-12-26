//! A loaded tree reconciled with the documents before it serves (ADR-0250
//! D9). The boot's clock ends a document the live node still held when it cut
//! the sidecar, so the file can hold rows of a document that is gone. The
//! death hook notes the ref of every document that dies in a boot; the walk
//! then takes every row of a noted ref out of its store's loaded trees, and
//! puts back what that ref's documents yield now. It adds no other row and
//! moves none whose ref is unnoted.
//!
//! | Step | From | To |
//! |---|---|---|
//! | take | a run of rows of one tree, by the re-seek cursor | the next run, tree or half |
//! | put back | one taken ref | the next ref, or the next store |
//! | stop | either half | the store's loaded trees vetoed, the next store |
//!
//! Between the halves the trees lack rows, and nothing reads them: a cell
//! answers `-LOADING` until the commit, and the commit takes a [`Reconciled`]
//! that this walk's end alone makes, or the finding that nothing is noted.

use inf_log::NsId;

use crate::death::EntryCharges;
use crate::index_maint::StopCause;
use crate::keyspace::Keyspace;
use crate::limits::{
    IDX_RECONCILE_CHARGES_MAX, IDX_RECONCILE_FILTER_BITS, IDX_RECONCILE_REFS_MAX,
    IDX_RECONCILE_RUN_ROWS,
};
use crate::ordered::{OrderedCursor, PkRef};

/// The refs of the documents that died in this boot, as a filter: a bit is
/// the top bits of a ref, which is a keyed hash. A bit can stand for a ref
/// nobody noted, which costs that ref's documents one evaluation and moves no
/// row. One a cell, its stores sharing it.
#[derive(Debug, Default)]
pub(crate) enum NotedRefs {
    /// No document died: no memory is held.
    #[default]
    None,
    Noted {
        words: Vec<u64>,
        /// The ref bits the filter does not read.
        shift: u32,
    },
    /// The filter could not be had: which refs died is unknown, so no loaded
    /// tree of the cell can commit.
    Lost,
}

impl NotedRefs {
    /// Notes `entry_ref`, whose document dies; the first takes the memory.
    pub(crate) fn note(&mut self, entry_ref: PkRef) {
        if matches!(self, NotedRefs::None) {
            *self = NotedRefs::with_bits(IDX_RECONCILE_FILTER_BITS);
        }
        if let NotedRefs::Noted { words, shift } = self {
            let bit = entry_ref.to_raw() >> *shift;
            words[(bit / 64) as usize] |= 1 << (bit % 64);
        }
    }

    /// An empty filter of `2^bits` bits, or `Lost` where it cannot be had.
    pub(crate) fn with_bits(bits: u32) -> NotedRefs {
        debug_assert!((6..=IDX_RECONCILE_FILTER_BITS).contains(&bits));
        match zeroed(1 << (bits - 6)) {
            Some(words) => NotedRefs::Noted { words, shift: u64::BITS - bits },
            None => NotedRefs::Lost,
        }
    }

    pub(crate) fn held_bytes(&self) -> u64 {
        match self {
            NotedRefs::Noted { words, .. } => (words.capacity() * size_of::<u64>()) as u64,
            NotedRefs::None | NotedRefs::Lost => 0,
        }
    }

    pub(crate) fn holds(&self, entry_ref: PkRef) -> bool {
        match self {
            NotedRefs::Noted { words, shift } => {
                let bit = entry_ref.to_raw() >> *shift;
                words[(bit / 64) as usize] & (1 << (bit % 64)) != 0
            }
            NotedRefs::None | NotedRefs::Lost => false,
        }
    }
}

/// `count` zero words, or `None` where the memory is refused.
fn zeroed(count: usize) -> Option<Vec<u64>> {
    let mut words = Vec::new();
    words.try_reserve_exact(count).ok()?;
    words.resize(count, 0);
    Some(words)
}

/// A ref whose document this walk still owes the question of its rows: only
/// [`TakenRefs::owe`] makes one, and a row leaves its tree on it alone.
#[derive(Debug)]
pub(crate) struct OwedRef(PkRef);

impl OwedRef {
    pub(crate) fn pk_ref(&self) -> PkRef {
        self.0
    }

    #[cfg(test)]
    pub(crate) fn for_tests(entry_ref: PkRef) -> OwedRef {
        OwedRef(entry_ref)
    }
}

/// The refs whose rows left one store's trees, exact: an open table at most
/// half full, a ref's top bits its slot. The second half drains it.
struct TakenRefs {
    slots: Vec<u64>,
    shift: u32,
    /// The refs it admits.
    refs_max: u64,
    refs: u64,
    /// The ref 0, which reads as an empty slot, is among them.
    zero: bool,
}

impl TakenRefs {
    /// A table for the refs of `rows` rows, `refs_max` of them at most;
    /// `None` where its memory is refused.
    fn of(rows: u64, refs_max: u64) -> Option<TakenRefs> {
        let slots = (rows.clamp(1, IDX_RECONCILE_REFS_MAX) * 2).next_power_of_two();
        // The plant: the table's half is the only bound.
        let refs_max = if cfg!(inf_canary_reconcile_bound_ignored) { slots / 2 } else { refs_max };
        Some(TakenRefs {
            slots: zeroed(usize::try_from(slots).ok()?)?,
            shift: u64::BITS - slots.trailing_zeros(),
            refs_max: refs_max.min(slots / 2),
            refs: 0,
            zero: false,
        })
    }

    /// `entry_ref` is owed its question, and whether it was not yet; `None`
    /// past the bound.
    fn owe(&mut self, entry_ref: PkRef) -> Option<(OwedRef, bool)> {
        let raw = entry_ref.to_raw();
        let slot = self.slot_of(raw);
        let held = if raw == 0 { self.zero } else { self.slots[slot] == raw };
        if held {
            return Some((OwedRef(entry_ref), false));
        }
        if self.refs == self.refs_max {
            return None;
        }
        self.refs += 1;
        if raw == 0 {
            self.zero = true;
        } else {
            self.slots[slot] = raw;
        }
        Some((OwedRef(entry_ref), true))
    }

    /// The slot that holds `raw`, or the empty one it would take.
    fn slot_of(&self, raw: u64) -> usize {
        let mask = self.slots.len() - 1;
        let mut slot = (raw >> self.shift) as usize;
        // Ends: at most half the slots are taken.
        while self.slots[slot] != 0 && self.slots[slot] != raw {
            slot = (slot + 1) & mask;
        }
        slot
    }
}

/// The walk's bounds (ADR-0250 D9), each a row of `limits`.
#[derive(Copy, Clone, Debug)]
pub struct ReconcileBounds {
    /// The refs a store's walk takes.
    pub refs: u64,
    /// The charges a cell's walk spends.
    pub charges: u64,
    /// The rows one unit reads.
    pub run_rows: u32,
}

impl ReconcileBounds {
    const SHIPPED: ReconcileBounds = ReconcileBounds {
        refs: IDX_RECONCILE_REFS_MAX,
        charges: IDX_RECONCILE_CHARGES_MAX,
        run_rows: IDX_RECONCILE_RUN_ROWS,
    };
}

/// What the walk did, for the boot's line and `INFO`. Population: cell.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub rows_read: u64,
    pub refs_taken: u64,
    pub rows_taken: u64,
    /// Pairs put back into a tree that did not hold them.
    pub rows_put_back: u64,
    /// The work, in the maintenance meter's charges.
    pub charges: u64,
}

/// The proof the commit asks: every store with a loaded tree is walked whole
/// or stopped, and no taken ref is still owed; or no document died.
#[derive(Debug)]
#[must_use = "the loaded trees commit on it"]
pub struct Reconciled {
    report: ReconcileReport,
}

impl Reconciled {
    #[must_use]
    pub fn report(&self) -> ReconcileReport {
        self.report
    }
}

/// How one unit of the walk ended.
#[derive(Debug)]
pub enum ReconcileStep {
    /// More to do. The unit's work: the bytes it passed, and its charges.
    Working {
        bytes: u64,
        charges: u64,
    },
    Done(Reconciled),
}

/// A bound, a group past its enumeration, a meter spent or a tree's refusal:
/// what cannot be finished is not committed.
#[derive(Debug)]
pub(crate) struct Unreconciled;

/// One store's walk.
enum StoreWalk {
    /// Every row of the loaded tree at `ord`, past `cursor`.
    Take { ord: usize, cursor: OrderedCursor, taken: Option<TakenRefs> },
    /// Every taken ref from `slot` on.
    PutBack { slot: usize, taken: TakenRefs },
}

impl StoreWalk {
    fn begin() -> StoreWalk {
        StoreWalk::Take { ord: 0, cursor: OrderedCursor::from_start(), taken: None }
    }

    /// The bytes of the store's table.
    fn held_bytes(&self) -> u64 {
        let taken = match self {
            StoreWalk::Take { taken, .. } => taken.as_ref(),
            StoreWalk::PutBack { taken, .. } => Some(taken),
        };
        taken.map_or(0, |taken| (taken.slots.capacity() * size_of::<u64>()) as u64)
    }
}

/// What a unit of the second half found in the table, and the slot it goes on
/// from.
enum Drained {
    Ref(PkRef, usize),
    /// Empty slots alone, more behind them.
    Empty(usize),
    Whole,
}

/// How a store's unit ended.
enum StoreEnd {
    Working(StoreWalk),
    Walked,
}

/// A run of rows read by the first half.
pub(crate) struct TakeRun {
    /// The tree has no row past the run.
    pub(crate) ended: bool,
}

/// The walk over a cell's stores with a loaded tree, one at a time.
pub(crate) struct ReconcileWalk {
    /// The stores to walk, the next one last.
    stores: Vec<NsId>,
    at: StoreWalk,
    bounds: ReconcileBounds,
    report: ReconcileReport,
    bytes: u64,
}

impl ReconcileWalk {
    pub(crate) fn over(mut stores: Vec<NsId>, bounds: Option<ReconcileBounds>) -> ReconcileWalk {
        stores.reverse();
        ReconcileWalk {
            stores,
            at: StoreWalk::begin(),
            bounds: bounds.unwrap_or(ReconcileBounds::SHIPPED),
            report: ReconcileReport::default(),
            bytes: 0,
        }
    }

    /// One unit: a run of rows, or one ref's documents.
    pub(crate) fn step(&mut self, ks: &mut Keyspace) -> ReconcileStep {
        let Some(&ns) = self.stores.last() else {
            return ReconcileStep::Done(Reconciled { report: self.report });
        };
        let (bytes, charges) = (self.bytes, self.report.charges);
        let at = core::mem::replace(&mut self.at, StoreWalk::begin());
        match self.store_unit(ks, ns, at) {
            Ok(StoreEnd::Working(at)) => self.at = at,
            Ok(StoreEnd::Walked) => {
                self.stores.pop();
            }
            Err(Unreconciled) => {
                // The plant: the store's trees commit as they stand.
                if !cfg!(inf_canary_reconcile_stop_commits) {
                    ks.idx_discard_loaded(ns, StopCause::Unreconciled);
                }
                self.stores.pop();
            }
        }
        ks.idx_set_taken_bytes(self.at.held_bytes());
        let charges = self.report.charges - charges;
        ReconcileStep::Working { bytes: self.bytes - bytes, charges }
    }

    /// One unit of the store `ns`. A hook's `Over` between two units vetoes
    /// its trees (ADR-0227 D9): the walk leaves it, the hook's cause standing.
    fn store_unit(
        &mut self,
        ks: &mut Keyspace,
        ns: NsId,
        at: StoreWalk,
    ) -> Result<StoreEnd, Unreconciled> {
        let Some(mut store) = ks.existing_store_mut(ns) else { return Ok(StoreEnd::Walked) };
        if store.idx_mut().loaded_mask() == 0 {
            return Ok(StoreEnd::Walked);
        }
        // Which refs died is unknown.
        if store.idx_mut().noted_lost() {
            return Err(Unreconciled);
        }
        match at {
            StoreWalk::Take { ord, mut cursor, mut taken } => {
                let Some(ord) = store.idx_mut().loaded_from(ord) else {
                    return Ok(match taken {
                        // The plant: what was taken is not put back.
                        Some(taken) if !cfg!(inf_canary_reconcile_nothing_put_back) => {
                            StoreEnd::Working(StoreWalk::PutBack { slot: 0, taken })
                        }
                        Some(_) | None => StoreEnd::Walked,
                    });
                };
                let run = self.take_run(store.idx_mut(), ord, &mut cursor, &mut taken)?;
                let (ord, cursor) = match run.ended {
                    true => (ord + 1, OrderedCursor::from_start()),
                    false => (ord, cursor),
                };
                Ok(StoreEnd::Working(StoreWalk::Take { ord, cursor, taken }))
            }
            StoreWalk::PutBack { slot, taken } => {
                let (slot, owed) = match self.next_owed(slot, &taken) {
                    Drained::Ref(owed, slot) => (slot, owed),
                    Drained::Empty(slot) => {
                        return Ok(StoreEnd::Working(StoreWalk::PutBack { slot, taken }));
                    }
                    Drained::Whole => return Ok(StoreEnd::Walked),
                };
                let mut put = PutBack::default();
                put.offered.ask();
                let ended = store.idx_put_back(owed, &mut put);
                self.report.charges += put.offered.units() + put.charges;
                self.report.rows_put_back += put.rows;
                ended?;
                self.charges_left()?;
                Ok(StoreEnd::Working(StoreWalk::PutBack { slot, taken }))
            }
        }
    }

    /// The first half's unit: a run of the tree at `ord`, each row of a noted
    /// ref out of it and its ref owed.
    fn take_run(
        &mut self,
        idx: &mut crate::index_maint::CellIndexes,
        ord: usize,
        cursor: &mut OrderedCursor,
        taken: &mut Option<TakenRefs>,
    ) -> Result<TakeRun, Unreconciled> {
        let (rows_held, bounds) = (idx.loaded_rows(), self.bounds);
        let ReconcileWalk { report, bytes, .. } = self;
        let mut entries = EntryCharges::default();
        let read = (&mut report.rows_read, bytes);
        let run = idx.take_noted(ord, cursor, bounds.run_rows, read, |key, entry_ref| {
            let taken = match taken {
                Some(taken) => taken,
                // Rows left the trees in no unit before this one.
                None => taken.insert(TakenRefs::of(rows_held, bounds.refs).ok_or(Unreconciled)?),
            };
            let (owed, fresh) = taken.owe(entry_ref).ok_or(Unreconciled)?;
            report.refs_taken += u64::from(fresh);
            report.rows_taken += 1;
            entries.offer(key.len());
            Ok(owed)
        });
        let moved = entries.units();
        report.charges += moved;
        // A run that took nothing spent nothing: past the cell's bound, a
        // store whose rows all stand is still read to its end and commits.
        if moved > 0 {
            self.charges_left()?;
        }
        run
    }

    /// The next taken ref at or past `slot`, a unit's slots read at most; the
    /// place past the table's last slot is the ref 0's.
    fn next_owed(&mut self, slot: usize, taken: &TakenRefs) -> Drained {
        const SLOTS_UNIT: usize = 4_096;
        let table = &taken.slots;
        if slot >= table.len() {
            return match slot == table.len() && taken.zero {
                true => Drained::Ref(PkRef::from_raw(0), slot + 1),
                false => Drained::Whole,
            };
        }
        let end = table.len().min(slot + SLOTS_UNIT);
        let found = (slot..end).find(|&at| table[at] != 0);
        let next = found.map_or(end, |at| at + 1);
        self.bytes += 8 * (next - slot) as u64;
        found.map_or(Drained::Empty(next), |at| Drained::Ref(PkRef::from_raw(table[at]), next))
    }

    fn charges_left(&self) -> Result<(), Unreconciled> {
        if self.report.charges > self.bounds.charges { Err(Unreconciled) } else { Ok(()) }
    }
}

/// What one ref's documents were given back, and its charges: the ref asked
/// and the pairs offered, then the evaluations.
#[derive(Default)]
pub(crate) struct PutBack {
    pub(crate) offered: EntryCharges,
    pub(crate) charges: u64,
    pub(crate) rows: u64,
}

#[cfg(test)]
#[allow(clippy::disallowed_types, reason = "test-only: the table's oracle")]
mod tests {
    use std::collections::BTreeSet;

    use super::{Drained, NotedRefs, TakenRefs};
    use crate::ordered::PkRef;

    /// Every ref owed is drained once, the ref 0, refs of one slot and two of
    /// the last slot, whose probe goes on from the first, among them; and one
    /// past the bound is refused while one already owed is not.
    #[test]
    fn the_taken_refs_are_a_set_up_to_their_bound() {
        let mut taken = TakenRefs::of(100, 5).expect("memory");
        let refs = [0, 1, 2, u64::MAX - 1, u64::MAX];
        for raw in refs {
            let (owed, fresh) = taken.owe(PkRef::from_raw(raw)).expect("under the bound");
            assert_eq!((owed.pk_ref().to_raw(), fresh), (raw, true));
            assert!(!taken.owe(PkRef::from_raw(raw)).expect("owed already").1);
        }
        assert!(taken.owe(PkRef::from_raw(3)).is_none(), "the sixth of five");
        assert!(taken.owe(PkRef::from_raw(0)).is_some(), "an owed one passes at the bound");
        // Half its slots, whatever bound is asked: an open table that fills is
        // searched for ever, so three refs are asked of four slots, no more.
        let mut narrow = TakenRefs::of(2, 99).expect("memory");
        let owed = (1..=3).filter(|&raw| narrow.owe(PkRef::from_raw(raw << 56)).is_some());
        assert_eq!(owed.count(), 2, "two rows, four slots");
        let mut walk = super::ReconcileWalk::over(Vec::new(), None);
        let (mut slot, mut drained) = (0, Vec::new());
        loop {
            let next = match walk.next_owed(slot, &taken) {
                Drained::Ref(owed, next) => {
                    drained.push(owed.to_raw());
                    next
                }
                Drained::Empty(next) => next,
                Drained::Whole => break,
            };
            assert!(next > slot, "the drain moves");
            slot = next;
        }
        assert_eq!(drained.len(), refs.len(), "each once");
        assert_eq!(walk.bytes, 8 * taken.slots.len() as u64, "every slot read, once");
        assert_eq!(drained.into_iter().collect::<BTreeSet<_>>(), BTreeSet::from(refs));
    }

    /// The filter holds what was noted, whatever its width; nothing noted, no
    /// memory.
    #[test]
    fn a_noted_ref_is_held_at_every_width() {
        let mut noted = NotedRefs::default();
        assert!(!noted.holds(PkRef::from_raw(7)));
        noted.note(PkRef::from_raw(7));
        assert!(noted.holds(PkRef::from_raw(7)));
        assert!(!noted.holds(PkRef::from_raw(7 << 40)), "another bit");
        let mut narrow = NotedRefs::with_bits(6);
        narrow.note(PkRef::from_raw(u64::MAX));
        assert!(narrow.holds(PkRef::from_raw(u64::MAX << 58)), "one bit for both");
        assert!(!narrow.holds(PkRef::from_raw(0)));
        let mut lost = NotedRefs::Lost;
        lost.note(PkRef::from_raw(7));
        assert!(matches!(lost, NotedRefs::Lost), "a lost filter stays lost");
    }
}
