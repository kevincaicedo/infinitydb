//! A commit whose seal has not landed, at the node (ADR-0247 D3): the
//! recovery unit is not published while a tier file it would name has no
//! durable footer. The seal is held at the device, refused by a full one,
//! and met by a graceful stop.
//!
//! The device keeps a barrier by the simulated disk's hold and refuses a
//! write by `tier_write_nospace`; the unit is read from the shard's
//! `MANIFEST` and each file it names from the file itself.

use inf_foundation::fault;
use inf_log::fault::{CKPT_CREATE_FAIL, TIER_WRITE_NOSPACE};
use inf_log::manifest::{MANIFEST_FILE, Manifest};
use inf_log::tier::{SealReason, TierFooterV1, probe_tier_file};
use inf_server::{StopHold, StopPhase};

use super::*;
use crate::durable::bulk;

/// Two cells: the peer's commit names no tier file and waits for none.
const SEED: u64 = 0x2;
/// The leg whose bounds and 1 ms steps the node takes.
const LEG: LifetimesLeg = LifetimesLeg::Disk;
/// Steps a held seal is watched: about 1 s of the clock, some fifty of the
/// device's 20 ms barriers and more than any back-off of the swap.
const HELD_STEPS: u32 = 2_000;
/// Loop iterations a refused step of a checkpoint waits before it is tried
/// again (`RETRY_BACKOFF_SLICES`); a step of the clock runs at most one.
const BACKOFF_STEPS: u64 = 64;
/// Tries `HELD_STEPS` have room for, the first among them.
const TRIES_MAX: u64 = HELD_STEPS as u64 / BACKOFF_STEPS + 1;
/// Steps the fill's last flush round lands in: a barrier is 20 ms.
const FLUSH_IDLE_STEPS: u32 = 512;
const NS: &[u8] = b"a00";
const DEVICE_FULL: &[u8] = b"-DISKFULL tier device out of space (ENOSPC)\r\n";

/// A `.ick` under its final name.
fn is_image(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "ick")
}

/// A node whose cell 0 holds one tiered namespace with one tier file, active
/// and flushed, and no commit asked.
struct Rig {
    run: Run,
    scenario: DurableScenario,
    observer: TraceObserver,
    admin: MiniClient,
    client: MiniClient,
    id: u32,
    written: Vec<Vec<u8>>,
}

impl Rig {
    fn new() -> Rig {
        let scenario = scenario(SEED, LEG);
        let clock = Rc::new(VirtualClock::new(Nanos(1)));
        let observer = TraceObserver::default();
        let Ok(mut run) = new_run(&scenario, SEED, LEG, &observer, &clock) else {
            panic!("the node's boot was refused");
        };
        run.recover().expect("recovered");
        let mut admin = MiniClient::connect(&mut run.node, 0);
        assert_eq!(run.create(&mut admin, NS).expect("a reply"), OK);
        let id = run.node.plane(0).keyspace().ns_get(NS).map(|spec| spec.id.0).expect("live");
        let client = run.use_ns(0, NS).expect("USE");
        let mut rig = Rig { run, scenario, observer, admin, client, id, written: Vec::new() };
        for _ in 0..FLUSH_BATCHES_MAX {
            if rig.flushed() > 0 {
                break;
            }
            rig.write(FLUSH_BATCH);
            rig.run.idle(FLUSH_SETTLE_STEPS).expect("settled");
        }
        rig.run.idle(FLUSH_IDLE_STEPS).expect("the fill's rounds land");
        assert!(rig.flushed() > 0, "VACUOUS: no address below a walk's watermark");
        assert_eq!(rig.run.tier_files_of(id), 1, "VACUOUS: the fill made no single tier file");
        assert!(rig.footer().is_none(), "VACUOUS: the one tier file is sealed before any commit");
        rig
    }

    /// The namespace's flushed watermark on cell 0, which a walk latches: one
    /// page written confirms none of it, its last frame being partial.
    fn flushed(&self) -> u64 {
        let ks = self.run.node.plane(0).keyspace();
        let table = ks.tiered_store(inf_store::NsId(self.id)).expect("a tiered table");
        table.space().flushed().to_raw()
    }

    /// Writes `count` fresh keys of cell 0, each answered `+OK`.
    fn write(&mut self, count: usize) {
        let keys = self.run.owned_keys(0, "s", count);
        self.run.write_inline(&mut self.client, &keys).expect("written");
        self.written.extend(keys);
    }

    fn cold(&self) -> PathBuf {
        PathBuf::from("node").join("shard-0").join(format!("ns-{}", self.id)).join("cold")
    }

