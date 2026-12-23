//! A frame lost at a segment's end ends what a boot serves (ADR-0243 D6): the
//! next segment's first frame does not continue the prefix.

use super::*;

/// The cuts kept the later frame without the earlier one, and under
/// `Buffered`, whose frame is of many sectors, both with some of its bytes
/// there and with none.
fn engaged(cuts: &Cuts, io_mode: SegmentIoMode) {
    assert!(cuts.holes > 0, "VACUOUS: no cut kept the next segment's frame alone");
    if io_mode == SegmentIoMode::Buffered {
        assert!(cuts.torn > 0, "VACUOUS: no cut tore the sealed segment's last frame");
        assert!(cuts.holes > cuts.torn, "VACUOUS: no cut took that frame whole");
    }
}

/// A cut inside the life that rotated, its seal's sync still out.
#[test]
fn a_frame_lost_at_a_segments_end_ends_the_prefix() {
    judged("the seal out", |io_mode| {
        let (mut rig, [sealed, _]) = a_seal_out(io_mode);
        let pair = Some(over_a_rotation(&rig, sealed));
        rig.cuts = Some(Cuts { pair, ..Cuts::default() });
        for _ in 0..STEPS_AFTER {
            rig.step();
        }
        let cuts = rig.cuts.take().expect("cuts armed above");
        engaged(&cuts, io_mode);
        cuts
    });
}

/// The same life killed, and the cut in the next one, up to an `always`
/// write's answer and past it.
#[test]
fn a_frame_lost_at_a_segments_end_ends_the_prefix_after_a_kill() {
    judged("the seal out and a kill", |io_mode| {
        let (mut rig, [sealed, _]) = two_segments_left(io_mode);
        let pair = Some(over_a_rotation(&rig, sealed));
        rig.cuts = Some(Cuts { pair, ..Cuts::default() });
        let old = rig.everysec_written();
        rig.life_under_cuts(&old);
        let cuts = rig.end_of_cuts();
        engaged(&cuts, io_mode);
        cuts
    });
}
