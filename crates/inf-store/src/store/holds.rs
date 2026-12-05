//! A store's mutators borrow their cell (ADR-0224 D1, D2).
//!
//! A cell holds up to sixteen databases and its named namespaces, each a
//! [`CellStore`] with its own arenas. A step that retires a version a reader
//! still holds may have to free a version that lies in another store of the
//! cell (ADR-0212 D9: one retained account and one order a cell), so a step
//! that can free, move or edit a stored body borrows every arena of its
//! cell. [`StoreMut`] is that borrow: the store a command or a loop lends,
//! the cell's [`CellHolds`] and [`OtherArenas`], the cell's other stores
//! split around it. One splitting body of the cell's store containers
//! builds every one, with no allocation and no runtime borrow check.
//!
//! `StoreMut` dereferences to `&CellStore` and has no `DerefMut`: every
//! mutation of a store is a method of `StoreMut`, so no `&mut CellStore`
//! leaves the keyspace.

use core::ops::Deref;

use inf_log::NsId;

use super::CellStore;
use crate::keyspace::NamedStore;

/// The cell's hold table (ADR-0212 D9): the versions a reader holds, owned
/// by the keyspace and lent with every store.
#[derive(Debug, Default)]
pub struct CellHolds {}

/// The store a lend borrows (ADR-0224 D1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lent {
    /// Numbered database `n`, `n < DEFAULT_DBS`.
    Db(usize),
    /// The named namespace whose id this is.
    Named(NsId),
}

/// The cell's stores other than the lent one, split around it. Reachable
/// only to free a retained version where it lies (ADR-0224 D1).
pub struct OtherArenas<'a> {
    /// The numbered databases before and after the lent one.
    dbs: [&'a mut [Option<Box<CellStore>>]; 2],
    /// The named stores before and after the lent one, in id order.
    named: [&'a mut [NamedStore]; 2],
}

/// The cell's half of a lend: its hold table and its other stores.
pub struct CellLend<'a> {
    holds: &'a mut CellHolds,
    others: OtherArenas<'a>,
}

impl CellLend<'_> {
    /// The cell's hold table.
    #[must_use]
    pub fn holds(&self) -> &CellHolds {
        self.holds
    }

    /// How many of the cell's stores other than the lent one are
    /// materialized: the stores a retained free may reach.
    #[must_use]
    pub fn other_stores(&self) -> usize {
        let dbs = self.others.dbs.iter().flat_map(|side| side.iter()).flatten().count();
        dbs + self.others.named.iter().map(|side| side.len()).sum::<usize>()
    }
}

/// A store lent with its cell: the receiver of every mutation of a store
/// (ADR-0224 D2). Built only by `Keyspace::lend` and its two arms.
pub struct StoreMut<'a> {
    pub(crate) store: &'a mut CellStore,
    pub(crate) lend: CellLend<'a>,
}

impl Deref for StoreMut<'_> {
    type Target = CellStore;

    fn deref(&self) -> &CellStore {
        self.store
    }
}

impl<'a> StoreMut<'a> {
    /// The store's index attach block (ADR-0076 D1): its DDL sync points and
    /// brackets free, move or edit no stored body.
    #[cfg(feature = "doc")]
    pub(crate) fn idx_mut(&mut self) -> &mut crate::index_maint::CellIndexes {
        &mut self.store.idx
    }

    /// [`idx_mut`](Self::idx_mut) for the lend's whole life.
    #[cfg(feature = "doc")]
    pub(crate) fn into_idx_mut(self) -> &'a mut crate::index_maint::CellIndexes {
        &mut self.store.idx
    }

    /// The cell's half of this lend.
    #[must_use]
    pub fn cell(&self) -> &CellLend<'_> {
        &self.lend
    }
}

/// The cell's two store containers (ADR-0224 D1): the numbered databases,
/// materialized on first touch, and the named stores, kept in id order so
/// a lend finds one by binary search and a victim's store by its id.
pub(crate) struct CellStores {
    pub(crate) dbs: [Option<Box<CellStore>>; crate::keyspace::DEFAULT_DBS],
    pub(crate) named: Vec<NamedStore>,
}

impl CellStores {
    pub(crate) fn new() -> Self {
        Self { dbs: Default::default(), named: Vec::new() }
    }

