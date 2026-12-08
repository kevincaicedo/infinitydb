//! What a stop does, one total function (ADR-0223 D15, D17, D18): the site
//! the evaluation ran at, the stopping index's role in the measuring order, why it
//! stopped and how many keys the write set holds decide the consequence.
//! No caller decides one: every stop of a measured state is answered here.

use super::meter::EvalStop;
use super::{IdxMaintRefusal, StopCause};

/// Where an evaluation of a document state runs.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Site {
    /// Step 1's pre-images, both passes.
    Step1,
    /// Step 4's `prospect`, at the namespace's B.
    Prospect,
    /// Step 4's `admit_in_place`, on the ceiling.
    InPlace,
    /// A document a walk measures.
    Walk,
    /// A death's hook, an alias member in it included.
    Hook,
    /// A commit-half evaluation, an alias member in it included.
    CommitHalf,
    /// A replayed record, any half.
    Replay,
    /// A `RENAME`'s count of the moved state for the bracket's first build
    /// (ADR-0227 D15's move): the holders, the kept that wait, the build.
    Move,
}

/// An index's role in a plan, in the order an insert half measures them
/// (ADR-0223 D15).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// A converged index; in a replay a loaded one.
    Holder,
    /// A kept index that builds.
    KeptBuilding,
    /// A kept index that neither holds nor builds: counted.
    KeptCounted,
    /// The building index that is not kept.
    Building,
}

/// A stop's consequence; `c` is the cause a park, a note or a degrade
/// carries.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The command is refused, nothing changed: D14's cause.
    Refuse(IdxMaintRefusal),
    /// The in-place lane declines: `prospect` measures anew at B.
    Decline,
    /// The index degrades (a holder's vetoed); at step 1, the sweep.
    Degrade(StopCause),
    /// The index is noted: it leaves its bracket, and the bracket's end
    /// parks it if a key changed.
    Note(StopCause),
    /// The index parks now; in a walk, the walking one.
    Park(StopCause),
    /// The kept index is struck from the walk.
    Strike,
    /// Every loaded tree is discarded and the record applies.
    DiscardLoaded,
    /// A move's count ends: nothing is refused and nothing noted, since the
    /// holders hold the moved state already (ADR-0227 D15's move, rule 3).
    Stand,
    /// A kept index that waits is left out of a move's count, the meter and
    /// the sums back where they stood before it, no bit taken (rule 4).
    Skip,
}

