//! The run's oracle map: what each acknowledged key serves, and the extents
//! that map names, so the early-free check of a reclaimed extent is a lookup
//! and not a scan of every key.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Deref;

/// What a key serves.
#[derive(Clone)]
pub(super) struct Expect {
    pub(super) value: Vec<u8>,
    /// The referenced extent when the value is out of line (M4-S17).
    pub(super) extent: Option<u64>,
}

/// The map reads as itself and is changed through [`insert`](Self::insert)
/// and [`remove`](Self::remove) alone, which keep `extents` with it.
#[derive(Default)]
pub(super) struct Model {
    keys: BTreeMap<Vec<u8>, Expect>,
    /// The extents `keys` names: one key an extent.
    extents: BTreeSet<u64>,
}

impl Deref for Model {
    type Target = BTreeMap<Vec<u8>, Expect>;

    fn deref(&self) -> &Self::Target {
        &self.keys
    }
}

impl Model {
    pub(super) fn insert(&mut self, key: Vec<u8>, expect: Expect) {
        let extent = expect.extent;
        let was = self.keys.insert(key, expect);
        self.forget(was);
        self.extents.extend(extent);
    }

    pub(super) fn remove(&mut self, key: &[u8]) {
        let was = self.keys.remove(key);
        self.forget(was);
    }

    /// Whether a key serves from extent `id`.
    pub(super) fn names_extent(&self, id: u64) -> bool {
        self.extents.contains(&id)
    }

    fn forget(&mut self, was: Option<Expect>) {
        if let Some(extent) = was.and_then(|expect| expect.extent) {
            self.extents.remove(&extent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The extents are the map's after each change: named, renamed, written in
    /// line and removed.
    #[test]
    fn the_extents_are_the_ones_the_map_names() {
        let mut model = Model::default();
        let steps: [(u8, Option<Option<u64>>); 7] = [
            (1, Some(Some(7))),
            (2, Some(Some(8))),
            (1, Some(Some(9))),
            (2, Some(None)),
            (3, Some(Some(8))),
            (1, None),
            (4, None),
        ];
        for (nth, (key, change)) in steps.into_iter().enumerate() {
            match change {
                Some(extent) => model.insert(vec![key], Expect { value: Vec::new(), extent }),
                None => model.remove(&[key]),
            }
            for id in 6..11 {
                let named = model.values().any(|expect| expect.extent == Some(id));
                assert_eq!(model.names_extent(id), named, "step {nth}, extent {id}");
            }
        }
        assert_eq!(model.keys().collect::<Vec<_>>(), [&[2u8][..], &[3]]);
    }
}
