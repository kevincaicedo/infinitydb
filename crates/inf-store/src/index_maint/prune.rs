//! The static path-overlap prune's rule (ADR-0223 D6): an index a
//! single-key path write provably cannot change skips both evaluations of
//! its entries. Conservative by construction: only a proven per-step
//! mismatch prunes, and every ambiguous step overlaps.

use inf_doc::{PathProgram, PathStep};

/// What a path-carrying JSON write does at its path's last step (ADR-0223
/// D6). The command surface's verb table is its one source: no caller of
/// the bracket decides it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WriteClass {
    /// It changes what the path names; no element outside it moves.
    Keeps,
    /// It removes what the path names (`JSON.DEL`, `JSON.FORGET`): an
    /// array's later elements move down one.
    Removes,
}

/// A write's path and its class: what the static prune reads.
#[derive(Clone, Debug)]
pub struct PathMutation {
    pub program: PathProgram,
    pub class: WriteClass,
}

/// Whether `mutation` provably leaves every value `index` names as it was
/// (ADR-0223 D6). Two names differ at a step; two indexes only within one
/// sign, since a negative one counts from the end, and only where the write
/// does not remove the element its own last step names, since a removal
/// moves the elements after it. `Wild`, `Other`, mixed step kinds and either
/// chain ending all mean "may overlap".
pub(crate) fn programs_disjoint(mutation: &PathMutation, index: &PathProgram) -> bool {
    let mut m = mutation.program.steps().peekable();
    let mut i = index.steps();
    loop {
        let (Some(ms), Some(is)) = (m.next(), i.next()) else {
            // A chain ended: prefix relationship — overlap.
            return false;
        };
        match (ms, is) {
            (PathStep::Child(a), PathStep::Child(b)) if a != b => return true,
            (PathStep::Index(a), PathStep::Index(b)) if a != b => {
                let one_sign = (a < 0) == (b < 0);
                let shifts = mutation.class == WriteClass::Removes && m.peek().is_none();
                // The plant: unequal indexes name unequal elements, whatever
                // their signs and the verb.
                if (one_sign && !shifts) || cfg!(inf_canary_prune_index_sign) {
                    return true;
                }
            }
            (PathStep::Other, _) | (_, PathStep::Other) => return false,
            // Equal steps, wildcards, mixed kinds, and indexes that may name
            // one element: keep walking.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PathMutation, WriteClass, programs_disjoint};
    use inf_doc::path::compile;

    fn prunes(mutation: &str, class: WriteClass, index: &str) -> bool {
        let program = compile(mutation.as_bytes()).expect("valid path");
        let index = compile(index.as_bytes()).expect("valid path");
        programs_disjoint(&PathMutation { program, class }, &index)
    }

    /// The rule case by case: claiming disjoint where a write can touch the
    /// indexed path is a wrong result, so the conservative side of every case
    /// is pinned, for both classes.
    #[test]
    fn prune_disjointness_is_conservative() {
        let disjoint = [
            ("$.a", "$.b"),
            ("$.a.b", "$.a.c"),
            ("$.items[2].price", "$.items[3].price"),
            ("$.a[-1].b", "$.a[-2].b"),
            ("$.a[-1].x", "$.a[5].y"),
            // Mismatch decided before the chains diverge in length.
            ("$.a.b.c", "$.b"),
        ];
        for (mutation, index) in disjoint {
            for class in [WriteClass::Keeps, WriteClass::Removes] {
                assert!(prunes(mutation, class, index), "{mutation} vs {index} must prune");
            }
        }
        // A removal at its last index step moves the elements after it.
        for (mutation, index) in [("$.a[0]", "$.a[1]"), ("$.a[3]", "$.a[5].x"), ("$[-2]", "$[-3]")]
        {
            assert!(prunes(mutation, WriteClass::Keeps, index), "{mutation} vs {index}");
            let removed = prunes(mutation, WriteClass::Removes, index);
            assert!(!removed, "a removal at {mutation} vs {index} must NOT prune");
        }
        let overlapping = [
            // A negative index counts from the end.
            ("$.a[-1]", "$.a[5]"),
            ("$.a[0].x", "$.a[-1].x"),
            ("$.a", "$.a"),
            // Prefix relationships in both directions.
            ("$.a", "$.a.b"),
            ("$.a.b", "$.a"),
            // Wildcards may match anything at their position.
            ("$.tags[3]", "$.tags[*]"),
            ("$.a[*].x", "$.a[0].x"),
            // Outside-fence mutation selectors are `Other` ⇒ overlap.
            ("$..price", "$.price"),
            ("$.a[1:3]", "$.a[0]"),
            ("$['a','b']", "$.a"),
            // Mixed step kinds stay conservative.
            ("$.a[0]", "$.a.b"),
            // Root mutation (no steps) is a prefix of everything.
            ("$", "$.price"),
        ];
        for (mutation, index) in overlapping {
            for class in [WriteClass::Keeps, WriteClass::Removes] {
                assert!(!prunes(mutation, class, index), "{mutation} vs {index} must NOT prune");
            }
        }
    }
}
