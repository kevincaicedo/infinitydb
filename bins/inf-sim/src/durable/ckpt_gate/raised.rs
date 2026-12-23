//! A directory booted at a larger segment than it was written with.
//!
//! A pair below the geometry's row is refused at boot, so its operator raises
//! the segment over the directory he has: its old segments are read as they
//! are, and the recovered one, whose file ends at the old size, grows past
//! that end (ADR-0221 D3). `always` writes fill the recovered segment past it
//! and the power is cut: the boot succeeds, at both, and every acknowledged
//! value is there. The frames past the end lie on no storage the first life
//! allocated, so a write-through one among them would stand on a mapping no
//! barrier committed (ADR-0086 D4).
//!
//! The control boots the old size again. Engagement: the recovered segment
//! was written past the old size, and under `Direct` it was pre-zeroed to its
//! end when the first life was cut.

use super::*;

/// The directory's first segments, and the size it is booted at next.
const OLD_BYTES: u32 = 256 << 10;
const RAISED_BYTES: u32 = 4 << 20;
/// How long the log's barriers, held from the raised boot on, outlast the
/// first frame: the next segment's pre-zeroing ends with one, so no rotation
/// onto a ready segment ends the recovered one short of its old end.
const HOLD_PAST_FRAME: Nanos = Nanos(20_000_000);
/// Values of the first life: past the sparse first segment, so that under
/// `Direct` the active one is pre-zeroed.
const FIRST: usize = 60;
const VALUE: usize = 6 << 10;
/// Small values the second life sends at once.
const BURST: usize = 40;

/// Sends values of `sizes` at once and steps until each is acknowledged and in
/// the model. Answers the furthest offset of the segment `tail` the durable
/// log reached.
fn write(
    life: &mut Life,
    client: &mut MiniClient,
    model: &mut State,
    sizes: &[usize],
    tail: u64,
) -> u64 {
    for &bytes in sizes {
        let n = model.len();
        let (key, value) = (format!("k:{n}").into_bytes(), padded("v", n, bytes));
        client.send(&mut life.node, &[b"SET", &key, &value]);
        model.insert(key, value);
    }
    let frames = life.stats().frames_queued;
    let mut lift_at = None;
    let (mut unanswered, mut furthest) = (sizes.len(), 0);
    for _ in 0..STEPS_MAX {
        while let Some(reply) = client.recv(&mut life.node) {
            assert_eq!(reply, b"+OK\r\n");
            unanswered -= 1;
        }
        if unanswered == 0 {
            return furthest;
        }
        let now = life.clock.now();
        if lift_at.is_none() && life.stats().frames_queued > frames {
            lift_at = Some(now.saturating_add(HOLD_PAST_FRAME));
        }
        if lift_at.is_some_and(|lift| now >= lift) {
            life.disk.hold_barriers(None);
        }
        life.step();
        let at = life.stats().last_durable_lsn;
        if at >> 32 == tail {
            furthest = furthest.max(at & 0xFFFF_FFFF);
        }
    }
    panic!("stalled: {unanswered} of {} writes unanswered", sizes.len());
}

fn run(seed: u64, io_mode: SegmentIoMode, next_bytes: u32) {
    let observer = TraceObserver::default();
    let old = Shape {
        class: b"always",
        segment_bytes: OLD_BYTES,
        io_mode: Some(io_mode),
        ..Shape::everysec(seed)
    };
    let next = Shape { segment_bytes: next_bytes, ..old };
    let told = format!("seed {seed:#x} {io_mode:?} at {next_bytes}");
    let mut life = Life::first(&old, &observer);
    let mut setup = MiniClient::connect(&mut life.node, 0);
    let create: &[&[u8]] =
        &[b"INF.NS", b"CREATE", b"gate", b"MODE", b"durable", b"FSYNC", b"always"];
    life.ok(&mut setup, create);
    let (mut client, mut model) = (life.client(), State::new());
    for _ in 0..FIRST {
        write(&mut life, &mut client, &mut model, &[VALUE], 0);
    }
    // The boot's tail is the preallocated segment behind the active one:
    // under `Direct` filled, so it reads pre-zeroed to its old end.
    life.run_for(SETTLED);
    let logs = PathBuf::from("node").join("shard-0").join("log");
    let scan = scan_log_dir(&life.disk, &logs).expect("the log directory");
    let tail = u64::from(scan.segments().last().expect("a segment").0);
    let mut life = {
        let Life { node, rng, clock, disk, .. } = life;
        drop(node);
        observer.power_cut(&disk, clock.now(), seed ^ 0x9A7E_0006);
        disk.hold_barriers(Some(is_log));
        Life::boot(&next, disk, clock, rng, &observer)
    };
    let direct = io_mode == SegmentIoMode::Direct;
    let mut client = life.client();
    let ns = life.ns();
    assert_eq!(life.state(ns), model, "{told}: the first life's values");
    // One value as long as the old segment passes its end in the recovered
    // one; small frames follow, the sort a pre-zeroed segment writes through.
    let raised = next_bytes > OLD_BYTES;
    let first = if raised { OLD_BYTES as usize } else { VALUE };
    let sizes: Vec<usize> = std::iter::once(first).chain([VALUE; BURST]).collect();
    let furthest = write(&mut life, &mut client, &mut model, &sizes, tail);
    if raised {
        let past = furthest > u64::from(OLD_BYTES);
        assert!(past, "VACUOUS raised: {told}: the tail {tail} ends at {furthest}");
    }
    let mut life = life.cut_and_reboot(&next, &observer, 0x9A7E_0007);
    assert!(life.state(ns) == model, "{told}: an acknowledged value is lost");
    let mut client = life.client();
    write(&mut life, &mut client, &mut model, &[VALUE], 0);
    assert!(!direct || life.stats().io_class_configured_fua == 1, "{told}: the class");
}

/// Both modes, at the old size and past it.
#[test]
fn a_directory_booted_at_a_larger_segment_keeps_every_acknowledged_write() {
    for seed in 0..CONTROL_SEEDS {
        for io_mode in [SegmentIoMode::Buffered, SegmentIoMode::Direct] {
            run(seed, io_mode, OLD_BYTES);
            run(seed, io_mode, RAISED_BYTES);
        }
    }
}
