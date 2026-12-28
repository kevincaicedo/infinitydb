//! A tiered namespace's own directory is durable before a record names a file
//! under it (ADR-0255 D7, ADR-0261 D4): `ns-N`, whose name is in the shard's
//! directory, and `cold`, whose name is in `ns-N`, over a disk that takes each
//! directory no sync of its parent covered.

use std::process::Command;

use inf_foundation::fault::{self, FaultSpec};
use inf_log::fault::{MANIFEST_RENAME_FAIL, TIER_DIR_SYNC_FAIL};
use inf_log::fs::sim::RefusedDirs;
use inf_server::{DrainHold, StopHold, StopPhase};

use crate::durable::SimPlane;

use super::*;

const CLASSES: &[Class] = &[Class::Everysec, Class::Always, Class::AlwaysBlob];
const FIRST: Entry = Entry { class: Class::AlwaysBlob, key: "first", pad: 8 << 10 };
/// Steps past any operation's end but a held one's.
const QUIET: u32 = 400;

fn shards_directory(path: &Path) -> bool {
    path.ends_with("shard-0")
}

fn named_ns(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with("ns-"))
}

fn cold(path: &Path) -> bool {
    path.ends_with("cold")
}

/// A node over a disk whose cut takes the directories no sync covered, and a
/// client that sent the `CREATE` of a tiered namespace.
fn created(io_mode: SegmentIoMode) -> Rig {
    let mut rig = settled(io_mode);
    rig.disk.cut_unsynced_dirs();
    rig.record.classes = CLASSES;
    ask_create(&mut rig);
    rig
}

fn ask_create(rig: &mut Rig) {
    let life = rig.life.as_mut().expect("a live node");
    let client = MiniClient::connect(&mut life.node, 0);
    life.conns.push((Class::AlwaysBlob, client, VecDeque::new()));
    life.send(Class::AlwaysBlob, &Class::AlwaysBlob.create(), Asked::Plain);
}

/// The namespace's first value goes behind its `CREATE`, in one pipeline.
fn write_first(rig: &mut Rig) {
    let life = rig.life.as_mut().expect("a live node");
    let select: [&[u8]; 3] = [b"INF.NS", b"USE", Class::AlwaysBlob.name()];
    life.send(Class::AlwaysBlob, &select, Asked::Plain);
    rig.write(FIRST);
}

fn no_loss(mut rig: Rig) {
    let cuts = rig.cuts.take().expect("cuts armed");
    let owed = cuts.judged.iter().filter(|(_, owed)| *owed == rig.record.owed.len());
    assert!(owed.count() > 0, "VACUOUS: no cut fell behind the acknowledgment");
    assert!(cuts.red.is_empty(), "{}", cuts.red.join("\n"));
}

/// The first value of a new namespace, acknowledged under `always`, outlives a
/// cut at every step from its `CREATE`.
#[test]
fn a_new_namespaces_first_extent_outlives_a_cut_of_the_unsynced_names() {
    for io_mode in [SegmentIoMode::Buffered, SegmentIoMode::Direct] {
        let mut rig = created(io_mode);
        rig.cuts = Some(Cuts::default());
        write_first(&mut rig);
        rig.settle();
        (0..STEPS_AFTER).for_each(|_| rig.step());
        assert!(rig.record.owed.contains(&FIRST), "VACUOUS: not acknowledged");
        no_loss(rig);
    }
}

/// While either name is still the device's to keep, nothing over it is
/// answered.
#[test]
fn a_first_extents_answer_waits_for_its_directorys_names() {
    for held in [shards_directory, named_ns] {
        let mut rig = created(SegmentIoMode::Buffered);
        rig.disk.hold_directory_syncs(Some(held));
        rig.cuts = Some(Cuts::default());
        write_first(&mut rig);
        (0..QUIET).for_each(|_| rig.step());
        assert!(!rig.record.owed.contains(&FIRST), "ANSWERED BEFORE ITS DIRECTORY'S NAMES");
        assert_eq!(rig.disk.names_where(|path| cold(&parent_of(path))).len(), 1, "VACUOUS");
        rig.disk.hold_directory_syncs(None);
        rig.settle();
        (0..STEPS_AFTER).for_each(|_| rig.step());
        no_loss(rig);
    }
}

