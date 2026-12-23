//! A dropped namespace's files are swept behind the barrier of the `META` that
//! dropped it (ADR-0243 D2).

use inf_foundation::fault::{self, FaultSpec};
use inf_log::fault::DIR_FSYNC_FAIL;

use super::*;

const BLOB: Entry = Entry::blob("blob");
/// Steps cut into the boot: its recovery sweeps in the first.
const BOOT_STEPS: u32 = 40;

fn any_extent(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "iblob")
}

/// The first life, stopped by its own `DROP`: `META` renamed, the barrier on
/// its directory failed, the namespace's one file in place.
fn a_drop_stopped_at_its_barrier(io_mode: SegmentIoMode) -> Rig {
    let mut rig = settled_with(io_mode, WITH_BLOBS);
    rig.write(BLOB);
    rig.settle();
    rig.until("the blob durable", |rig| {
        names_key(&rig.disk, BLOB) && rig.uncovered_with_data().is_empty()
    });
    let extents = rig.disk.names_where(any_extent);
    let [extent] = extents.as_slice() else { panic!("one extent, not {extents:?}") };
    assert!(rig.disk.name_durable(extent), "VACUOUS: the extent's name is not durable");
    let life = rig.life.as_mut().expect("a live node");
    let mut admin = MiniClient::connect(&mut life.node, 0);
    fault::arm(DIR_FSYNC_FAIL, FaultSpec::Nth(1));
    admin.send(&mut life.node, &[b"INF.NS", b"DROP", BLOB.class.name()]);
    let stopped = (0..STEPS_MAX).find_map(|_| life.step().err());
    fault::disarm(DIR_FSYNC_FAIL);
    let stopped = stopped.expect("VACUOUS: the swap's barrier did not fail").to_string();
    assert!(stopped.contains(DIR_FSYNC_FAIL), "{stopped}");
    assert_eq!(rig.disk.names_where(any_extent), extents, "VACUOUS: swept by this life");
    rig.life = None;
    rig
}

/// What a cut's image serves of the namespace.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Left {
    /// `META` brought it back, and its key reads whole.
    Whole,
    /// It is dropped.
    Dropped,
}

fn left_by(rig: &Rig, image: &SimDisk) -> Result<Left, String> {
    let clock = Rc::new(VirtualClock::new(rig.clock.now()));
    let refused = |err: std::io::Error| format!("BOOT REFUSED after a cut: {err}");
    let mut life = Life::boot(&rig.scenario, image, &clock).map_err(refused)?;
    for _ in 0..STEPS_MAX {
        if life.node.ready() {
            break;
        }
        life.step().map_err(refused)?;
    }
    assert!(life.node.ready(), "the node is not ready after the cut in {STEPS_MAX} steps");
    let mut client = MiniClient::connect(&mut life.node, 0);
    let mut ask = |argv: &[&[u8]]| {
        let (node, rng, clock) = (&mut life.node, &mut life.rng, &life.clock);
        let reply = client.call(node, rng, clock, &life.disk, life.step_ns_max, argv);
        reply.expect("step").expect("a reply")
    };
    if ask(&[b"INF.NS", b"USE", BLOB.class.name()]).starts_with(b"-") {
        return Ok(Left::Dropped);
    }
    let read = ask(&[b"GET", BLOB.key.as_bytes()]);
    if read == bulk(&BLOB.value()) {
        return Ok(Left::Whole);
    }
    Err(format!("A LIVE KEY'S VALUE IS GONE: {} reads {}", BLOB.key, read.escape_ascii()))
}

/// Cuts the disk under every draw: how many images brought the namespace back
/// and how many dropped it, and the first red.
fn cut(rig: &Rig, step: u32, seen: &mut BTreeSet<u64>, counts: &mut [u32; 2]) -> Option<String> {
    for draw in 0..DRAWS {
        let image = rig.disk.cut_copy(draw);
        if !seen.insert(image.image_digest()) {
            continue;
        }
        match left_by(rig, &image) {
            Ok(Left::Whole) => counts[0] += 1,
            Ok(Left::Dropped) => counts[1] += 1,
            Err(red) => return Some(format!("step {step} draw {draw}: {red}")),
        }
    }
    None
}

/// The tombstone a boot reads may be in the cache alone, so it sweeps behind
/// that catalog's barrier: a cut brings the namespace back whole or not at
/// all. It is swept in the end.
#[test]
fn a_dropped_namespaces_files_go_behind_the_catalogs_barrier() {
    let mut red = Vec::new();
    for io_mode in [SegmentIoMode::Buffered, SegmentIoMode::Direct] {
        let mut rig = a_drop_stopped_at_its_barrier(io_mode);
        let (mut seen, mut stop) = (BTreeSet::new(), [0; 2]);
        let refused = cut(&rig, 0, &mut seen, &mut stop);
        assert_eq!(refused, None, "the control: the stop's own cuts");
        assert!(stop[0] > 0, "VACUOUS: no cut brought the namespace back");
        assert!(stop[1] > 0, "VACUOUS: no cut kept the drop");
        rig.record.classes = LOG;
        rig.begin();
        let mut boot = [0; 2];
        let mut found = None;
        for step in 1..=BOOT_STEPS {
            rig.step();
            found = cut(&rig, step, &mut seen, &mut boot);
            if found.is_some() {
                break;
            }
        }
        println!("boot-order drop {io_mode:?}: stop={stop:?} boot={boot:?} red={found:?}");
        if let Some(found) = found {
            red.push(format!("{io_mode:?}: {found}"));
            continue;
        }
        assert_eq!(rig.disk.names_where(any_extent), Vec::<PathBuf>::new(), "never swept");
    }
    assert!(red.is_empty(), "{}", red.join("; "));
}

/// A boot whose catalog's barrier fails is refused, and touches nothing.
#[test]
fn a_boot_whose_catalogs_barrier_fails_is_refused() {
    let rig = a_drop_stopped_at_its_barrier(SegmentIoMode::Buffered);
    let extents = rig.disk.names_where(any_extent);
    fault::arm(DIR_FSYNC_FAIL, FaultSpec::Nth(1));
    let booted = Life::boot(&rig.scenario, &rig.disk, &rig.clock);
    fault::disarm(DIR_FSYNC_FAIL);
    let refused = booted.err().expect("a refused boot").to_string();
    assert!(refused.contains(DIR_FSYNC_FAIL), "{refused}");
    assert_eq!(rig.disk.names_where(any_extent), extents);
}
