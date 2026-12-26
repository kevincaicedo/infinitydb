//! A segment sealed with no byte in it: a life that resumes in the empty next
//! segment of an older one, its zero-fill lost to a cut, rotates off it at its
//! first frame, onto the pre-zeroed one behind it (ADR-0086 D4). The seal's
//! barrier covers what the log held, and not the empty segment's start.

use inf_log::FRAME_ALIGN;
use inf_log::fs::{SegmentFile, SegmentFs};

use super::*;
use crate::durable::false_loss_claim;

/// The segment the second life resumes in, sealed empty, and the next.
const EMPTY: SegmentId = SegmentId(2);
const ROTATED_ONTO: SegmentId = SegmentId(3);

/// The first life cut with its next segment named and its zero-fill under no
/// barrier, and the second at rest: its boot's barriers back, the segment
/// behind the empty one pre-zeroed.
fn resumed_in_a_sparse_segment() -> Rig {
    let mut rig = Rig::new(0x5400, SegmentIoMode::Direct, LOG);
    rig.write(BASE);
    rig.settle();
    rig.until("at rest", |rig| rig.segment(SegmentId(1)).is_some() && rig.uncovered.is_empty());
    rig.write(WARM);
    rig.settle();
    rig.until("the next segment's zero-fill", |rig| rig.uncovered.contains(&EMPTY));
    assert_eq!(rig.landed_in(WARM), Some(SegmentId(1)), "VACUOUS: no rotation in the first life");
    let named = |image: &SimDisk| segment(image, EMPTY).is_some();
    let image = (0..DRAWS).map(|draw| rig.disk.cut_copy(draw)).find(named);
    rig.cut_to(image.expect("VACUOUS: no cut kept the next segment's name"));
    rig.boot();
    rig.connect();
    rig.settle();
    rig.until("the zero-fill", |rig| rig.uncovered.contains(&ROTATED_ONTO));
    rig.until("the zero-fill's barrier", |rig| rig.uncovered.is_empty());
    rig.until_boot_durable();
    rig
}

/// A cut that takes the first frame behind the empty segment and keeps the
/// second took nothing a barrier covered, so the next boot opens.
#[test]
fn a_cut_behind_a_segment_sealed_empty_is_no_refusal() {
    let mut rig = resumed_in_a_sparse_segment();
    rig.disk.hold_barriers(Some(segment_named::<3>));
    assert_eq!(rig.write_landed(MID), ROTATED_ONTO, "VACUOUS: no rotation at the first frame");
    // The seal's barrier folds, and the frame's own is out.
    for _ in 0..STEPS_AFTER {
        rig.step();
    }
    assert_eq!(rig.write_landed(LATE), ROTATED_ONTO, "VACUOUS: two segments");
    let empty = rig.segment(EMPTY).is_some_and(|bytes| bytes.iter().all(|b| *b == 0));
    assert!(empty, "VACUOUS: the resumed segment was sealed with a frame");
    rig.cuts = Some(Cuts { pair: Some((MID, LATE)), ..Cuts::default() });
    rig.step();
    let cuts = rig.cuts.take().expect("cuts armed above");
    assert!(cuts.holes > 0, "VACUOUS: no cut kept the second frame and not the first");
    assert!(cuts.red.is_empty(), "{}", cuts.red[0]);
}

/// The other direction: a frame behind the empty segment attests what a
/// barrier did cover, on both sides of that segment. A disk that lost one of
/// those frames is refused, and the same disk whole is opened.
#[test]
fn a_covered_frame_lost_beside_a_segment_sealed_empty_is_refused() {
    let mut rig = resumed_in_a_sparse_segment();
    assert_eq!(rig.write_landed(MID), ROTATED_ONTO, "VACUOUS: no rotation at the first frame");
    rig.until("the first frame's barrier", |rig| rig.uncovered.is_empty());
    assert_eq!(rig.write_landed(LATE), ROTATED_ONTO, "VACUOUS: two segments");
    let kept = |image: &SimDisk| landed_in(image, LATE).is_some();
    let draw = (0..DRAWS).find(|draw| kept(&rig.disk.cut_copy(*draw)));
    let draw = draw.expect("VACUOUS: no cut kept the frame that attests");
    let boot = |lost: Option<Entry>| {
        let image = rig.disk.cut_copy(draw);
        if let Some(entry) = lost {
            lose_the_frame_of(&image, entry);
        }
        read_after_cut(&rig.scenario, &image, rig.clock.now(), &rig.record)
    };
    let read = boot(None).expect("the disk that lost nothing opens");
    assert_eq!(read[MID.key], bulk(&MID.value()), "VACUOUS: the first frame is not read back");
    for lost in [WARM, MID] {
        let refused = boot(Some(lost)).map(|read| read[LATE.key].escape_ascii().to_string());
        let refused = refused.expect_err("LOSS SERVED: a covered frame is gone");
        assert!(false_loss_claim(&refused).is_some(), "{}: {refused}", lost.key);
    }
}

/// Zeroes the block `entry`'s frame begins, as a disk that lied about a
/// barrier leaves it.
fn lose_the_frame_of(image: &SimDisk, entry: Entry) {
    let id = landed_in(image, entry).expect("VACUOUS: the frame is not on the image");
    let bytes = segment(image, id).expect("the segment landed_in named");
    let value = entry.value();
    let at = bytes.windows(value.len()).position(|window| window == value).expect("landed above");
    let block = at - at % FRAME_ALIGN as usize;
    let path = Path::new(DATA_DIR).join("shard-0/log").join(segment_file_name(id));
    let mut file = image.open_write(&path).expect("the segment's file");
    file.write_at(block as u64, &[0; FRAME_ALIGN as usize]).expect("a write of the image");
}
