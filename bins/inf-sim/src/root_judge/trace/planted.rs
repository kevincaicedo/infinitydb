//! The writer over calls made by hand: each a schedule a wrong engine makes,
//! or a disk past a cut, held to the lines its bytes and its barriers are.
//! A line that states more than the disk holds, or a call that leaves no
//! trace of itself, turns one of these.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use inf_foundation::FileOffset;
use inf_log::ckpt::{CkptConfig, SyncIckWriter, ick_file_name, ick_staging_file_name};
use inf_log::fs::sim::DeviceFault;
use inf_log::fs::{SegmentFile, SegmentFs};
use inf_log::{
    FRAME_ALIGN, FRAME_HEADER_LEN, FrameBuilder, FrameLayout, FrameStamp, Lsn, NsId, RecordView,
    SegmentId, segment_file_name,
};
use inf_server::SimDisk;

use super::*;

/// Section 0's namespace id.
const NS: u32 = 7;
/// One frame's block.
const BLOCK: u64 = FRAME_ALIGN as u64;
const READY: StepFacts = StepFacts { ready: true, timers_past: true };

/// Calls a wrong engine makes in one step.
type Act<'a> = &'a dyn Fn(&SimDisk);

fn log_dir() -> PathBuf {
    PathBuf::from("node/shard-0/log")
}

fn ckpt_dir() -> PathBuf {
    PathBuf::from("node/shard-0/ckpt")
}

fn segment(id: u32) -> PathBuf {
    log_dir().join(segment_file_name(SegmentId(id)))
}

/// A node's disk and the writer over its first life, `files` segments made.
fn planted(files: u32) -> (SimDisk, TraceWriter, Vec<impl SegmentFile>) {
    let disk = SimDisk::new();
    disk.create_dir_all(&log_dir()).expect("the tail's directory");
    disk.create_dir_all(&ckpt_dir()).expect("the images' directory");
    let make = |id| disk.create_segment(&segment(id), 8 * BLOCK).expect("a segment");
    let made: Vec<_> = (0..files).map(make).collect();
    disk.sync_dir(&log_dir()).expect("their names");
    disk.release_calls();
    let mut writer = TraceWriter::new("node", 7);
    writer.section_ns.insert(0, NS);
    writer.boot(&disk, Path::new("node"), 1);
    writer.step(READY);
    (disk, writer, made)
}

/// One block's frame at `at` in `segment`: `key` set to `value`.
fn frame(segment: u32, at: u64, key: &[u8], value: &[u8]) -> Vec<u8> {
    frame_of(segment, at, &RecordView::StringPostImage { ns: NsId(NS), key, value })
}

/// One block's frame at `at` in `segment` that holds `record`.
fn frame_of(segment: u32, at: u64, record: &RecordView<'_>) -> Vec<u8> {
    let mut frame = FrameBuilder::new();
    frame.append(record);
    let at = u32::try_from(at).expect("an offset in a small file");
    let header = u32::try_from(FRAME_HEADER_LEN).expect("a header's length");
    let stamp = FrameStamp { epoch: 1, seq: 1, covered_lsn: 0 };
    frame.finalize(Lsn::new(SegmentId(segment), at + header), stamp, FrameLayout::Aligned).to_vec()
}

/// Image `id`, whole and under its final name: place 1 under `key`.
fn image(disk: &SimDisk, id: u64, key: &[u8]) {
    let (begin, config) = (Lsn::new(SegmentId(0), FRAME_ALIGN), CkptConfig::default());
    let mut image = SyncIckWriter::create(disk.clone(), &ckpt_dir(), &config, 0, id, begin, &[NS])
        .expect("an image");
    image
        .append(&RecordView::StringPostImage { ns: NsId(NS), key, value: b"1" })
        .expect("its entry");
    image.finish().expect("its end");
}

fn set(writer: &mut TraceWriter, key: u32) -> CmdSent {
    writer.cmd(Command::Set, Some(0), Some(key))
}

