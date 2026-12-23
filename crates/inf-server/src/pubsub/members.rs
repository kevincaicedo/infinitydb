//! A name's connections on one cell, ordered by their keys (ADR-0248 D3): what a delivery list and
//! a reserved set hold. What stores them is private to this file, so a member joins, leaves and is
//! found in O(log R), and every walk of them is metered under test.

use std::collections::BTreeSet;

/// The connections of one name, at least one: a name that has none has no entry.
#[derive(Debug)]
pub(super) struct Members<K> {
    stored: Stored<K>,
}

#[derive(Debug)]
enum Stored<K> {
    /// The common name's one connection, in its map's node: no allocation of its own.
    One(K),
    /// Two or more.
    Many(BTreeSet<K>),
}

/// What a connection's leaving did.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[must_use = "a name whose last connection left loses its entry"]
pub(super) enum Left {
    /// The connection was no member: nothing moved.
    Stranger,
    /// Others are left.
    Others,
    /// It was the last one: the caller drops the name's entry, this set with it.
    Nobody,
}

impl<K: Copy + Ord> Members<K> {
    /// A name's first connection.
    pub(super) fn of(conn: K) -> Members<K> {
        Members { stored: Stored::One(conn) }
    }

    /// Whether `conn` entered: `false` where it was a member, which it is once.
    pub(super) fn join(&mut self, conn: K) -> bool {
        match &mut self.stored {
            Stored::One(held) if *held == conn => false,
            Stored::One(held) => {
                self.stored = Stored::Many(BTreeSet::from([*held, conn]));
                true
            }
            Stored::Many(held) => held.insert(conn),
        }
    }

    pub(super) fn leave(&mut self, conn: K) -> Left {
        // Canary: the members are walked to the one that leaves.
        if cfg!(inf_canary_subs_member_scan) {
            core::hint::black_box(self.count(|held| held == conn));
        }
        match &mut self.stored {
            Stored::One(held) if *held == conn => Left::Nobody,
            Stored::One(_) => Left::Stranger,
            Stored::Many(held) => {
                if !held.remove(&conn) {
                    return Left::Stranger;
                }
                // The last two become one: the set's node goes back with the member that left.
                if held.len() == 1
                    && let Some(last) = held.pop_first()
                {
                    self.stored = Stored::One(last);
                }
                Left::Others
            }
        }
    }

    pub(super) fn holds(&self, conn: K) -> bool {
        match &self.stored {
            Stored::One(held) => *held == conn,
            Stored::Many(held) => held.contains(&conn),
        }
    }

    pub(super) fn len(&self) -> usize {
        match &self.stored {
            Stored::One(_) => 1,
            Stored::Many(held) => held.len(),
        }
    }

    /// Calls `visit` on each member in key order: the one walk.
    pub(super) fn each(&self, mut visit: impl FnMut(K)) {
        let mut visit = |conn: K| {
            meter::entry();
            visit(conn);
        };
        match &self.stored {
            Stored::One(conn) => visit(*conn),
            Stored::Many(held) => held.iter().for_each(|conn| visit(*conn)),
        }
    }

    /// How many members `wanted` answers true for, a walk.
    pub(super) fn count(&self, mut wanted: impl FnMut(K) -> bool) -> usize {
        let mut count = 0;
        self.each(|conn| count += usize::from(wanted(conn)));
        count
    }
}

/// A test's meter of the members its thread's walks read; nothing in any other build. Beside the
/// sets and not in them, so an entry keeps its size.
mod meter {
    #[cfg(test)]
    thread_local! {
        static ENTRIES: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    }

    pub(super) fn entry() {
        #[cfg(test)]
        ENTRIES.set(ENTRIES.get() + 1);
    }

    #[cfg(test)]
    pub(super) fn take() -> usize {
        ENTRIES.take()
    }
}

/// The members this thread's walks have read since the last call.
#[cfg(test)]
pub(crate) fn take_member_reads() -> usize {
    meter::take()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Joins and leaves against a plain set, over keys few enough that every size from none to all
    /// recurs: the answers, the length, the order of a walk, and one connection stored inline.
    #[test]
    fn members_are_a_set_of_one_or_more() {
        const KEYS: u32 = 5;
        let mut state = 7_u32;
        let mut below = |limit: u32| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) % limit
        };
        let mut model = BTreeSet::new();
        let mut members: Option<Members<u32>> = None;
        let mut sizes = [0_u32; KEYS as usize + 1];
        for _ in 0..4_000 {
            let conn = below(KEYS);
            if below(2) == 0 {
                let entered = match &mut members {
                    Some(members) => members.join(conn),
                    None => {
                        members = Some(Members::of(conn));
                        true
                    }
                };
                assert_eq!(entered, model.insert(conn));
            } else if let Some(held) = &mut members {
                let left = match (model.remove(&conn), model.is_empty()) {
                    (false, _) => Left::Stranger,
                    (true, false) => Left::Others,
                    (true, true) => Left::Nobody,
                };
                assert_eq!(held.leave(conn), left);
                if left == Left::Nobody {
                    members = None;
                }
            }
            sizes[model.len()] += 1;
            let Some(members) = &members else {
                assert!(model.is_empty());
                continue;
            };
            assert_eq!(members.len(), model.len());
            assert_eq!(matches!(members.stored, Stored::One(_)), model.len() == 1);
            let mut walked = Vec::new();
            members.each(|conn| walked.push(conn));
            assert!(walked.iter().eq(&model), "in key order: {walked:?}");
            assert!((0..KEYS).all(|conn| members.holds(conn) == model.contains(&conn)));
        }
        assert!(sizes.iter().all(|&seen| seen > 0), "every size was reached: {sizes:?}");
    }
}