    /// The footer the namespace's first tier file holds, in the page cache
    /// or on the device.
    fn footer(&self) -> Option<TierFooterV1> {
        let path = self.cold().join(inf_log::tier_file_name(0));
        probe_tier_file(&self.run.disk, &path).expect("the first tier file").1
    }

    /// The recovery unit cell 0's shard names; `None` before its first.
    fn unit(&self) -> Option<Manifest> {
        let file = PathBuf::from("node").join("shard-0").join(MANIFEST_FILE);
        let payload = inf_log::meta::read_envelope(&self.run.disk, &file).expect("an envelope")?;
        Some(Manifest::decode(&payload).expect("a MANIFEST"))
    }

    /// Cell 0's unit names the first tier file, and each file it names is
    /// sealed and as long as the unit states.
    fn names_whole(&self) {
        let unit = self.unit().expect("a unit");
        let section = unit.tiers.iter().find(|section| section.ns == self.id);
        let files = &section.expect("the namespace's section").files;
        assert_eq!(files.first().map(|file| file.id), Some(0), "the commit's file: {files:?}");
        for named in files {
            let path = self.cold().join(inf_log::tier_file_name(named.id));
            let (header, footer) = probe_tier_file(&self.run.disk, &path).expect("a named file");
            let footer = footer.unwrap_or_else(|| panic!("{named:?} is named and not sealed"));
            let whole = (header.identity.base.to_raw(), footer.data_len);
            assert_eq!(whole, (named.base, named.durable_len), "{named:?} is named whole");
        }
    }

    /// Asks `argv`, a commit, and steps until its seal's footer is written:
    /// the barrier that makes it durable is held.
    fn ask_under_a_held_barrier(&mut self, argv: &[&[u8]]) {
        self.run.disk.hold_barriers(Some(is_tier_file));
        self.admin.send(&mut self.run.node, argv);
        for _ in 0..STALL_STEPS {
            if self.footer().is_some() && self.run.held(0).0 > 0 {
                let footer = self.footer().expect("read above");
                assert_eq!(footer.reason, SealReason::Commit, "VACUOUS: another cause sealed it");
                return;
            }
            self.run.step().expect("a step");
        }
        panic!("VACUOUS: the commit's seal never reached its barrier");
    }

    /// Steps `HELD_STEPS`: cell 0's unit stays `before` though the image it
    /// waits to name stands, and `judge` holds at each step.
    fn held(&mut self, before: Option<&Manifest>, mut judge: impl FnMut(&mut Rig)) {
        for step in 0..HELD_STEPS {
            assert_eq!(
                self.unit().as_ref(),
                before,
                "step {step}: a unit was published while a seal its commit asked is owed"
            );
            judge(self);
            self.run.step().expect("a step");
        }
        let images = self.run.disk.names_where(is_image);
        let on_cell_0 = |path: &PathBuf| path.starts_with(PathBuf::from("node").join("shard-0"));
        assert!(images.iter().any(on_cell_0), "VACUOUS: no image waits to be named: {images:?}");
    }

    /// The commit asked with `WAIT` is answered by nothing yet.
    fn unanswered(&mut self) {
        let reply = self.admin.recv(&mut self.run.node);
        assert!(reply.is_none(), "INF.CKPT WAIT answered over an owed seal: {reply:?}");
    }

    /// A counter of cell 0's `INFO` section.
    fn info(&mut self, section: &[u8], name: &str) -> u64 {
        let reply = self.run.call(&mut self.client, &[b"INFO", section]).expect("a reply");
        let text = String::from_utf8_lossy(&reply).into_owned();
        let value = text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
        value.and_then(|value| value.trim().parse().ok()).unwrap_or_else(|| panic!("no {name}"))
    }

    /// Every acknowledged key reads its value.
    fn reads_every_key(&mut self) {
        let value = bulk(&[b'v'; INLINE_BYTES]);
        for at in 0..self.written.len() {
            let key = self.written[at].clone();
            let reply = self.run.call(&mut self.client, &[b"GET", &key]).expect("a reply");
            assert!(reply == value, "GET {} lost its value", String::from_utf8_lossy(&key));
        }
    }

    /// Every cell asked to stop, and stepped until cell 0 waits for its stop
    /// checkpoint alone.
    fn stop_until_its_checkpoint(&mut self) {
        let cells = usize::from(self.run.report.cells);
        for cell in 0..cells {
            self.run.node.plane_mut(cell).request_stop();
        }
        let quiet = |run: &Run| {
            (0..cells).all(|cell| run.node.plane(cell).stop_phase() == StopPhase::Quiet)
        };
        self.run.step_until("every cell quiet", quiet).expect("quiet");
        for cell in 0..cells {
            self.run.node.plane_mut(cell).finish_stop();
        }
        self.run.step_until("the stop's checkpoint", waits_for_its_checkpoint).expect("waited on");
    }