/// A life's end by a kill and the next boot's last line, its `kept`.
fn kept_at_a_boot(disk: &SimDisk, writer: &mut TraceWriter) -> String {
    writer.node_gone();
    writer.boot(disk, Path::new("node"), 1);
    let last = writer.lines().last().expect("a boot's lines");
    format!("{} {}", last.name(), last.fields())
}

/// A block the harness loses: its bytes change under the writer, in no call
/// of the log.
fn lose(writer: &mut TraceWriter, file: &mut impl SegmentFile, at: u64) {
    writer.rot(0, LostFile::Tail, u32::try_from(at / BLOCK).expect("a block of a small file"));
    file.write_at(at + 12, &[0xFF; 4]).expect("a lost block");
    writer.disk.as_mut().expect("a booted writer").1.skip();
}

/// The disk's lines, and the kinds whose lines are not the `end` line's.
fn read(writer: &mut TraceWriter) -> (Vec<String>, Vec<String>) {
    let text = writer.finish();
    let (mut lines, mut count) = (Vec::new(), BTreeMap::new());
    for line in writer.lines().iter().filter(|line| line.source() == Source::Disk) {
        lines.push(format!("{} {}", line.name(), line.fields()));
        *count.entry(line.name().to_owned()).or_insert(0u64) += 1;
    }
    let end = text.lines().last().expect("an end line");
    let stated = end.split(' ').skip(3).filter_map(|word| word.split_once('='));
    let short = stated.filter(|(kind, n)| {
        count.get(*kind).copied().unwrap_or(0) != n.parse::<u64>().expect("a count")
    });
    (lines, short.map(|(kind, _)| kind.to_owned()).collect())
}

/// Every call has its lines, and they are these.
fn holds(writer: &mut TraceWriter, wanted: &[&str]) {
    let (lines, short) = read(writer);
    assert_eq!(lines, wanted);
    assert_eq!(short, [""; 0], "a call with no line");
}

/// A barrier on the second file proves nothing of the first's.
#[test]
fn a_later_files_barrier_covers_no_record_of_an_earlier_one() {
    let (_disk, mut writer, mut files) = planted(2);
    set(&mut writer, 0);
    files[0].write_at(0, &frame(0, 0, b"k0", b"1")).expect("place 1");
    set(&mut writer, 1);
    files[1].write_at(0, &frame(1, 0, b"k1", b"2")).expect("place 2");
    files[1].sync_data().expect("the second file's barrier");
    writer.step(READY);
    files[0].sync_data().expect("the first file's barrier");
    let synced = ["tail-sync 1 0 ok", "tail-sync 0 2 ok"];
    holds(&mut writer, &["tail-write 0 1 ok 1", "tail-write 1 2 ok 2", synced[0], synced[1]]);
}

/// A write-through makes its own bytes durable, not the file's.
#[test]
fn a_durable_write_through_covers_no_record_written_into_a_hole() {
    let (disk, mut writer, mut files) = planted(1);
    files[0].write_at(BLOCK, &[0; BLOCK as usize]).expect("the second block");
    files[0].sync_data().expect("its mapping");
    let fd = files[0].raw_fd().expect("a file handle has an fd");
    for (key, at, value) in [(0, 0, b"1"), (1, BLOCK, b"2")] {
        set(&mut writer, key);
        let offset = FileOffset::new(at).expect("an offset in range");
        let bytes = frame(0, at, &key_bytes(key), value);
        disk.driver_write_through(fd, offset, &bytes).expect("a write-through");
        writer.step(READY);
    }
    let zeros = ["tail-write 0 0 ok -", "tail-sync 0 0 ok"];
    let placed = ["tail-write 0 1 ok 1", "tail-write 0 2 ok 2", "tail-sync 0 0 ok"];
    holds(&mut writer, &[zeros[0], zeros[1], placed[0], placed[1], placed[2]]);
}

