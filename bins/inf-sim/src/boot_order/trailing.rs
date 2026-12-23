//! A boot that ends the log ahead of a loss removes the segments behind it,
//! under no barrier before its own (ADR-0243 D6): a power cut inside that
//! boot keeps any of the removals, and the next boot opens all the same.

use super::*;

/// Where the loss a cut left is.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Loss {
    /// The sealed segment's last frames: the next one's first is behind it.
    AtTheEnd,
    /// A frame of the sealed segment whose later one is there.
    Inside,
}

/// `entry`'s value with the header and the trailer about it: more than the
/// frame's own bytes on both sides.
fn frame_of(disk: &SimDisk, entry: Entry) -> Option<Vec<u8>> {
    const HEADERS: usize = 100;
    let (value, bytes) = (entry.value(), segment(disk, landed_in(disk, entry)?)?);
    let at = bytes.windows(value.len()).position(|window| window == value)?;
    let end = (at + value.len() + HEADERS).min(bytes.len());
    Some(bytes[at.saturating_sub(HEADERS)..end].to_vec())
}

/// A life whose seal was out at a cut that took `loss` and kept the next
/// segment's frame, with the empty segment after it: the boot removes two.
fn cut_with(io_mode: SegmentIoMode, loss: Loss) -> Rig {
    let mut rig = settled(io_mode);
    let (durable, pads): (&[_], _) = match io_mode {
        SegmentIoMode::Buffered => (&[OLD.padded(5_500), LATE.padded(4_000)], [5_500, 650, 380]),
        SegmentIoMode::Direct => (&[OLD], [0; 3]),
    };
    for entry in durable {
        rig.write_landed(*entry);
    }
    rig.until("covered", |rig| rig.uncovered_with_data().is_empty());
    rig.disk.hold_barriers(Some(any_segment));
    let entries = [FILL.padded(pads[0]), MORE.padded(pads[1]), MID.padded(pads[2])];
    let [first, second, last] = entries.map(|entry| rig.write_landed(entry));
    assert_eq!(first, second, "VACUOUS: two frames of the sealed segment");
    assert_eq!(second.next(), last, "VACUOUS: no rotation between them");
    rig.until("a next segment", |rig| rig.segment(last.next()).is_some());
    let kept = [false, loss == Loss::Inside, true];
    let later = frame_of(&rig.disk, entries[1]);
    let of_the_loss = |image: &SimDisk| {
        entries.map(|entry| landed_in(image, entry).is_some()) == kept
            && (loss == Loss::AtTheEnd || frame_of(image, entries[1]) == later)
            && segment(image, last.next()).is_some()
    };
    let image = (0..DRAWS * 32).map(|draw| rig.disk.cut_copy(draw)).find(of_the_loss);
    rig.life = None;
    rig.disk = image.unwrap_or_else(|| panic!("VACUOUS: no cut left {loss:?} in {io_mode:?}"));
    rig.disk.hold_barriers(None);
    rig.calls = rig.disk.call_cursor();
    rig.uncovered.clear();
    rig.log_names.clear();
    rig.record.answered.clear();
    rig.record.lives.push(rig.record.written.len());
    rig
}

/// The boot over that disk, cut at every step. The name it makes again is
/// queued behind the two removals and ahead of the directory's barrier: no
/// cut falls between that barrier and the first new segment.
fn removals_under_cuts(mut rig: Rig) -> Cuts {
    rig.life_under_cuts(&[]);
    let names = std::mem::take(&mut rig.log_names);
    let changes: Vec<LogName> = names.iter().map(|(_, name)| *name).collect();
    let [LogName::Removed(one), LogName::Removed(other), LogName::Made(again), LogName::Synced] =
        changes[..4]
    else {
        panic!("the boot's changes of the log directory: {names:?}")
    };
    assert_eq!((one.min(other), one.max(other)), (again, again.next()), "{names:?}");
    assert!(names[2].0 < names[3].0, "VACUOUS: no cut ahead of the barrier: {names:?}");
    rig.end_of_cuts()
}

#[test]
fn a_cut_inside_a_boot_over_a_gap_is_no_refusal() {
    judged("a boot over a gap", |io_mode| removals_under_cuts(cut_with(io_mode, Loss::AtTheEnd)));
}

#[test]
fn a_cut_inside_a_boot_over_a_hole_is_no_refusal() {
    judged("a boot over a hole", |io_mode| removals_under_cuts(cut_with(io_mode, Loss::Inside)));
}