fn parent_of(path: &Path) -> PathBuf {
    path.parent().map(Path::to_path_buf).unwrap_or_default()
}

/// An attach asks three syncs of its directories, charged as blob writes, and
/// no other is asked again for the owner's life.
#[test]
fn an_attach_syncs_its_three_directories_once_and_charges_each() {
    let mut rig = settled(SegmentIoMode::Buffered);
    let spent = |rig: &mut Rig| rig.info_number("io_budget_ops_blob_write");
    let (mut calls, ops) = (rig.disk.call_cursor(), spent(&mut rig));
    ask_create(&mut rig);
    rig.settle();
    (0..QUIET).for_each(|_| rig.step());
    let synced = calls.take().into_iter().filter(|entry| entry.call == DiskCall::DirectorySync);
    let shard = Path::new(DATA_DIR).join("shard-0");
    let own: Vec<PathBuf> =
        synced.map(|entry| entry.path).filter(|path| path.starts_with(&shard)).collect();
    let [first, second, third] = own.as_slice() else { panic!("three syncs, not {own:?}") };
    assert_eq!(*first, shard, "the directory that names ns-N");
    assert!(named_ns(second) && parent_of(second) == shard, "{second:?}");
    assert_eq!(*third, second.join("cold"));
    assert_eq!(spent(&mut rig) - ops, 3, "UNMETERED: a directory's sync is an op of its class");
}

/// The next life syncs them again: the last may have died with any of the
/// three still owed, and nothing tells a name the device has from one it lost.
#[test]
fn a_boot_syncs_a_recovered_namespaces_directories_again() {
    let mut rig = created(SegmentIoMode::Buffered);
    rig.disk.hold_directory_syncs(Some(named_ns));
    rig.settle();
    rig.life = None;
    rig.disk.hold_directory_syncs(None);
    let mut calls = rig.disk.call_cursor();
    rig.boot();
    (0..QUIET).for_each(|_| rig.step());
    let synced = calls.take().into_iter().filter(|entry| entry.call == DiskCall::DirectorySync);
    let own = synced.filter(|entry| named_ns(&entry.path) || cold(&entry.path));
    assert_eq!(own.count(), 2, "ns-N for the name `cold`, and cold/");
    rig.connect();
    rig.cuts = Some(Cuts::default());
    rig.write(FIRST);
    rig.settle();
    (0..STEPS_AFTER).for_each(|_| rig.step());
    no_loss(rig);
}

/// A stop waits for a directory's sync in the driver, and says so: `cold/`'s,
/// which its last checkpoint does not wait for.
#[test]
fn a_stop_waits_for_a_directorys_sync() {
    let mut rig = created(SegmentIoMode::Buffered);
    rig.disk.hold_directory_syncs(Some(cold));
    rig.settle();
    let plane = |rig: &mut Rig, act: fn(&mut SimPlane)| {
        act(rig.life.as_mut().expect("a live node").node.plane_mut(0));
    };
    plane(&mut rig, SimPlane::request_stop);
    rig.life.as_mut().expect("a live node").conns.clear();
    let phase = |rig: &Rig| rig.life.as_ref().expect("a live node").node.plane(0).stop_phase();
    rig.until("quiet", |rig| phase(rig) == StopPhase::Quiet);
    plane(&mut rig, SimPlane::finish_stop);
    (0..QUIET).for_each(|_| rig.step());
    assert_ne!(phase(&rig), StopPhase::Drained, "STOPPED OVER A DIRECTORY'S SYNC");
    let hold = rig.life.as_ref().expect("a live node").node.plane(0).stop_hold();
    let extents = DrainHold::Extents { units: 0, syncs: 1 };
    assert_eq!(hold, Some(StopHold::Durable(extents)));
    rig.disk.hold_directory_syncs(None);
    rig.until("drained", |rig| phase(rig) == StopPhase::Drained);
}