/// The consequence of `stop` at `site` for an index of `role`, in a write
/// set of `keys` keys (`DEL a a` is two).
pub(crate) fn verdict(site: Site, role: Role, stop: EvalStop, keys: usize) -> Verdict {
    let cause = stop.cause();
    match (site, role) {
        // A holder's spent removal meter sweeps; its caps refuse (ADR-0223 D15). The
        // plant: every holder stop at step 1 sweeps, a match cap's too.
        (Site::Step1, Role::Holder)
            if stop == EvalStop::Meter || cfg!(inf_canary_match_cap_sweeps) =>
        {
            Verdict::Degrade(StopCause::Sweep)
        }
        (Site::Step1 | Site::Prospect, Role::Holder)
        | (Site::Prospect, Role::KeptBuilding | Role::KeptCounted) => {
            Verdict::Refuse(stop.refusal())
        }
        (Site::Step1, Role::KeptBuilding) if bracket_stop(stop, keys) => {
            Verdict::Refuse(stop.refusal())
        }
        (Site::Step1, Role::KeptBuilding) => Verdict::Note(cause),
        // The plant: a building index's stop in place declines to B.
        (Site::InPlace, Role::Building) if cfg!(inf_canary_patch_stop_declines) => Verdict::Decline,
        // The plant: a building index's shortage refuses the write.
        (Site::Step1 | Site::Prospect | Site::InPlace, Role::Building)
            if cfg!(inf_canary_building_shortage_refuses) && cause == StopCause::Shortage =>
        {
            Verdict::Refuse(stop.refusal())
        }
        // The plant: a building index's stop at step 1 is the set's, the sweep.
        (Site::Step1, Role::Building) if cfg!(inf_canary_building_stop_is_the_set) => {
            Verdict::Degrade(StopCause::Sweep)
        }
        // The plant: a building index's stop at step 1 refuses the write.
        (Site::Step1, Role::Building) if cfg!(inf_canary_del_refused_for_building) => {
            Verdict::Refuse(stop.refusal())
        }
        (Site::Step1 | Site::Prospect | Site::InPlace, Role::Building) => Verdict::Note(cause),
        (Site::InPlace, Role::Holder | Role::KeptBuilding | Role::KeptCounted) => Verdict::Decline,
        // A holder's stop in a walk parks the walking index, never the holder.
        (Site::Walk, Role::Holder) => Verdict::Park(StopCause::OwnMeasure),
        // The one index of a store that builds is the walking one.
        (Site::Walk | Site::Hook | Site::CommitHalf, Role::KeptBuilding | Role::Building) => {
            Verdict::Park(cause)
        }
        // The plant: a kept index's stop parks the walking one, as a holder's.
        (Site::Walk, Role::KeptCounted) if cfg!(inf_canary_walk_parks_for_kept) => {
            Verdict::Park(StopCause::OwnMeasure)
        }
        (Site::Walk, Role::KeptCounted) => Verdict::Strike,
        // A holder's own stop at the hook is its cause: a cap's its own measure,
        // its death scratch's a shortage, which leaves *kept* (ADR-0223 D18).
        // The caller degrades each holder after a spent meter's with `Sweep`.
        (Site::Hook, Role::Holder) => Verdict::Degrade(cause),
        (Site::CommitHalf, Role::Holder) => Verdict::Degrade(StopCause::Sweep),
        (Site::Replay, Role::Holder) => Verdict::DiscardLoaded,
        // A move's count (ADR-0227 D15's move): a holder's stop ends it, a
        // waiting kept one's is left out, the build's is its note. The plants:
        // a held role's stop refuses the move, or notes the build; a kept
        // one's ends the count.
        (Site::Move, Role::Holder | Role::KeptCounted) if cfg!(inf_canary_move_refuses_held) => {
            Verdict::Refuse(stop.refusal())
        }
        (Site::Move, Role::Holder | Role::KeptCounted) if cfg!(inf_canary_move_notes_past_held) => {
            Verdict::Note(cause)
        }
        (Site::Move, Role::Holder) => Verdict::Stand,
        (Site::Move, Role::KeptCounted) if cfg!(inf_canary_move_kept_stop_ends) => Verdict::Stand,
        (Site::Move, Role::KeptCounted) => Verdict::Skip,
        (Site::Move, Role::Building) => Verdict::Note(cause),
        // A kept builder takes no count: its `old` run is staged with the
        // holders' (rule 5).
        (Site::Step1 | Site::Hook | Site::CommitHalf, Role::KeptCounted)
        | (Site::Replay, Role::KeptBuilding | Role::KeptCounted | Role::Building)
        | (Site::Move, Role::KeptBuilding) => unplanned(site, role, cause),
    }
}

/// A kept builder's stop that is the bracket's, not its own key's: a cap's
/// sum over several keys, or the scratch's memory (ADR-0223 D18).
fn bracket_stop(stop: EvalStop, keys: usize) -> bool {
    // The plants: a sum over several keys is the kept builder's own, or a
    // sum over one key is the bracket's.
    let several = if cfg!(inf_canary_kept_caps_one_key) { 1 } else { 2 };
    match stop {
        EvalStop::EntrySum | EvalStop::KeySum if cfg!(inf_canary_kept_noted_on_sums) => false,
        EvalStop::EntrySum | EvalStop::KeySum => keys >= several,
        EvalStop::Scratch | EvalStop::Ids | EvalStop::Capacity => true,
        EvalStop::Meter | EvalStop::MatchCap => false,
    }
}

/// A role no plan of `site` yields. Parking is the one answer that serves
/// no stale entry, refuses nothing and stops no other index.
fn unplanned(site: Site, role: Role, cause: StopCause) -> Verdict {
    debug_assert!(false, "no plan of {site:?} measures a {role:?} index");
    Verdict::Park(cause)
}

#[cfg(test)]
mod tests {
    use super::{EvalStop, IdxMaintRefusal, Role, Site, StopCause, Verdict, verdict};