    /// The stop drains, its unit names the file whole, and the node a power
    /// cut and a boot give back serves every acknowledged key.
    fn drains_and_serves(mut self) {
        graceful_stop(&mut self.run).expect("the stop drains");
        self.names_whole();
        let Rig { run, scenario, observer, written, id, .. } = self;
        let Ok(mut run) = cut_and_boot(run, &scenario, SEED, &observer) else {
            panic!("the boot after the stop was refused");
        };
        run.recover().expect("recovered");
        let admin = MiniClient::connect(&mut run.node, 0);
        let client = run.use_ns(0, NS).expect("USE after the boot");
        let mut rig = Rig { run, scenario, observer, admin, client, id, written };
        rig.reads_every_key();
        assert_eq!(rig.run.report.violations.len(), 0, "{:?}", rig.run.report.violations);
    }
}

fn waits_for_its_checkpoint(run: &Run) -> bool {
    matches!(run.node.plane(0).stop_hold(), Some(StopHold::StopCheckpoint { .. }))
}

/// The swap's gate (ADR-0247 D3): the image is named and the log durable
/// through it, and the unit waits for the one barrier the device keeps. The
/// node serves meanwhile; the barrier's landing alone ends the wait, and the
/// unit then names the file whole.
#[test]
fn a_commit_publishes_no_unit_while_a_seal_it_asked_is_owed() {
    let mut rig = Rig::new();
    let before = rig.unit();
    rig.ask_under_a_held_barrier(&[b"INF.CKPT", b"WAIT"]);
    rig.held(before.as_ref(), Rig::unanswered);
    rig.write(1);
    rig.reads_every_key();
    rig.unanswered();
    rig.run.lift_holds();
    assert_eq!(rig.run.reply(&mut rig.admin).expect("the commit's answer"), OK);
    rig.names_whole();
    rig.write(1);
    rig.reads_every_key();
    assert_eq!(rig.run.report.violations.len(), 0, "{:?}", rig.run.report.violations);
}

/// A seal a full device refuses (ADR-0063 D4, ADR-0247 D3): the commit
/// waits as long as the device is full, and `INFO` says so: a seal is owed,
/// and each try, one a back-off, is one refused round and one counted step
/// of the publication. Reads go on, a new record is refused `DISKFULL` though
/// no flush of a record failed, and the first write that lands ends both.
#[test]
fn a_seal_a_full_device_refuses_holds_the_commit_until_space_returns() {
    let mut rig = Rig::new();
    let before = rig.unit();
    fault::arm(TIER_WRITE_NOSPACE, FaultSpec::Always);
    rig.admin.send(&mut rig.run.node, &[b"INF.CKPT", b"WAIT"]);
    let refused = |_: &Run| fault::fired(TIER_WRITE_NOSPACE) > 0;
    rig.run.step_until("a refused seal", refused).expect("the commit's seal is refused");
    let aborted = |rig: &mut Rig| rig.info(b"persistence", "manifests_aborted");
    let rounds = |rig: &mut Rig| rig.info(b"tiering", "tiering_flush_write_retries");
    let (aborted0, rounds0) = (aborted(&mut rig), rounds(&mut rig));
    rig.held(before.as_ref(), Rig::unanswered);
    for (what, tries) in [
        ("refused rounds", rounds(&mut rig) - rounds0),
        ("counted steps", aborted(&mut rig) - aborted0),
    ] {
        assert!((2..=TRIES_MAX).contains(&tries), "{tries} {what} in {HELD_STEPS} steps");
    }
    assert_eq!(rig.info(b"persistence", "ckpt_commit_seals_owed"), 1, "the wait shows");
    rig.reads_every_key();
    let refused = [b"refused".to_vec()];
    let value = [b'v'; INLINE_BYTES];
    let reply = rig.run.call(&mut rig.client, &[b"SET", &refused[0], &value]).expect("a reply");
    assert_eq!(reply, DEVICE_FULL, "a write over a full device");
    rig.unanswered();
    fault::disarm(TIER_WRITE_NOSPACE);
    assert_eq!(rig.run.reply(&mut rig.admin).expect("the commit's answer"), OK);
    assert_eq!(rig.info(b"persistence", "ckpt_commit_seals_owed"), 0, "the wait is over");
    rig.names_whole();
    rig.write(1);
    rig.reads_every_key();
    assert_eq!(rig.run.report.violations.len(), 0, "{:?}", rig.run.report.violations);
}

