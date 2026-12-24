//! What a MANIFEST lists against what the disk names.
//!
//! The log's directory and the shard's are barriers of their own: a cut can
//! keep the MANIFEST and lose the name of a segment whose log-directory
//! barrier was in flight, and a boot refuses a list past the log's end. The
//! list ends at the segment of the durable watermark, whose name is durable
//! with it, and reaches the image's end (ADR-0221 D5).
//!
//! The storm rotates the log through the watched checkpoint: between its begin
//! and its footer, so the end is past the begin's segment, and between its
//! footer and its swap, over a device that keeps the next segments' directory
//! barriers queued, so the active one's name is owed at the commit, where the
//! cut is. The second row lets those barriers through once the MANIFEST is
//! staged: the list is read there, before a late name hides what it listed.

use inf_foundation::KeyHashId;
use inf_log::fs::{SegmentFile, SegmentFs};
use inf_log::manifest::{MANIFEST_FILE, MANIFEST_STAGING_FILE};
use inf_log::{Lsn, SegmentId, UnitFixture, segment_file_name, write_unit};

use super::super::commit;
use super::forgetful::{COMMITTED, Client, ENDS_IN, Rig, is_held_dir, scenario};
use super::*;

const SEEDS: u64 = 32;
/// Segments a storm of [`PIPELINE`] values fills within the swap's barriers.
const SEGMENT: u32 = 64 << 10;
const VALUE: usize = 4 << 10;
const PIPELINE: usize = 16;

fn shape(seed: u64) -> DurableScenario {
    DurableScenario {
        segment_bytes: SEGMENT,
        ckpt_stream_bytes_per_sec: Some(400_000),
        ..scenario(seed, 0)
    }
}

/// The image's own barrier, held while the storm rotates past the footer, and
/// the held directory's.
fn is_image_or_held_dir(path: &Path) -> bool {
    is_held_dir(path) || path.to_string_lossy().ends_with(".ick.new")
}

/// The storm: what it wrote, and its unanswered sends.
struct Storm {
    model: State,
    sent: std::collections::VecDeque<(Vec<u8>, Vec<u8>)>,
}

impl Storm {
    fn step(&mut self, rig: &mut Rig, client: &mut Client) {
        while self.sent.len() < PIPELINE {
            let n = self.model.len() + self.sent.len();
            let (key, value) = (format!("s:{n}").into_bytes(), padded("s", n, VALUE));
            rig.send(client, &[b"SET", &key, &value]);
            self.sent.push_back((key, value));
        }
        rig.step().expect("a served step");
        while let Some(reply) = rig.recv(client) {
            assert_eq!(reply, b"+OK\r\n");
            let (key, value) = self.sent.pop_front().expect("a sent command");
            self.model.insert(key, value);
        }
    }
}

/// When the log directory's held barriers are let through.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lands {
    AfterTheCommit,
    AtTheStaging,
}

/// One run's engagement, and what the boot over its cut said.
struct Run {
    /// Segments the list names, and the footer's last record's.
    list: Vec<SegmentId>,
    end: SegmentId,
    /// The active segment's entry was owed at the staging, and at the commit.
    owed_staged: bool,
    owed: bool,
    /// The commit oracle's verdict of the staged list.
    staged: Option<String>,
    boot: Result<(), String>,
    /// The commit oracle's verdict, its gate clause apart: the end was durable
    /// ahead of the hold.
    commit: Option<String>,
}

/// Where the log's queue ends, packed: its segment is that of the last record
/// sealed.
fn queued_end(stats: &inf_server::DurableStats) -> u64 {
    stats.last_durable_lsn + stats.watermark_lag_lsn
}

/// Whether the active segment's entry is owed.
fn active_owed(rig: &Rig, shard: &Path) -> bool {
    let active = Lsn::from_u64(queued_end(&rig.stats())).segment;
    !rig.fs.disk.name_durable(&shard.join("log").join(segment_file_name(active)))
}

