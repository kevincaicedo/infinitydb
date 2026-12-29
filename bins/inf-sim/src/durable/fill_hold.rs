//! The fill hold beside an `always` write (ADR-0089 D1): a frame an owed
//! sync needs is written at once, also where that sync must wait for the
//! flush that is out and the frame's own plan carries no barrier.

use inf_foundation::time::Nanos;
use inf_log::SegmentIoMode;

use super::park::{Quiet, STEPS_MAX};
use super::{DurableScenario, MiniClient};

/// The window is far longer than the test, so a frame the hold takes is not written in it.
const FILL: inf_server::FillConfig =
    inf_server::FillConfig { window: Nanos::from_millis(100_000), target_bytes: 16 << 10 };

/// A value whose padded frame is at the target, so it is written at once.
const FULL: usize = 13 << 10;

/// Steps a cell runs after an append, for the LOG step that follows it.
const SETTLE_STEPS: u32 = 16;

fn stats(quiet: &Quiet) -> inf_server::DurableStats {
    quiet.node.plane(0).durable_stats().expect("the cell's durable plane")
}

/// A client on the namespace `name`, created at the fsync class `class`.
fn client(quiet: &mut Quiet, name: &[u8], class: &[u8]) -> MiniClient {
    let mut client = MiniClient::connect(&mut quiet.node, 0);
    let create: &[&[u8]] = &[b"INF.NS", b"CREATE", name, b"MODE", b"durable", b"FSYNC", class];
    assert_eq!(quiet.call(&mut client, create, "CREATE"), b"+OK\r\n");
    assert_eq!(quiet.call(&mut client, &[b"INF.NS", b"USE", name], "USE"), b"+OK\r\n");
    client
}

/// Steps until `reached` reads true of the cell's figures, within `STEPS_MAX`.
fn step_until(
    quiet: &mut Quiet,
    what: &str,
    reached: impl Fn(&Quiet, &inf_server::DurableStats) -> bool,
) -> inf_server::DurableStats {
    for _ in 0..STEPS_MAX {
        let now = stats(quiet);
        if reached(quiet, &now) {
            return now;
        }
        quiet.step();
    }
    panic!("VACUOUS {what}: not reached in {STEPS_MAX} steps");
}

/// Sends one `SET` of `len` bytes, steps until its record is appended, then `SETTLE_STEPS`.
fn append(quiet: &mut Quiet, client: &mut MiniClient, len: usize) -> inf_server::DurableStats {
    let before = stats(quiet).records_appended;
    client.send(&mut quiet.node, &[b"SET", b"k", &vec![b'v'; len]]);
    step_until(quiet, "write-unappended", |_, now| now.records_appended > before);
    for _ in 0..SETTLE_STEPS {
        quiet.step();
    }
    stats(quiet)
}

/// The tick's flush is out and held, and an `everysec` frame it does not cover is written
/// behind it. An `always` write then owes a sync that must wait for that flush: its frame's
/// plan carries no barrier. Oracle: the frame is written all the same, so that the flush's
/// end finds it on the device (`awaited-frame-held`). Engagement, each else its `VACUOUS`
/// line: the hold took an `everysec` frame that nothing waits for (`hold-unengaged`), the
/// tick's flush is out with no write beside it (`flush-not-out`), and the frame behind it
/// is written (`frame-unwritten`).
#[test]
fn a_frame_an_always_write_waits_for_is_not_held_for_fill() {
    let scenario = DurableScenario {
        cells: 1,
        io_mode: SegmentIoMode::Direct,
        frames_in_flight: 1,
        segment_bytes: 256 << 10,
        ckpt_interval_bytes: 0,
        ckpt_section_bound: None,
        fill: FILL,
        group: Default::default(),
        ..DurableScenario::m2_durable(1)
    };
    let mut quiet = Quiet::boot_scenario(&scenario, 0);
    let mut acked = client(&mut quiet, b"acks", b"always");
    let mut tick = client(&mut quiet, b"tick", b"everysec");
    let held = append(&mut quiet, &mut tick, 1);
    assert_eq!(held.fill_hold_open, 1, "VACUOUS hold-unengaged: no everysec frame is held");
    append(&mut quiet, &mut tick, FULL);
    let flushed = stats(&quiet).fsyncs_completed;
    step_until(&mut quiet, "tick-unflushed", |_, now| now.fsyncs_completed > flushed);

    quiet.disk.hold_barriers(Some(|_| true));
    let written = append(&mut quiet, &mut tick, FULL);
    assert_eq!(written.records_staged, 0, "VACUOUS frame-unwritten: a full frame is held");
    step_until(&mut quiet, "flush-not-out", |quiet, now| {
        quiet.node.driver(0).held_barriers().standalone > 0
            && now.fsync_entries > 0
            && now.frames_in_flight_now == 0
    });
    let behind = append(&mut quiet, &mut tick, FULL);
    assert_eq!(behind.records_staged, 0, "VACUOUS frame-unwritten: a full frame is held");
    let now = append(&mut quiet, &mut acked, 1);
    let unread = acked.recv(&mut quiet.node);
    assert_eq!(unread, None, "VACUOUS acked-under-hold: the write's flush is held");
    assert_eq!(
        (now.records_staged, now.fill_hold_open, now.frames_queued - behind.frames_queued),
        (0, 0, 1),
        "awaited-frame-held: records in the builder, the fill hold open, frames written since"
    );
    quiet.disk.hold_barriers(None);
    for _ in 0..STEPS_MAX {
        if let Some(reply) = acked.recv(&mut quiet.node) {
            assert_eq!(reply, b"+OK\r\n");
            return;
        }
        quiet.step();
    }
    panic!("the write was not acknowledged once the flush ended");
}