/// One take: a barrier between the later frame's write and the earlier's.
#[test]
fn a_take_places_a_frame_at_the_call_that_filled_the_hole_ahead_of_it() {
    let (_disk, mut writer, mut files) = planted(1);
    set(&mut writer, 0);
    set(&mut writer, 1);
    files[0].write_at(BLOCK, &frame(0, BLOCK, b"k1", b"2")).expect("place 2, past a hole");
    files[0].sync_data().expect("a barrier ahead of place 1");
    files[0].write_at(0, &frame(0, 0, b"k0", b"1")).expect("place 1");
    writer.step(READY);
    holds(&mut writer, &["tail-write 0 0 ok -", "tail-sync 0 0 ok", "tail-write 0 2 ok 1,2"]);
}

/// A record a cut took is not in the tail, and the next life's write at its
/// offset is read; so is an image's name the cut took.
#[test]
fn a_life_after_a_power_cut_is_read_from_what_the_cut_left() {
    let (staged, image) =
        (ckpt_dir().join(ick_staging_file_name(1)), ckpt_dir().join(ick_file_name(1)));
    let mut taken = 0;
    for seed in 0..64 {
        let (disk, mut writer, mut files) = planted(1);
        set(&mut writer, 0);
        files[0].write_at(0, &frame(0, 0, b"k0", b"1")).expect("place 1");
        files[0].sync_data().expect("its barrier");
        set(&mut writer, 1);
        files[0].write_at(BLOCK, &frame(0, BLOCK, b"k1", b"2")).expect("place 2");
        drop(disk.create_meta(&staged).expect("an image staged"));
        disk.rename(&staged, &image).expect("its name");
        writer.node_gone();
        writer.power(Some(seed));
        disk.power_cut(seed);
        let bytes = disk.contents(&segment(0)).expect("the file");
        if bytes[BLOCK as usize..].iter().any(|&byte| byte != 0) || disk.contents(&image).is_some()
        {
            continue;
        }
        taken += 1;
        let from = writer.lines().len();
        writer.boot(&disk, Path::new("node"), 1);
        let mut file = disk.open_write(&segment(0)).expect("the tail reopened");
        file.sync_data().expect("the boot's barrier");
        disk.sync_dir(&ckpt_dir()).expect("the boot's barrier");
        writer.step(READY);
        set(&mut writer, 2);
        file.write_at(BLOCK, &frame(0, BLOCK, b"k2", b"3")).expect("place 3");
        file.sync_data().expect("its barrier");
        writer.step(READY);
        let disk_lines = writer.lines()[from..].iter().filter(|line| line.source() == Source::Disk);
        let lines: Vec<_> = disk_lines.map(|l| format!("{} {}", l.name(), l.fields())).collect();
        assert_eq!(lines, ["tail-sync 0 1 ok", "tail-write 0 3 ok 3", "tail-sync 0 3 ok"]);
    }
    assert!(taken > 0, "no seed's cut took both");
}

/// A record a cut took is no record of the tail, whatever a later life
/// writes at its offset: a marker's frame there states the same first
/// address, and the next boot's `kept` still ends at place 1.
#[test]
fn a_record_a_cut_took_is_not_kept_by_a_later_frame_at_its_offset() {
    let mut taken = 0;
    for seed in 0..64 {
        let (disk, mut writer, mut files) = planted(1);
        set(&mut writer, 0);
        files[0].write_at(0, &frame(0, 0, b"k0", b"1")).expect("place 1");
        files[0].sync_data().expect("its barrier");
        set(&mut writer, 1);
        files[0].write_at(BLOCK, &frame(0, BLOCK, b"k1", b"2")).expect("place 2");
        writer.step(READY);
        writer.node_gone();
        writer.power(Some(seed));
        disk.power_cut(seed);
        let bytes = disk.contents(&segment(0)).expect("the file");
        if bytes[BLOCK as usize..].iter().any(|&byte| byte != 0) {
            continue;
        }
        taken += 1;
        writer.boot(&disk, Path::new("node"), 1);
        let last = writer.lines().last().expect("a boot's lines");
        assert_eq!(last.fields(), "- 1 0", "seed {seed}: the cut took place 2");
        let mut file = disk.open_write(&segment(0)).expect("the tail reopened");
        let marker = RecordView::CkptBegin { ns: NsId(0), ckpt_id: 1 };
        file.write_at(BLOCK, &frame_of(0, BLOCK, &marker)).expect("a marker at its offset");
        writer.step(READY);
        let kept = kept_at_a_boot(&disk, &mut writer);
        assert_eq!(kept, "kept - 1 0", "seed {seed}: a marker is not place 2");
    }
    assert!(taken > 0, "no seed's cut took the record");
}