fn run(seed: u64, lands: Lands) -> Run {
    let (mut rig, mut client, preload) = Rig::loaded(shape(seed));
    let mut storm = Storm { model: State::new(), sent: std::collections::VecDeque::new() };
    rig.ok(&mut client, &[b"INF.CKPT"]);
    rig.until("the walk", |rig| rig.stats().ckpt_in_progress == 1).expect("a served step");
    let footers = rig.stats().ckpt_end_syncs;
    while rig.stats().ckpt_end_syncs == footers {
        storm.step(&mut rig, &mut client);
    }
    // The last record before the footer is sealed by the first LOG step that
    // leaves no more staged than were staged since.
    let through = rig.stats().records_appended;
    rig.fs.disk.hold_barriers(Some(is_image_or_held_dir));
    let sealed = |rig: &Rig| rig.stats().records_appended - rig.stats().records_staged;
    while sealed(&rig) < through {
        storm.step(&mut rig, &mut client);
    }
    let end = queued_end(&rig.stats());
    // The end durable first: the ledger folds in order, behind the held.
    while rig.stats().last_durable_lsn < end {
        storm.step(&mut rig, &mut client);
    }
    rig.fs.arm(|faults| faults.hold_dir = Some("log"));
    let by = rig.clock.now().saturating_add(Nanos(2_000_000_000));
    let rotations = rig.stats().segment_rotations;
    while rig.stats().segment_rotations < rotations + 2 && rig.clock.now() < by {
        storm.step(&mut rig, &mut client);
    }
    // The image's barrier alone is let through: the swap's own follow.
    rig.fs.disk.hold_barriers(Some(is_held_dir));
    let shard = PathBuf::from("node").join("shard-0");
    let staging = |rig: &Rig| commit::staged_list(&rig.fs.disk, &shard);
    assert!(rig.ends_in(ENDS_IN, |rig| staging(rig).is_some()), "seed {seed}: never staged");
    let owed_staged = active_owed(&rig, &shard);
    let list = staging(&rig).expect("a staged list");
    let staged = commit::judge_staged(0, &list, &rig.fs.disk);
    if lands == Lands::AtTheStaging {
        // The held barrier is a stand-in file's: what it stands for lands.
        rig.fs.disk.sync_dir(&shard.join("log")).expect("the log directory's barrier");
        rig.fs.disk.hold_barriers(None);
    }
    let committed = rig.ends_in(ENDS_IN, |rig| rig.published() == COMMITTED);
    assert!(committed, "seed {seed}: the swap never committed");
    let named = read_unit(&rig.fs.disk, &shard).expect("MANIFEST").expect("a MANIFEST");
    let commit = commit::judge(0, Some(end), end, &rig.fs.disk).map(|(_, what)| what);
    let owed = active_owed(&rig, &shard);
    rig.fs.disk.hold_barriers(None);
    let boot = match rig.cut_and_reboot() {
        Ok(mut rig) => {
            rig.holds(&preload);
            Ok(())
        }
        Err(refused) => Err(refused.to_string()),
    };
    let end = Lsn::from_u64(end).segment;
    Run { list: named.segments, end, owed_staged, owed, staged, boot, commit }
}

#[test]
fn a_manifest_lists_the_durable_log() {
    let (mut owed, mut past_begin, mut judged) = (0u64, 0u64, Vec::new());
    for seed in 0..SEEDS {
        let run = run(seed, Lands::AfterTheCommit);
        owed += u64::from(run.owed);
        past_begin += u64::from(run.end > run.list[0]);
        let last = *run.list.last().expect("a list");
        assert!(last >= run.end, "seed {seed}: the list ends at {last:?}, the image {:?}", run.end);
        if let Err(refused) = run.boot {
            let (list, commit) = (run.list, run.commit);
            panic!("seed {seed}: the boot refused the list {list:?}: {refused}; {commit:?}");
        }
        judged.extend(run.commit.map(|what| format!("seed {seed}: {what}")));
    }
    assert!(judged.is_empty(), "{}", judged.join("\n"));
    assert!(owed > 0, "VACUOUS active-entry-owed: every seed's active segment was durably named");
    assert!(past_begin > 0, "VACUOUS end-past-begin: no end left its begin's segment");
}

/// The next segments' names land once the MANIFEST is staged: what it lists is
/// judged there, since the commit finds every name durable.
#[test]
fn a_list_is_durable_where_it_is_staged() {
    let (mut engaged, mut judged) = (0u64, Vec::new());
    for seed in 0..SEEDS {
        let run = run(seed, Lands::AtTheStaging);
        engaged += u64::from(run.owed_staged && !run.owed);
        judged.extend(run.staged.map(|what| format!("seed {seed}: {what}")));
    }
    assert!(judged.is_empty(), "{}", judged.join("\n"));
    assert!(engaged > 0, "VACUOUS landed-after-staging: no name landed behind the staged list");
}

