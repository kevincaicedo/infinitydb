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
//! cut is.

use inf_log::{Lsn, SegmentId, segment_file_name};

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

/// One run's engagement, and what the boot over its cut said.
struct Run {
    /// Segments the list names, and the footer's last record's.
    list: Vec<SegmentId>,
    end: SegmentId,
    /// The active segment's entry was owed at the commit.
    owed: bool,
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

fn run(seed: u64) -> Run {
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
    let committed = rig.ends_in(ENDS_IN, |rig| rig.published() == COMMITTED);
    assert!(committed, "seed {seed}: the swap never committed");
    let shard = PathBuf::from("node").join("shard-0");
    let named = read_manifest(&rig.fs.disk, &shard).expect("MANIFEST").expect("a MANIFEST");
    let active = Lsn::from_u64(queued_end(&rig.stats())).segment;
    let commit = super::super::commit::judge(0, Some(end), end, &rig.fs.disk);
    let owed = !rig.fs.disk.name_durable(&shard.join("log").join(segment_file_name(active)));
    rig.fs.disk.hold_barriers(None);
    let boot = match rig.cut_and_reboot() {
        Ok(mut rig) => {
            rig.holds(&preload);
            Ok(())
        }
        Err(refused) => Err(refused.to_string()),
    };
    Run { list: named.segments, end: Lsn::from_u64(end).segment, owed, boot, commit }
}

#[test]
fn a_manifest_lists_the_durable_log() {
    let (mut owed, mut past_begin, mut judged) = (0u64, 0u64, Vec::new());
    for seed in 0..SEEDS {
        let run = run(seed);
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