/// What a cut leaves is durable: a record whose write the cut kept is
/// under no barrier owed, so a later file's barrier covers through it.
#[test]
fn a_record_a_cut_kept_is_durable_under_a_later_files_barrier() {
    let mut kept = 0;
    for seed in 0..4096 {
        let (disk, mut writer, mut files) = planted(2);
        set(&mut writer, 0);
        files[0].write_at(0, &frame(0, 0, b"k0", b"1")).expect("place 1");
        files[0].sync_data().expect("its barrier");
        set(&mut writer, 1);
        let second = frame(0, BLOCK, b"k1", b"2");
        files[0].write_at(BLOCK, &second).expect("place 2, under no barrier");
        writer.step(READY);
        writer.node_gone();
        writer.power(Some(seed));
        disk.power_cut(seed);
        let bytes = disk.contents(&segment(0)).expect("the file");
        if bytes[BLOCK as usize..][..second.len()] != second[..] {
            continue;
        }
        kept += 1;
        assert_eq!(kept_at_a_boot(&disk, &mut writer), "kept - 2 0,1", "seed {seed}");
        set(&mut writer, 2);
        let mut file = disk.open_write(&segment(1)).expect("the second file reopened");
        file.write_at(0, &frame(1, 0, b"k2", b"3")).expect("place 3");
        file.sync_data().expect("the second file's barrier");
        writer.step(READY);
        let mut syncs = writer.lines().iter().filter(|line| line.name() == "tail-sync");
        assert_eq!(syncs.next_back().map(Observation::fields), Some("1 3 ok".to_owned()));
        break;
    }
    assert!(kept > 0, "no seed's cut kept the whole write");
}

/// A boot reads each record where it was placed: a record behind a lost
/// block still reads, the lost place is a hole at each later boot, and a
/// lost last record lowers the end, the writer's own ends with it.
#[test]
fn a_boot_names_the_tails_end_and_its_holes_and_the_writers_ends_fall_to_them() {
    let (disk, mut writer, mut files) = planted(1);
    for place in 0..3_u32 {
        set(&mut writer, place);
        let (at, value) = (u64::from(place) * BLOCK, value_bytes(place + 1));
        files[0].write_at(at, &frame(0, at, &key_bytes(place), &value)).expect("a place");
    }
    files[0].sync_data().expect("their barrier");
    assert_eq!(kept_at_a_boot(&disk, &mut writer), "kept - 3 0");
    lose(&mut writer, &mut files[0], BLOCK);
    assert_eq!(kept_at_a_boot(&disk, &mut writer), "kept - 3 0 2", "a record behind a hole");
    assert_eq!(kept_at_a_boot(&disk, &mut writer), "kept - 3 0 2", "a hole at each boot");
    lose(&mut writer, &mut files[0], 2 * BLOCK);
    assert_eq!(kept_at_a_boot(&disk, &mut writer), "kept - 1 0", "nothing below the end is gone");
    files[0].sync_data().expect("the next life's barrier");
    writer.step(READY);
    let mut syncs = writer.lines().iter().filter(|line| line.name() == "tail-sync");
    assert_eq!(syncs.next_back().map(Observation::fields), Some("0 1 ok".to_owned()));
}

/// A place written again is no hole while one copy of it reads: an open's
/// rewrite leaves two, and a lost block takes the older.
#[test]
fn a_place_one_copy_of_which_reads_is_no_hole() {
    let (disk, mut writer, mut files) = planted(1);
    set(&mut writer, 0);
    set(&mut writer, 1);
    let writes = [(0, b"k0", b"1"), (BLOCK, b"k1", b"2"), (2 * BLOCK, b"k0", b"1")];
    for (at, key, value) in writes {
        files[0].write_at(at, &frame(0, at, key, value)).expect("a place");
    }
    files[0].sync_data().expect("their barrier");
    writer.step(READY);
    lose(&mut writer, &mut files[0], 0);
    assert_eq!(kept_at_a_boot(&disk, &mut writer), "kept - 2 0");
}

