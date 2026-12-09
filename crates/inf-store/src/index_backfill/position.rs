//! Where an index walk resumes (ADR-0223 A1 rule 2): the reverse-binary group
//! cursor and the full hash of the last unit passed in that group. A unit is
//! the documents of one hash, passed whole; only [`walk_unit`] makes the value
//! that moves the position, once each of its members is measured or reaped.
//!
//! What is at or behind the position is whole in the walking index's tree,
//! whatever the table did: a write keeps it by its diff, a doubling splits a
//! group into two visited one after the other, and a `FLUSH*` empties the
//! trees with the documents. So the position names no slot and no stamp.

use crate::store::next_rev_cursor;

/// The full hash of a unit passed whole: made by [`walk_unit`] alone.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct DocPassed(u64);

/// A walk's position: its group cursor and the last hash passed in it.
#[derive(Debug, Default)]
pub(crate) struct WalkPosition {
    group: u64,
    passed: Option<DocPassed>,
}

impl WalkPosition {
    /// The home group to read, masked by the table it is read of: a `FLUSH*`
    /// may have replaced the table by a smaller one.
    pub(crate) fn group(&self, mask: u64) -> u64 {
        // The plant: the group is read unmasked.
        if cfg!(inf_canary_walk_position_unmasked) {
            return self.group;
        }
        self.group & mask
    }

    /// Whether a document of `hash` in the group is at or behind the position.
    pub(crate) fn behind(&self, hash: u64) -> bool {
        self.passed.is_some_and(|DocPassed(passed)| hash <= passed)
    }

    /// A unit passed whole: the position names its hash.
    pub(crate) fn advance(&mut self, passed: DocPassed) {
        debug_assert!(!self.behind(passed.0), "a walk's position moves forward in its group");
        // The plant: the hash is not kept, so a slice cut inside a group
        // walks it again from its start.
        if !cfg!(inf_canary_walk_group_restarts) {
            self.passed = Some(passed);
        }
    }

    /// The group ended: the cursor steps and the hash goes with it. `true`
    /// once the cursor wrapped: the walk passed every group.
    pub(crate) fn next_group(&mut self, mask: u64) -> bool {
        self.group = next_rev_cursor(self.group & mask, mask);
        self.passed = None;
        self.group == 0
    }
}

/// How one member of a unit ended.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum MemberEnd {
    /// A document measured whole.
    Measured,
    /// An expired record reaped.
    Reaped,
    /// A record no index holds (a string) passed over.
    Skipped,
    /// The walking index is no longer walking: its own stop, a reap's hook.
    Stopped,
    /// A kept index stopped at the document and is struck from the walk:
    /// the document is not passed (ADR-0223 D18).
    Struck,
}

/// How a unit ended.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum UnitEnd {
    Stopped,
    /// A member struck a kept index: the unit is walked again.
    Struck,
    Passed(DocPassed),
}

/// How a slice ended, in this precedence (ADR-0223 A1 rule 3).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum SliceEnd {
    /// The walking index is not walking under its token: it parked.
    Stopped,
    /// A kept index was struck at a unit: the position is unmoved, and the
    /// unit is walked again without it (ADR-0223 D18).
    Struck,
    /// The cursor wrapped: the walk passed every unit of every group.
    Wrapped,
    /// A budget of the tick is spent; the position is where it resumes.
    Budget,
}

/// Walks one unit, the `members` of one `hash`, each by `walk`: passed once
/// every member is measured, reaped or skipped; a strike passes nothing.
pub(crate) fn walk_unit<A>(
    hash: u64,
    members: impl IntoIterator<Item = A>,
    mut walk: impl FnMut(A) -> MemberEnd,
) -> UnitEnd {
    for member in members {
        match walk(member) {
            MemberEnd::Stopped => return UnitEnd::Stopped,
            // The plant: the struck document counts as passed.
            MemberEnd::Struck if cfg!(inf_canary_strike_advances) => {}
            MemberEnd::Struck => return UnitEnd::Struck,
            // The plant: a reap ends its unit, and the live member after it
            // is behind the position.
            MemberEnd::Reaped if cfg!(inf_canary_walk_reap_ends_unit) => break,
            MemberEnd::Measured | MemberEnd::Reaped | MemberEnd::Skipped => {}
        }
    }
    UnitEnd::Passed(DocPassed(hash))
}

#[cfg(test)]
mod tests {
    use super::{MemberEnd, UnitEnd, WalkPosition, walk_unit};

    #[test]
    fn a_position_moves_by_a_unit_passed_whole_and_clears_at_its_group_end() {
        let mut position = WalkPosition::default();
        let ends = [MemberEnd::Measured, MemberEnd::Reaped];
        let UnitEnd::Passed(passed) = walk_unit(7, ends, |end| end) else {
            panic!("a unit measured and reaped is passed")
        };
        position.advance(passed);
        assert!(position.behind(7) && position.behind(3) && !position.behind(8));
        let stopped = walk_unit(9, [MemberEnd::Measured, MemberEnd::Stopped], |end| end);
        assert_eq!(stopped, UnitEnd::Stopped, "a stop passes nothing");
        let struck = walk_unit(9, [MemberEnd::Measured, MemberEnd::Struck], |end| end);
        assert_eq!(struck, UnitEnd::Struck, "a strike passes nothing");
        assert!(!position.next_group(7), "group 0 steps to 4 of 8");
        assert_eq!(position.group(7), 4);
        assert!(!position.behind(0), "the hash goes with its group");
        assert_eq!(position.group(3), 0, "a smaller table's group is masked");
    }
}