/// No descriptor for a directory (`EMFILE`): `CREATE` answers with its
/// directory's error and leaves no namespace, and one asked again is made.
#[test]
fn a_create_with_no_descriptor_left_is_refused_and_may_be_asked_again() {
    for refused in [shards_directory, named_ns, cold] {
        let mut rig = settled(SegmentIoMode::Buffered);
        rig.disk.refuse_dir_opens(Some(RefusedDirs { named: refused, errno: 24 }));
        let create = Class::AlwaysBlob.create();
        let life = rig.life.as_mut().expect("a live node");
        let mut admin = MiniClient::connect(&mut life.node, 0);
        admin.send(&mut life.node, &create);
        let reply = (0..STEPS_MAX).find_map(|_| {
            life.step().expect("a step of a live node");
            let held = life.node.plane(0).keyspace().ns_get(Class::AlwaysBlob.name()).is_some();
            assert!(!held, "THE STORE TOOK A NAMESPACE WITH NO DIRECTORY");
            admin.recv(&mut life.node)
        });
        admin.close(&mut life.node);
        let told = String::from_utf8_lossy(&reply.expect("a reply")).into_owned();
        assert!(told.starts_with("-ERR the namespace's directory cannot be made"), "{told}");
        assert!(told.contains("raise the open-file limit"), "the need untold: {told}");
        let select: [&[u8]; 3] = [b"INF.NS", b"USE", Class::AlwaysBlob.name()];
        assert!(one_call(&mut rig, &select).starts_with(b"-"), "a refused CREATE left it");
        rig.disk.refuse_dir_opens(None);
        assert_eq!(one_call(&mut rig, &create), b"+OK\r\n", "asked again");
        assert_eq!(one_call(&mut rig, &select), b"+OK\r\n");
    }
}

fn one_call(rig: &mut Rig, argv: &[&[u8]]) -> Vec<u8> {
    let life = rig.life.as_mut().expect("a live node");
    let mut admin = MiniClient::connect(&mut life.node, 0);
    let (node, rng, clock) = (&mut life.node, &mut life.rng, &life.clock);
    let reply = admin.call(node, rng, clock, &life.disk, life.step_ns_max, argv);
    admin.close(&mut life.node);
    reply.expect("step").expect("a reply")
}

/// The same at a boot stops the cell: it would serve a namespace whose files it
/// can neither name nor sync.
#[test]
fn a_boot_with_no_descriptor_for_a_namespaces_directory_is_refused() {
    let mut rig = created(SegmentIoMode::Buffered);
    rig.settle();
    rig.life = None;
    rig.disk.refuse_dir_opens(Some(RefusedDirs { named: cold, errno: 24 }));
    rig.begin();
    let life = rig.life.as_mut().expect("a node");
    let refused = (0..STEPS_MAX).find_map(|_| life.step().err());
    let told = refused.expect("SERVED WITH NO DESCRIPTOR").to_string();
    assert!(told.contains("directory"), "{told}");
}

/// The child's run: the namespace's first directory sync fails.
#[test]
#[ignore = "child body of a_failed_sync_of_a_new_namespaces_directory_stops_the_node"]
fn the_attach_that_stops() {
    let mut rig = created(SegmentIoMode::Buffered);
    fault::arm(TIER_DIR_SYNC_FAIL, FaultSpec::Nth(1));
    write_first(&mut rig);
    (0..STEPS_MAX).for_each(|_| rig.step());
    panic!("the node ran on over a failed directory sync");
}

#[test]
fn a_failed_sync_of_a_new_namespaces_directory_stops_the_node() {
    let child = Command::new(std::env::current_exe().expect("this test binary"))
        .args(["--exact", "boot_order::attach::the_attach_that_stops"])
        .args(["--ignored", "--nocapture"])
        .output()
        .expect("the child runs");
    let told = String::from_utf8_lossy(&child.stderr);
    assert_eq!(child.status.code(), Some(inf_server::EXIT_DURABLE_FAILSTOP), "{told}");
    assert!(told.contains("durable-path directory sync failed (fail-stop)"), "{told}");
}

/// The unit a cell's boot reads.
fn unit() -> PathBuf {
    Path::new(DATA_DIR).join("shard-0").join(inf_log::manifest::MANIFEST_FILE)
}

/// Asks a checkpoint and waits for none of it.
fn ask_checkpoint(rig: &mut Rig) {
    let life = rig.life.as_mut().expect("a live node");
    MiniClient::connect(&mut life.node, 0).send(&mut life.node, &[b"INF.CKPT"]);
}