    /// The position of named store `id`, or where it would be inserted.
    pub(crate) fn named_position(&self, id: NsId) -> Result<usize, usize> {
        self.named.binary_search_by_key(&id.0, |entry| entry.id.0)
    }

    /// The stores of the cell's rotation order (the eviction and expiry
    /// hands'): databases `0..DEFAULT_DBS`, then the named stores in id order.
    pub(crate) fn positions(&self) -> usize {
        self.dbs.len() + self.named.len()
    }

    /// The named namespace at rotation `position`, if it is one.
    pub(crate) fn named_at(&self, position: usize) -> Option<&NamedStore> {
        self.named.get(position.checked_sub(self.dbs.len())?)
    }

    /// Lend one materialized store with the cell (ADR-0224 D1). `None` when
    /// the store is not materialized.
    pub(crate) fn lend<'a>(
        &'a mut self,
        holds: &'a mut CellHolds,
        lent: Lent,
    ) -> Option<StoreMut<'a>> {
        match lent {
            Lent::Db(db) if db < self.dbs.len() => self.lend_position(holds, db),
            Lent::Db(_) => None,
            Lent::Named(id) => {
                let at = self.named_position(id).ok()?;
                self.lend_position(holds, self.dbs.len() + at)
            }
        }
    }

    /// Lend the materialized store at rotation `position`: the one
    /// splitting body, no allocation and no runtime borrow check.
    pub(crate) fn lend_position<'a>(
        &'a mut self,
        holds: &'a mut CellHolds,
        position: usize,
    ) -> Option<StoreMut<'a>> {
        let dbs_len = self.dbs.len();
        if let Some(at) = position.checked_sub(dbs_len) {
            let (before, rest) = self.named.split_at_mut_checked(at)?;
            let (this, after) = rest.split_first_mut()?;
            let others = OtherArenas { dbs: [&mut self.dbs, &mut []], named: [before, after] };
            return Some(StoreMut { store: this.store.as_mut(), lend: CellLend { holds, others } });
        }
        let (before, rest) = self.dbs.split_at_mut(position);
        let (this, after) = rest.split_first_mut()?;
        let store = this.as_deref_mut()?;
        let others = OtherArenas { dbs: [before, after], named: [&mut self.named, &mut []] };
        Some(StoreMut { store, lend: CellLend { holds, others } })
    }
}

#[cfg(test)]
mod tests {
    use inf_foundation::CellId;
    use inf_foundation::bounded::CapCensus;
    use inf_log::NsId;

    use crate::Keyspace;
    use crate::ns::{NsMode, NsSpec};
    use crate::store::{Lent, StoreConfig};

    fn memory_spec(id: u32, name: &[u8]) -> NsSpec {
        NsSpec {
            id: NsId(id),
            name: name.to_vec(),
            mode: NsMode::Memory,
            fsync: None,
            policy: None,
            maxmemory: None,
            tier: None,
        }
    }

    /// ADR-0224 D1: a lend holds its store and every other materialized
    /// store of the cell, whichever it lends; a named store materialized
    /// before one of lower id is still found by its id (the named stores
    /// are kept in id order), and an unheld lend is `None`.
    #[test]
    fn a_lend_holds_every_other_store_of_its_cell() {
        let mut ks = Keyspace::new(StoreConfig::default());
        let census = CapCensus::new(CellId(0)).0;
        ks.ns_create(memory_spec(18, b"later"), &census).expect("create");
        ks.ns_create(memory_spec(17, b"earlier"), &census).expect("create");
        let _ = ks.ns_store_mut(NsId(18)).expect("registered");
        let _ = ks.ns_store_mut(NsId(17)).expect("registered");
        for db in [0, 3, 15] {
            let _ = ks.db_mut(db);
        }
        for lent in [Lent::Db(0), Lent::Db(3), Lent::Db(15), Lent::Named(NsId(17))] {
            let store = ks.lend(lent).expect("materialized");
            assert_eq!(store.cell().other_stores(), 4, "{lent:?}");
        }
        let named = ks.lend(Lent::Named(NsId(18))).expect("materialized");
        assert_eq!(named.cell().other_stores(), 4);
        assert!(ks.lend(Lent::Db(16)).is_none(), "past the last database");
        assert!(ks.lend(Lent::Named(NsId(19))).is_none(), "not this cell's");
        assert_eq!(ks.ns_store(NsId(17)).map(|s| s.len()), Some(0));
    }
}