/// The sweeps' own reading of a staged list, planted: no sweep leaves a listed
/// segment's name owed at a staging, so a MANIFEST that names one is staged by
/// hand while the swap is open.
#[test]
fn a_sweeps_reading_of_a_staged_list_is_red() {
    let (mut life, mut client, _storm, _log) =
        loaded(&Shape::everysec(0), &TraceObserver::default());
    // A report to push to: one clean run's.
    let mut report = super::super::run_durable_scenario(&DurableScenario::m2_durable(0));
    assert!(report.violations.is_empty());
    let mut oracle = commit::CommitOracle::new(0, 1);
    oracle.sample(&crate::durable::StepStats::read(&life.node), &life.disk, &mut report);
    let footers = life.footers();
    client.send(&mut life.node, &[b"INF.CKPT"]);
    while life.footers() == footers {
        life.step();
        oracle.sample(&crate::durable::StepStats::read(&life.node), &life.disk, &mut report);
    }
    assert!(report.violations.is_empty(), "nothing is staged yet");
    let shard = PathBuf::from("node").join("shard-0");
    let named = read_unit(&life.disk, &shard).expect("MANIFEST").expect("a MANIFEST");
    let (image, key_hash) = (named.image.expect("an image"), KeyHashId::from_u64(named.key_hash));
    let past = UnitFixture {
        last_segment: SegmentId(9_999),
        ..UnitFixture::new(image, named.start, key_hash)
    };
    let aside = PathBuf::from("node").join("aside");
    life.disk.create_dir_all(&aside).expect("a directory beside the shard's");
    write_unit(&life.disk, &aside, &past).expect("a unit");
    // The disk renames inside one directory alone, so its bytes are staged.
    let written = life.disk.open_read(&aside.join(MANIFEST_FILE)).expect("the unit aside");
    let mut bytes = vec![0; written.file_size().expect("a size") as usize];
    assert_eq!(written.read_at(0, &mut bytes).expect("a read"), bytes.len());
    let mut staged = life.disk.create_meta(&shard.join(MANIFEST_STAGING_FILE)).expect("staged");
    staged.write_at(0, &bytes).expect("staged whole");
    oracle.sample(&crate::durable::StepStats::read(&life.node), &life.disk, &mut report);
    let red = report.violations.iter().filter(|what| what.contains("ckpt-staged-owed")).count();
    assert_eq!(red, 1, "VACUOUS staged-reading: {:?}", report.violations);
}

/// The other directory alone: the log's names are durable and the `.ick`'s is
/// owed. The swap stages nothing for it, and a cut leaves the old unit whole.
#[test]
fn a_swap_waits_for_its_images_directory() {
    const HELD: Nanos = Nanos(1_500_000_000);
    let mut past_begin = 0u64;
    for seed in 0..SEEDS {
        let (mut rig, mut client, preload) = Rig::loaded(shape(seed));
        let mut storm = Storm { model: State::new(), sent: std::collections::VecDeque::new() };
        rig.ok(&mut client, &[b"INF.CKPT"]);
        rig.until("the walk", |rig| rig.stats().ckpt_in_progress == 1).expect("a served step");
        rig.fs.arm(|faults| faults.hold_dir = Some("ckpt"));
        rig.fs.disk.hold_barriers(Some(is_held_dir));
        let (footers, rotations) = (rig.stats().ckpt_end_syncs, rig.stats().segment_rotations);
        while rig.stats().ckpt_end_syncs == footers {
            storm.step(&mut rig, &mut client);
        }
        let at_footer = rig.stats();
        let by = rig.clock.now().saturating_add(HELD);
        while rig.clock.now() < by {
            storm.step(&mut rig, &mut client);
        }
        // The log is durable past the end and its next segments are named.
        let stats = rig.stats();
        assert!(stats.last_durable_lsn > queued_end(&at_footer), "VACUOUS end-durable");
        assert!(stats.segment_rotations > at_footer.segment_rotations, "VACUOUS rotated-past");
        past_begin += u64::from(at_footer.segment_rotations > rotations);
        assert_eq!(rig.published(), 1, "seed {seed}: published with the image's name owed");
        rig.fs.disk.hold_barriers(None);
        let mut rig = match rig.cut_and_reboot() {
            Ok(rig) => rig,
            Err(refused) => panic!("seed {seed}: the boot refused the old unit: {refused}"),
        };
        rig.holds(&preload);
    }
    assert!(past_begin > 0, "VACUOUS end-past-begin: no footer left its begin's segment");
}