/// Writes the namespace past its budget, its oldest value to a tier file.
fn write_past_the_budget(rig: &mut Rig) {
    let life = rig.life.as_mut().expect("a live node");
    let select: [&[u8]; 3] = [b"INF.NS", b"USE", Class::AlwaysBlob.name()];
    life.send(Class::AlwaysBlob, &select, Asked::Plain);
    rig.write(OLDEST);
    let fill = vec![b'f'; 3 << 10];
    for at in 0..FILLS {
        let life = rig.life.as_mut().expect("a live node");
        let key = format!("fill-{at}");
        life.send(Class::AlwaysBlob, &[b"SET", key.as_bytes(), &fill], Asked::Plain);
        if at % 64 == 0 {
            rig.settle();
        }
    }
    rig.settle();
    rig.until("demoted", |rig| !rig.disk.names_where(|path| cold(&parent_of(path))).is_empty());
}

/// Steps on while the shard's directory's syncs are held, and no unit is
/// swapped; then lifts the hold, and the unit lands and a cut leaves its files.
fn no_unit_until_named(mut rig: Rig, before: Option<Vec<u8>>) {
    let read_oldest = |rig: &Rig, draw| {
        let image = rig.disk.cut_copy(draw);
        read_after_cut(&rig.scenario, &image, rig.clock.now(), &rig.record)
    };
    for step in 0..QUIET {
        rig.step();
        if rig.disk.contents(&unit()) != before {
            let red = (0..4).find_map(|draw| read_oldest(&rig, draw).err());
            panic!("A UNIT OVER A DIRECTORY A CUT MAY TAKE: step {step}: {red:?}");
        }
    }
    rig.disk.hold_directory_syncs(None);
    rig.until("the unit durable", |rig| {
        rig.disk.contents(&unit()) != before && rig.disk.name_durable(&unit())
    });
    assert_eq!(read_oldest(&rig, 0).expect("boots")["oldest"], bulk(&OLDEST.value()));
}

/// A checkpoint's unit names the namespace's tier files, and the boot that reads
/// it looks for each. While a name above them is still the device's to keep, no
/// unit is staged.
#[test]
fn a_checkpoints_unit_waits_for_the_names_above_its_tier_files() {
    let mut rig = created(SegmentIoMode::Buffered);
    rig.disk.hold_directory_syncs(Some(shards_directory));
    write_past_the_budget(&mut rig);
    let before = rig.disk.contents(&unit());
    ask_checkpoint(&mut rig);
    no_unit_until_named(rig, before);
}

/// The same where the namespace is attached between two tries of a swap that
/// was refused: the next try lists its files too.
#[test]
fn a_unit_tried_again_waits_for_the_names_of_a_namespace_made_since() {
    let mut rig = settled(SegmentIoMode::Buffered);
    rig.disk.cut_unsynced_dirs();
    rig.record.classes = CLASSES;
    let before = rig.disk.contents(&unit());
    fault::arm(MANIFEST_RENAME_FAIL, FaultSpec::Nth(1));
    ask_checkpoint(&mut rig);
    rig.until("a swap refused", |rig| {
        let plane = rig.life.as_ref().expect("a live node").node.plane(0);
        plane.manifest_stats().expect("durable").aborted > 0
    });
    rig.disk.hold_directory_syncs(Some(shards_directory));
    ask_create(&mut rig);
    rig.settle();
    assert_eq!(rig.disk.contents(&unit()), before, "VACUOUS: tried again before the CREATE");
    write_past_the_budget(&mut rig);
    no_unit_until_named(rig, before);
}

const OLDEST: Entry = Entry { class: Class::AlwaysBlob, key: "oldest", pad: 3 << 10 };
/// Values enough that the namespace's budget sends its oldest to a tier file.
const FILLS: u32 = 1_400;

/// A namespace dropped while its first sync is held keeps its position; one made
/// again under its name has a directory of its own, whose first value waits for
/// its own names and outlives a cut at every step.
#[test]
fn a_name_dropped_and_made_again_under_a_held_sync_has_its_own_names() {
    let mut rig = created(SegmentIoMode::Buffered);
    rig.disk.hold_directory_syncs(Some(shards_directory));
    rig.settle();
    let drop: [&[u8]; 3] = [b"INF.NS", b"DROP", Class::AlwaysBlob.name()];
    assert_eq!(one_call(&mut rig, &drop), b"+OK\r\n");
    ask_create(&mut rig);
    rig.life.as_mut().expect("a live node").conns.remove(0);
    rig.cuts = Some(Cuts::default());
    write_first(&mut rig);
    (0..QUIET).for_each(|_| rig.step());
    assert!(!rig.record.owed.contains(&FIRST), "ANSWERED BEFORE ITS DIRECTORY'S NAMES");
    rig.disk.hold_directory_syncs(None);
    rig.settle();
    (0..STEPS_AFTER).for_each(|_| rig.step());
    no_loss(rig);
}