    const STOPS: [EvalStop; 7] = [
        EvalStop::Meter,
        EvalStop::MatchCap,
        EvalStop::EntrySum,
        EvalStop::KeySum,
        EvalStop::Scratch,
        EvalStop::Ids,
        EvalStop::Capacity,
    ];

    fn refused(stop: EvalStop) -> Verdict {
        Verdict::Refuse(match stop {
            EvalStop::Meter | EvalStop::MatchCap | EvalStop::EntrySum | EvalStop::KeySum => {
                IdxMaintRefusal::EntryFlood
            }
            EvalStop::Scratch | EvalStop::Capacity => IdxMaintRefusal::ReserveMemory,
            EvalStop::Ids => IdxMaintRefusal::ReserveIds,
        })
    }

    fn cause(stop: EvalStop) -> StopCause {
        match stop {
            EvalStop::Meter | EvalStop::MatchCap | EvalStop::EntrySum | EvalStop::KeySum => {
                StopCause::OwnMeasure
            }
            EvalStop::Scratch | EvalStop::Ids | EvalStop::Capacity => StopCause::Shortage,
        }
    }

    /// Every planned cell of the stop table (ADR-0223 D15, D17, D18), each stop
    /// and both write-set sizes, against the table read independently here.
    #[test]
    fn every_planned_cell_answers_the_table() {
        for stop in STOPS {
            for keys in [1, 2] {
                let at = |site, role| verdict(site, role, stop, keys);
                let holder_step1 = if stop == EvalStop::Meter {
                    Verdict::Degrade(StopCause::Sweep)
                } else {
                    refused(stop)
                };
                assert_eq!(at(Site::Step1, Role::Holder), holder_step1, "{stop:?}");
                let own_key = matches!(stop, EvalStop::Meter | EvalStop::MatchCap)
                    || keys == 1 && matches!(stop, EvalStop::EntrySum | EvalStop::KeySum);
                let kept_step1 = if own_key { Verdict::Note(cause(stop)) } else { refused(stop) };
                assert_eq!(at(Site::Step1, Role::KeptBuilding), kept_step1, "{stop:?} {keys}");
                assert_eq!(at(Site::Step1, Role::Building), Verdict::Note(cause(stop)));
                for role in [Role::Holder, Role::KeptBuilding, Role::KeptCounted] {
                    assert_eq!(at(Site::Prospect, role), refused(stop), "{role:?} {stop:?}");
                    assert_eq!(at(Site::InPlace, role), Verdict::Decline, "{role:?} {stop:?}");
                }
                assert_eq!(at(Site::Prospect, Role::Building), Verdict::Note(cause(stop)));
                assert_eq!(at(Site::InPlace, Role::Building), Verdict::Note(cause(stop)));
                assert_eq!(at(Site::Walk, Role::Holder), Verdict::Park(StopCause::OwnMeasure));
                assert_eq!(at(Site::Walk, Role::KeptBuilding), Verdict::Park(cause(stop)));
                assert_eq!(at(Site::Walk, Role::KeptCounted), Verdict::Strike);
                assert_eq!(at(Site::Walk, Role::Building), Verdict::Park(cause(stop)));
                assert_eq!(at(Site::Hook, Role::Holder), Verdict::Degrade(cause(stop)), "{stop:?}");
                assert_eq!(at(Site::CommitHalf, Role::Holder), Verdict::Degrade(StopCause::Sweep));
                for site in [Site::Hook, Site::CommitHalf] {
                    for role in [Role::KeptBuilding, Role::Building] {
                        assert_eq!(at(site, role), Verdict::Park(cause(stop)), "{site:?}");
                    }
                }
                assert_eq!(at(Site::Replay, Role::Holder), Verdict::DiscardLoaded);
                assert_eq!(at(Site::Move, Role::Holder), Verdict::Stand, "{stop:?}");
                assert_eq!(at(Site::Move, Role::KeptCounted), Verdict::Skip, "{stop:?}");
                assert_eq!(at(Site::Move, Role::Building), Verdict::Note(cause(stop)));
            }
        }
    }

    /// A cell no plan reaches is a defect: asserted in a debug build.
    #[test]
    #[should_panic(expected = "no plan of Replay measures a Building index")]
    fn an_unplanned_cell_is_asserted() {
        let _ = verdict(Site::Replay, Role::Building, EvalStop::Meter, 1);
    }
}
