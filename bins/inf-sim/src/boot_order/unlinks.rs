//! What a boot removes on the replay's word goes behind the barrier that
//! makes the word durable (ADR-0243 D2).

use super::*;

const BLOB: Entry = Entry::blob("blob");

fn any_extent(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "iblob")
}

/// The log's frames that name `entry`'s key: its `SET`, then its `DEL`.
fn frames_of(disk: &SimDisk, entry: Entry) -> Vec<SegmentId> {
    let key = entry.key.as_bytes();
    let count = |bytes: Vec<u8>| bytes.windows(key.len()).filter(|window| *window == key).count();
    let ids = (0..16).map(SegmentId);
    ids.flat_map(|id| {
        let found = segment(disk, id).map_or(0, count);
        std::iter::repeat_n(id, found)
    })
    .collect()
}

/// The first life, killed with a blob's `DEL` answered and landed under no
/// barrier, the `SET` and its extent durable. The rig, the extent's file and
/// the segment the `DEL` is in.
pub(super) fn a_blob_deleted_in_the_cache(io_mode: SegmentIoMode) -> (Rig, PathBuf, SegmentId) {
    let mut rig = settled_with(io_mode, WITH_BLOBS);
    rig.write(BLOB);
    rig.settle();
    rig.until("the blob durable", |rig| {
        !frames_of(&rig.disk, BLOB).is_empty() && rig.uncovered.is_empty()
    });
    let set = frames_of(&rig.disk, BLOB);
    let extents = rig.disk.names_where(any_extent);
    let [extent] = extents.as_slice() else { panic!("one extent, not {extents:?}") };
    assert!(rig.disk.name_durable(extent), "VACUOUS: the extent's name is not durable");
    rig.disk.hold_barriers(Some(any_segment));
    rig.delete(BLOB);
    rig.settle();
    rig.until("the `DEL` landed", |rig| frames_of(&rig.disk, BLOB).len() > set.len());
    let deleted = *frames_of(&rig.disk, BLOB).last().expect("landed above");
    rig.until("a next segment", |rig| rig.segment(deleted.next()).is_some());
    assert!(rig.disk.names_where(any_extent).contains(extent), "VACUOUS: unlinked by this life");
    let extent = extent.clone();
    rig.kill(&[deleted]);
    (rig, extent, deleted)
}

/// A replayed `DEL` may be in the cache alone, so its extent is unlinked
/// behind the boot's barriers: a cut takes the `DEL` back with the value whole
/// or neither. It is unlinked in the end.
#[test]
fn a_replayed_deaths_extent_goes_behind_the_boots_barriers() {
    judged("the extent", |io_mode| {
        let (mut rig, extent, _) = a_blob_deleted_in_the_cache(io_mode);
        rig.life_under_cuts(&[]);
        rig.until("the extent unlinked", |rig| !rig.disk.names_where(any_extent).contains(&extent));
        rig.end_of_cuts()
    });
}

/// `INFO persistence` while a sync is out: `boot_durable` 0, its milliseconds
/// counting, one segment; then 1, and the milliseconds stand. Once with the
/// run's sync held, and once with the active segment's alone, the last entry.
#[test]
fn the_boots_barriers_show_in_info_until_they_return() {
    shown_while_held(segment_named::<0>);
    shown_while_held(segment_named::<1>);
}

fn shown_while_held(held_file: fn(&Path) -> bool) {
    const HELD_MS: u64 = 50;
    let mut rig = one_segment_left(SegmentIoMode::Buffered);
    assert_eq!(rig.landed_in(OLD), Some(SegmentId(0)), "VACUOUS: the hold's file");
    rig.disk.hold_barriers(Some(held_file));
    let killed = rig.clock.now();
    rig.boot();
    let armed = rig.clock.now();
    while rig.clock.now().saturating_sub(armed) < Nanos(HELD_MS * 1_000_000) {
        rig.step();
    }
    let held = rig.info_number("boot_durable_ms");
    assert!(held >= HELD_MS, "boot_durable_ms reads {held} under a sync held {HELD_MS} ms");
    let since = rig.clock.now().saturating_sub(killed).as_millis();
    assert!(since < rig.clock.now().as_millis(), "VACUOUS: this life began with the clock");
    assert!(held <= since, "boot_durable_ms reads {held}, {since} ms after the kill");
    assert_eq!(rig.info_number("boot_durable"), 0, "a boot sync is out");
    assert_eq!(rig.info_number("boot_run_segments"), 1);
    rig.disk.hold_barriers(None);
    for _ in 0..STEPS_MAX {
        if rig.info_number("boot_durable") == 1 {
            break;
        }
    }
    let stands = rig.info_number("boot_durable_ms");
    assert!(stands >= held, "{stands} after {held}");
    for _ in 0..STEPS_AFTER {
        rig.step();
    }
    assert_eq!(rig.info_number("boot_durable"), 1);
    assert_eq!(rig.info_number("boot_durable_ms"), stands, "it stands from the receipt");
    assert_eq!(rig.info_number("boot_run_segments"), 1);
}