/// The syncs one namespace's attach has out hold no answer of another's, whose
/// names are durable, until an extent is made under the first.
#[test]
fn a_held_attach_holds_no_other_namespaces_answer() {
    const SECOND: Entry = Entry { class: Class::Blob, key: "second", pad: 8 << 10 };
    let mut rig = created(SegmentIoMode::Buffered);
    write_first(&mut rig);
    rig.settle();
    (0..QUIET).for_each(|_| rig.step());
    rig.disk.hold_directory_syncs(Some(shards_directory));
    let create = Class::Blob.create();
    assert_eq!(one_call(&mut rig, &create), b"+OK\r\n");
    let again = Entry { key: "again", ..FIRST };
    rig.write(again);
    rig.until("answered beside a held attach", |rig| rig.record.owed.contains(&again));
    let life = rig.life.as_mut().expect("a live node");
    life.connect(&[Class::Blob]);
    rig.record.classes = &[Class::Everysec, Class::Always, Class::AlwaysBlob, Class::Blob];
    rig.write(SECOND);
    (0..QUIET).for_each(|_| rig.step());
    rig.cuts = Some(Cuts::default());
    let behind = Entry { key: "behind", ..FIRST };
    rig.write(behind);
    (0..QUIET).for_each(|_| rig.step());
    assert!(!rig.record.owed.contains(&behind), "its frame may name the second's extent");
    rig.disk.hold_directory_syncs(None);
    rig.settle();
    (0..STEPS_AFTER).for_each(|_| rig.step());
    no_loss(rig);
}

/// An attach holds three directories open and keeps one, `cold/`, for its
/// owner's life; the drop gives that back, with the grant position, though its
/// syncs were owed when it came. A refused attach keeps none.
#[test]
fn an_attach_keeps_one_descriptor_and_a_drop_under_its_syncs_gives_all_back() {
    let open = |rig: &Rig| rig.disk.open_dir_count();
    let positions = |rig: &mut Rig| {
        let life = rig.life.as_ref().expect("a live node");
        life.node.plane(0).quiescence_for_sim().0
    };
    let mut rig = settled(SegmentIoMode::Buffered);
    let (none, at_rest) = (open(&rig), positions(&mut rig));
    for refused in [named_ns, cold] {
        rig.disk.refuse_dir_opens(Some(RefusedDirs { named: refused, errno: 24 }));
        assert!(one_call(&mut rig, &Class::AlwaysBlob.create()).starts_with(b"-ERR"));
        assert_eq!(open(&rig), none, "LEAKED BY A REFUSAL");
    }
    rig.disk.refuse_dir_opens(None);
    rig.disk.hold_directory_syncs(Some(shards_directory));
    assert_eq!(one_call(&mut rig, &Class::AlwaysBlob.create()), b"+OK\r\n");
    assert_eq!(open(&rig), none + 3, "the attach's three");
    let drop: [&[u8]; 3] = [b"INF.NS", b"DROP", Class::AlwaysBlob.name()];
    assert_eq!(one_call(&mut rig, &drop), b"+OK\r\n");
    (0..QUIET).for_each(|_| rig.step());
    assert_eq!(open(&rig), none + 3, "CLOSED UNDER ITS SYNC");
    assert_ne!(positions(&mut rig), at_rest, "held by the sync that is out");
    rig.disk.hold_directory_syncs(None);
    rig.until("drained", |rig| open(rig) == none);
    assert_eq!(positions(&mut rig), at_rest, "the dropped namespace drained");
    assert_eq!(one_call(&mut rig, &Class::AlwaysBlob.create()), b"+OK\r\n");
    (0..QUIET).for_each(|_| rig.step());
    assert_eq!(open(&rig), none + 1, "`cold/` alone is kept");
}
