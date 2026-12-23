//! The rows' controls (ADR-0243 D2): the same writes in a life that is not
//! killed, and the killed life's with no cut ahead of the boot's barriers.
//! Neither owes the boot's rule anything.

use super::*;

/// One `always` write more, a cut at every step of it and behind it.
fn a_write_under_cuts(mut rig: Rig) -> Cuts {
    rig.cuts = Some(Cuts::default());
    rig.write(NEW);
    rig.settle();
    for _ in 0..STEPS_AFTER {
        rig.step();
    }
    let cuts = rig.cuts.take().expect("cuts armed above");
    assert!(cuts.judged_over > 0, "VACUOUS: no cut fell behind the acknowledgment");
    cuts
}

#[test]
fn a_life_that_is_not_killed_keeps_what_it_acknowledged() {
    judged("no kill", |io_mode| {
        let mut rig = settled(io_mode);
        rig.disk.hold_barriers(Some(any_segment));
        rig.write_landed(OLD);
        assert!(!rig.uncovered_with_data().is_empty(), "VACUOUS: nothing under no barrier");
        rig.disk.hold_barriers(None);
        a_write_under_cuts(rig)
    });
}

#[test]
fn a_cut_behind_the_boots_barriers_takes_nothing_of_the_killed_life() {
    judged("the barriers back", |io_mode| {
        let mut rig = one_segment_left(io_mode);
        rig.boot();
        rig.until("the boot's barriers back", |rig| {
            rig.directory_syncs >= BOOT_DIRECTORIES && rig.uncovered_with_data().is_empty()
        });
        rig.connect();
        let old = |disk: &SimDisk| landed_in(disk, OLD).is_some();
        assert!((0..DRAWS).all(|draw| old(&rig.disk.cut_copy(draw))), "a cut takes the old frame");
        a_write_under_cuts(rig)
    });
}
