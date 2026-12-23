//! Three orders a boot of this build still gets wrong, each red until the
//! boot that opens by one root closes it (ADR-0225 D4, D5): a unit's rename, a
//! dead life's epoch, and a sync the kernel answers over clean pages.

use inf_log::fs::sim::DeviceFault;
use inf_log::fs::{SegmentFile, SegmentFs};

use super::*;

/// The unit a cell's boot reads, and the directory it stands in.
fn manifest() -> PathBuf {
    Path::new(DATA_DIR).join("shard-0").join(inf_log::manifest::MANIFEST_FILE)
}

/// One `INF.CKPT`, stepped until the unit's name reads other bytes than
/// before. The bytes it replaced.
fn checkpoint_renamed(rig: &mut Rig) -> Option<Vec<u8>> {
    let before = rig.disk.contents(&manifest());
    let life = rig.life.as_mut().expect("a live node");
    let mut admin = MiniClient::connect(&mut life.node, 0);
    admin.send(&mut life.node, &[b"INF.CKPT"]);
    rig.until("a checkpoint's rename", |rig| rig.disk.contents(&manifest()) != before);
    before
}

/// A kill between a checkpoint's rename and its directory's barrier. The next
/// boot reads the new unit and removes what only the old one names; a cut then
/// takes the rename back.
#[test]
#[ignore = "red until ARCH-N1.1-S1-open: a boot's unlinks wait for the unit it read to be durable"]
fn a_unit_a_cut_brings_back_has_its_files() {
    judged_alone("a unit's rename", |io_mode| {
        let mut rig = settled(io_mode);
        checkpoint_renamed(&mut rig);
        rig.until("the first unit durable", |rig| rig.disk.name_durable(&manifest()));
        for _ in 0..STEPS_AFTER {
            rig.step();
        }
        rig.write(NEW);
        rig.settle();
        let old = checkpoint_renamed(&mut rig);
        rig.kill(&[]);
        rig.begin();
        let (mut engaged, mut red) = (0, Vec::new());
        let mut seen = BTreeSet::new();
        for step in 0..STEPS_AFTER {
            rig.step();
            for draw in 0..DRAWS {
                let image = rig.disk.cut_copy(draw);
                if image.contents(&manifest()) != old || !seen.insert(image.image_digest()) {
                    continue;
                }
                engaged += 1;
                let read = read_after_cut(&rig.scenario, &image, rig.clock.now(), &rig.record);
                red.extend(read.err().map(|err| format!("step {step} draw {draw}: {err}")));
            }
        }
        (engaged, red)
    });
}

/// A dead life's segment whose sync failed and stopped it: the kernel marked
/// the pages clean, so the next boot's sync of them answers `Ok` and writes
/// nothing, and the life acknowledges over them.
#[test]
#[ignore = "red until ARCH-N1.1-S1-open: a boot writes again what no stamp attests, and syncs that"]
fn a_sync_over_pages_marked_clean_is_no_barrier() {
    judged("a failed sync's pages", |io_mode| {
        let rig = one_segment_left(io_mode);
        let segment = rig.landed_in(OLD).expect("landed ahead of the kill");
        let path = Path::new(DATA_DIR).join("shard-0/log").join(segment_file_name(segment));
        rig.disk.inject(&path, DeviceFault::SyncEioClean, 1).expect("the segment's name");
        let mut file = rig.disk.open_write(&path).expect("the segment's file");
        let failed = file.sync_data().expect_err("the fault");
        assert_eq!(failed.raw_os_error(), Some(5));
        drop(file);
        rig.boot_under_cuts(&[OLD])
    });
}