/// What cannot be read back, and what no command sent, is a line owed: a
/// file unlinked since, a record of no command, bytes that are no frame, an
/// image's entry under another key, an image its reader refuses. A second
/// copy of a record is a line that names it again.
#[test]
fn what_is_not_the_clients_is_a_line_the_end_line_is_owed() {
    let (disk, mut writer, mut files) = planted(2);
    set(&mut writer, 0);
    files[0].write_at(0, &frame(0, 0, b"k0", b"1")).expect("place 1");
    files[0].write_at(BLOCK, &frame(0, BLOCK, b"k0", b"1")).expect("and again");
    writer.step(READY);
    holds(&mut writer, &["tail-write 0 1 ok 1", "tail-write 0 1 ok 1"]);
    let owed: [(&str, Act<'_>); 6] = [
        ("tail-write", &|disk| {
            let mut file = disk.open_write(&segment(1)).expect("the second file");
            file.write_at(0, &frame(1, 0, b"k0", b"1")).expect("a write");
            disk.remove_file(&segment(1)).expect("its unlink");
        }),
        ("tail-write", &|disk| {
            let mut file = disk.open_write(&segment(0)).expect("the first file");
            file.write_at(2 * BLOCK, &frame(0, 2 * BLOCK, b"k9", b"44")).expect("no command's");
        }),
        ("tail-write", &|disk| {
            let mut file = disk.open_write(&segment(0)).expect("the first file");
            file.write_at(3 * BLOCK, &[0xAB; BLOCK as usize]).expect("no frame");
        }),
        ("object-close", &|disk| image(disk, 1, b"k5")),
        ("object-close", &|disk| {
            let staged = ckpt_dir().join(ick_staging_file_name(2));
            let mut image = disk.create_meta(&staged).expect("an image");
            image.write_at(0, b"no image").expect("its bytes");
            image.sync_data().expect("its barrier");
        }),
        ("object-close", &|disk| {
            image(disk, 3, b"k0");
            let staged = ckpt_dir().join(ick_staging_file_name(4));
            let whole = disk.contents(&ckpt_dir().join(ick_file_name(3))).expect("an image");
            let mut image = disk.create_meta(&staged).expect("a copy of it");
            image.sync_data().expect("a barrier ahead of its bytes");
            image.write_at(0, &whole).expect("its bytes");
        }),
    ];
    for (at, (kind, act)) in owed.into_iter().enumerate() {
        let before = writer.counts().calls_unreadable;
        act(&disk);
        writer.step(READY);
        let (_, short) = read(&mut writer);
        assert!(short.iter().any(|name| name == kind), "case {at}: {short:?}");
        assert_eq!(writer.counts().calls_unreadable, before + 1, "case {at}");
    }
    let named = |line: &&Observation| matches!(line, Observation::ObjectClose { .. });
    let closes: Vec<_> = writer.lines().iter().filter(named).map(Observation::fields).collect();
    assert_eq!(closes, ["i 0.3 - ok 1 1"], "the one image read whole");
}

/// A call no design makes, a tier file's and another shard's are owed a line.
#[test]
fn a_call_the_grammar_gives_no_line_is_one_the_writer_names() {
    let shard = Path::new("node/shard-0");
    let (disk, mut writer, _) = planted(0);
    drop(disk.create_meta(&shard.join("ROOT")).expect("a root"));
    disk.remove_file(&shard.join("ROOT")).expect("its unlink");
    assert_eq!(read(&mut writer).1, ["root-swap"]);
    let tier = shard.join("tier-000001.itier");
    let (disk, mut writer, _) = planted(0);
    drop(disk.create_tier(&tier, inf_log::fs::TierIoMode::Buffered).expect("a tier file"));
    disk.unlink_tier(&tier).expect("its unlink");
    assert_eq!(read(&mut writer).1, ["object-create", "object-unlink"]);
    let other = Path::new("node/shard-1/log");
    let (disk, mut writer, _) = planted(0);
    disk.create_dir_all(other).expect("another shard's");
    let path = other.join(segment_file_name(SegmentId(0)));
    drop(disk.create_segment(&path, BLOCK).expect("its segment"));
    assert_eq!(read(&mut writer).1, ["segment-create"]);
}

/// The disk's last call before it dies is read back, and a read fault armed
/// for the engine is still the engine's.
#[test]
fn a_read_back_is_not_the_engines_read() {
    let (disk, mut writer, mut files) = planted(1);
    set(&mut writer, 0);
    disk.inject(&segment(0), DeviceFault::ReadEio, 1).expect("armed for the engine");
    disk.cut_after_ops(1);
    files[0].write_at(0, &frame(0, 0, b"k0", b"1")).expect("the last call the disk takes");
    writer.step(READY);
    holds(&mut writer, &["tail-write 0 1 ok 1"]);
    assert_eq!((disk.faults_fired(), disk.clear_faults()), (0, 1), "the fault is still armed");
    // fsync-fail-stop-allow: a planted dead disk; the test asserts the failure and ends.
    assert!(files[0].sync_data().is_err(), "the disk is still dead");
}

/// A harness's act is judged at a rest behind it, whatever the node does.
#[test]
fn an_act_the_node_ignores_is_followed_by_a_rest() {
    let (_disk, mut writer, _) = planted(0);
    let rests = |writer: &TraceWriter| writer.lines().iter().filter(|l| l.name() == "rest").count();
    for acts in 1..=2 {
        for _ in 0..2 * ROOT_TRACE_QUIET_STEPS {
            writer.step(READY);
        }
        assert_eq!(rests(&writer), acts);
        writer.tick(0);
    }
}

/// A file a checkpoint retired, unlinked or recycled, holds no hole: its
/// places are behind every live start. The tail's ends stay at its last
/// place, at a later boot and at the next life's write of no record.
#[test]
fn a_retired_files_places_are_no_holes_and_hold_the_end_up() {
    for (recycled, third) in [(false, false), (false, true), (true, false), (true, true)] {
        let (disk, mut writer, mut files) = planted(2);
        for place in 0..2_u32 {
            set(&mut writer, place);
            let (at, value) = (u64::from(place) * BLOCK, value_bytes(place + 1));
            files[0].write_at(at, &frame(0, at, &key_bytes(place), &value)).expect("a place");
        }
        files[0].sync_data().expect("their barrier");
        if third {
            set(&mut writer, 2);
            files[1].write_at(0, &frame(1, 0, b"k2", b"3")).expect("place 3");
            files[1].sync_data().expect("its barrier");
        }
        writer.step(READY);
        if recycled {
            disk.rename(&segment(0), &segment(2)).expect("recycled");
        } else {
            disk.remove_file(&segment(0)).expect("unlinked");
        }
        let (end, listing) = (2 + u32::from(third), if recycled { "1,2" } else { "1" });
        assert_eq!(kept_at_a_boot(&disk, &mut writer), format!("kept - {end} {listing}"));
        let from = writer.lines().len();
        let (marker, at) = (RecordView::CkptBegin { ns: NsId(0), ckpt_id: 1 }, u64::from(third));
        files[1].write_at(at * BLOCK, &frame_of(1, at * BLOCK, &marker)).expect("a marker");
        files[1].sync_data().expect("its barrier");
        writer.step(READY);
        let lines: Vec<_> = writer.lines()[from..].iter().map(Observation::fields).collect();
        assert_eq!(lines[..2], [format!("1 {end} ok -"), format!("1 {end} ok")]);
    }
}

/// A file unlinked with a record under no barrier retires none of it: the
/// record is a hole at the next boot, and no barrier's end passes it.
#[test]
fn a_record_unlinked_under_no_barrier_is_a_hole() {
    let (disk, mut writer, mut files) = planted(2);
    set(&mut writer, 0);
    files[0].write_at(0, &frame(0, 0, b"k0", b"1")).expect("place 1");
    set(&mut writer, 1);
    files[1].write_at(0, &frame(1, 0, b"k1", b"2")).expect("place 2");
    writer.step(READY);
    disk.remove_file(&segment(0)).expect("unlinked");
    files[1].sync_data().expect("the second file's barrier");
    assert_eq!(kept_at_a_boot(&disk, &mut writer), "kept - 2 1 1");
}

/// A catalog's swap a cut took leaves its section no id: the next life's
/// section is given that id, and a record under it is that section's.
#[test]
fn an_id_a_cut_took_from_a_section_is_the_next_ones() {
    use crate::root_judge::first_step::catalogs;
    let [first, second] = [b"s1", b"s2"].map(|name| catalogs(&[(b"CREATE", name)]).1);
    let (staged, meta) = (Path::new("node/META.new"), Path::new("node/META"));
    let mut taken = 0;
    for seed in 0..64 {
        let (disk, mut writer, _files) = planted(1);
        let swap = |bytes: &[u8]| {
            let mut file = disk.create_meta(staged).expect("a staged catalog");
            file.write_at(0, bytes).expect("its bytes");
            file.sync_data().expect("its barrier");
            disk.rename(staged, meta).expect("the swap");
        };
        swap(&first);
        writer.step(READY);
        writer.node_gone();
        writer.power(Some(seed));
        disk.power_cut(seed);
        if disk.contents(meta).is_some() || disk.contents(staged).is_some() {
            continue;
        }
        taken += 1;
        writer.boot(&disk, Path::new("node"), 1);
        swap(&second);
        writer.step(READY);
        let id = writer.section_ns[&2];
        writer.cmd(Command::Set, Some(2), Some(0));
        let record = RecordView::StringPostImage { ns: NsId(id), key: b"k0", value: b"1" };
        let mut file = disk.open_write(&segment(0)).expect("the tail reopened");
        file.write_at(0, &frame_of(0, 0, &record)).expect("place 1");
        holds(&mut writer, &["meta-swap ok 0,1 -", "meta-swap ok 0,2 -", "tail-write 0 1 ok 1"]);
    }
    assert!(taken > 0, "no seed's cut took the swap");
}

/// The engine's read behind the writer's meets the fault armed for it: a
/// read-back leaves the disk to the code under test.
#[test]
fn a_read_behind_a_read_back_is_the_engines() {
    let (disk, mut writer, mut files) = planted(1);
    set(&mut writer, 0);
    files[0].write_at(0, &frame(0, 0, b"k0", b"1")).expect("place 1");
    writer.step(READY);
    disk.inject(&segment(0), DeviceFault::ReadEio, 1).expect("armed for the engine");
    files[0].read_at(0, &mut [0; 8]).expect_err("the engine's read meets it");
    assert_eq!((disk.faults_fired(), disk.clear_faults()), (1, 0));
}

/// A frame of another address at a record's offset is not that record.
#[test]
fn a_frame_of_another_address_is_not_the_record_placed_there() {
    let (disk, mut writer, mut files) = planted(1);
    set(&mut writer, 0);
    set(&mut writer, 1);
    let first = frame(0, 0, b"k0", b"1");
    files[0].write_at(0, &first).expect("place 1");
    files[0].write_at(BLOCK, &frame(0, BLOCK, b"k1", b"2")).expect("place 2");
    files[0].sync_data().expect("their barrier");
    writer.rot(0, LostFile::Tail, 1);
    files[0].write_at(BLOCK, &first).expect("the first block's bytes over the second");
    writer.disk.as_mut().expect("a booted writer").1.skip();
    assert_eq!(kept_at_a_boot(&disk, &mut writer), "kept - 1 0");
}

/// Two nodes' calls are one log's: a boot beside a live node ends the run.
#[test]
#[should_panic(expected = "a node booted beside a live one")]
fn a_boot_beside_a_live_node_ends_the_run() {
    let (disk, mut writer, _files) = planted(0);
    writer.boot(&disk, Path::new("node"), 1);
}