/// A graceful stop met by a commit whose seal is in flight (ADR-0124 D2,
/// ADR-0247 D3): the stop waits for its checkpoint, which waits for the
/// barrier; the tier turn runs on, so the barrier's landing drains the stop.
#[test]
fn a_stop_during_a_commits_seal_waits_for_it_and_drains() {
    let mut rig = Rig::new();
    let before = rig.unit();
    rig.ask_under_a_held_barrier(&[b"INF.CKPT"]);
    rig.stop_until_its_checkpoint();
    rig.held(before.as_ref(), |rig| assert!(waits_for_its_checkpoint(&rig.run)));
    rig.run.lift_holds();
    rig.drains_and_serves();
}

/// The same stop over a full device: it names its hold for as long as the
/// device refuses the seal, which the process's stop deadline ends, and
/// drains once a write lands.
#[test]
fn a_stop_over_a_full_device_names_its_checkpoint_until_space_returns() {
    stop_over(TIER_WRITE_NOSPACE, "manifests_aborted");
}

/// The rule that stop keeps: one whose image's file is refused holds at the
/// same place, counts each try and drains the same way.
#[test]
fn a_stop_over_a_refused_image_holds_and_drains_the_same_way() {
    stop_over(CKPT_CREATE_FAIL, "ckpts_aborted");
}

/// A stop whose checkpoint `point` refuses a step of: held at its checkpoint
/// with no unit published, each try counted in `counter`, one a back-off,
/// and drained once the point is lifted.
fn stop_over(point: &'static str, counter: &str) {
    let mut rig = Rig::new();
    let before = rig.unit();
    fault::arm(point, FaultSpec::Always);
    rig.stop_until_its_checkpoint();
    rig.run.step_until("a refused step", |_| fault::fired(point) > 0).expect("refused");
    let counted = |rig: &Rig| {
        let plane = rig.run.node.plane(0);
        let ckpts = plane.ckpt_stats().expect("the checkpoint's counters").aborted;
        let swaps = plane.manifest_stats().expect("the swap's counters").aborted;
        if counter == "ckpts_aborted" { ckpts } else { swaps }
    };
    let from = counted(&rig);
    for _ in 0..HELD_STEPS {
        assert!(waits_for_its_checkpoint(&rig.run), "the stop left its checkpoint");
        assert_eq!(rig.unit(), before, "a unit was published over a refused step");
        rig.run.step().expect("a step");
    }
    let tries = counted(&rig) - from;
    assert!((2..=TRIES_MAX).contains(&tries), "{tries} {counter} in {HELD_STEPS} steps");
    fault::disarm(point);
    rig.drains_and_serves();
}

/// A namespace dropped while its commit's seal is owed (ADR-0247 D3): what a
/// Draining namespace owes no commit waits for, so the unit is published with
/// the barrier still held and names nothing of the namespace; the boot after
/// a cut holds no file of it, and its name is taken again.
#[test]
fn a_drop_while_a_seal_is_owed_releases_the_commit_and_leaves_no_file() {
    let mut rig = Rig::new();
    rig.ask_under_a_held_barrier(&[b"INF.CKPT", b"WAIT"]);
    let mut dropper = MiniClient::connect(&mut rig.run.node, 0);
    dropper.send(&mut rig.run.node, &[b"INF.NS", b"DROP", NS]);
    assert_eq!(rig.run.reply(&mut rig.admin).expect("the commit's answer"), OK);
    assert!(rig.run.held(0).0 > 0, "VACUOUS: the seal's barrier landed ahead of the unit");
    let unit = rig.unit().expect("a unit");
    let named = unit.tiers.iter().find(|section| section.ns == rig.id);
    assert!(named.is_none_or(|section| section.files.is_empty()), "a dropped file named");
    rig.run.lift_holds();
    assert_eq!(rig.run.reply(&mut dropper).expect("the drop's answer"), OK);
    let Rig { run, scenario, observer, id, .. } = rig;
    let Ok(mut run) = cut_and_boot(run, &scenario, SEED, &observer) else {
        panic!("the boot after the drop was refused");
    };
    run.recover().expect("recovered");
    run.idle(FLUSH_IDLE_STEPS).expect("the dropped directory's sweep");
    assert_eq!(run.tier_files_of(id), 0, "a dropped namespace's file outlived the boot");
    let mut admin = MiniClient::connect(&mut run.node, 0);
    assert_eq!(run.create(&mut admin, NS).expect("a reply"), OK, "the name is taken again");
    assert_eq!(run.report.violations.len(), 0, "{:?}", run.report.violations);
}