/// Life 2 fills a segment and rotates with every barrier held; a cut keeps the
/// next segment's frame alone. The boot after it removes that segment and the
/// one behind it and is killed; the next takes life 2's epoch, writes as many
/// frames as were lost, and is cut: the removals go back, and life 2's frame
/// continues a log it was never of. One kill, and no write but `everysec`.
fn a_dead_lifes_epoch_again(seed: u64, steps_between: u32) -> Option<(u32, Vec<String>)> {
    const AGAIN: [Entry; 3] =
        [Entry::everysec("c-one"), Entry::everysec("c-two"), Entry::everysec("c-three")];
    let mut rig = settled_at(seed, SegmentIoMode::Buffered, LOG);
    rig.kill(&[]);
    rig.boot();
    rig.connect();
    rig.settle();
    rig.until("past the barriers", |rig| rig.directory_syncs > BOOT_DIRECTORIES);
    for _ in 0..STEPS_AFTER {
        rig.step();
    }
    rig.disk.hold_barriers(Some(any_segment));
    let entries = [OLD.padded(5_500), FILL.padded(5_500), MORE.padded(4_900), MID.padded(380)];
    let landed = entries.map(|entry| rig.write_landed(entry));
    let lost = landed.iter().filter(|id| **id == landed[0]).count();
    assert_eq!(landed[lost], landed[0].next(), "VACUOUS: no rotation");
    let warm = rig.landed_in(WARM).expect("durable");
    assert_eq!(warm.next(), landed[0], "VACUOUS: life 2 resumed elsewhere");
    let of_the_loss = |image: &SimDisk| {
        entries[..lost].iter().all(|entry| landed_in(image, *entry).is_none())
            && landed_in(image, entries[lost]).is_some()
    };
    let image = (0..4_096).map(|draw| rig.disk.cut_copy(draw)).find(of_the_loss)?;
    rig.life = None;
    rig.disk = image;
    rig.disk.hold_barriers(None);
    rig.calls = rig.disk.call_cursor();
    rig.uncovered.clear();
    rig.log_names.clear();
    rig.record.answered.clear();
    rig.begin();
    let removed = |(_, name): &&(_, LogName)| matches!(name, LogName::Removed(_));
    rig.until("removed", |rig| rig.log_names.iter().filter(removed).count() >= 2);
    if rig.log_names.iter().any(|(_, name)| *name == LogName::Synced) {
        return None;
    }
    rig.life = None;
    rig.boot();
    rig.connect();
    for entry in AGAIN {
        rig.write(entry);
        for _ in 0..steps_between {
            rig.step();
        }
    }
    let (mut engaged, mut red) = (0, Vec::new());
    let mut seen = BTreeSet::new();
    for step in 0..STEPS_AFTER * 2 {
        rig.step();
        if !AGAIN.iter().all(|entry| rig.landed_in(*entry) == Some(warm)) {
            continue;
        }
        for draw in 0..DRAWS * 16 {
            let image = rig.disk.cut_copy(draw);
            let ghost = entries[lost];
            if landed_in(&image, ghost).is_none() || !seen.insert(image.image_digest()) {
                continue;
            }
            engaged += 1;
            let at = format!("seed {seed} step {step} draw {draw}");
            match read_after_cut(&rig.scenario, &image, rig.clock.now(), &rig.record) {
                Err(err) => red.push(format!("{at}: BOOT REFUSED {err}")),
                Ok(read) if read[ghost.key] == b"$-1\r\n" => {}
                Ok(_) => red.push(format!("{at}: a discarded life's {} is served", ghost.key)),
            }
        }
    }
    Some((engaged, red))
}

#[test]
#[ignore = "red until ARCH-N1.1-S1-open: a boot's first frame stands behind the end it kept"]
fn a_discarded_lifes_epoch_is_not_taken_again() {
    // Seed 61 reaches the fault at its third step.
    let legs = [(61, 1), (61, 2)];
    let (mut engaged, mut red) = (0, Vec::new());
    for (images, reds) in
        legs.into_iter().filter_map(|(seed, steps)| a_dead_lifes_epoch_again(seed, steps))
    {
        engaged += images;
        red.extend(reds);
    }
    assert!(engaged > 0, "VACUOUS: no cut brought the discarded life's segment back");
    assert!(red.is_empty(), "{} of {engaged} images: {:?}", red.len(), red.first());
}

/// Runs a leg in both I/O classes and fails with its first red.
fn judged_alone(name: &str, leg: impl Fn(SegmentIoMode) -> (u32, Vec<String>)) {
    for io_mode in [SegmentIoMode::Buffered, SegmentIoMode::Direct] {
        let (engaged, red) = leg(io_mode);
        assert!(engaged > 0, "VACUOUS: {name} {io_mode:?}: no cut brought the old word back");
        assert!(
            red.is_empty(),
            "{name} {io_mode:?}: {} of {engaged} images: {:?}",
            red.len(),
            red.first()
        );
    }
}
