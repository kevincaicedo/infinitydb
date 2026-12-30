//! The fill hold beside a client that waits for the frame (ADR-0277 D3), on
//! both segment layouts: an `always` write whose sync must wait for the flush
//! that is out, so that the frame's own plan carries no barrier; a write the
//! staging buffer has no room for until the frame has drained; and a writer of
//! a value with an extent of its own, let in once the frame has sealed.

use inf_foundation::time::Nanos;
use inf_log::SegmentIoMode;

use super::park::{Quiet, STEPS_MAX};
use super::{DurableScenario, MiniClient};

/// The window is far longer than the test, so a frame the hold takes is not written in it.
const FILL: inf_server::FillConfig =
    inf_server::FillConfig::at(Nanos::from_millis(100_000), 16 << 10);

/// A value whose frame is past the target on either layout, so it is written at once.
const FULL: usize = 16 << 10;

/// Steps a cell runs after an append, for the LOG step that follows it.
const SETTLE_STEPS: u32 = 16;

fn stats(quiet: &Quiet) -> inf_server::DurableStats {
    quiet.node.plane(0).durable_stats().expect("the cell's durable plane")
}

/// One cell on segments of `io_mode`, its frames held by `FILL`.
fn boot(io_mode: SegmentIoMode) -> Quiet {
    let scenario = DurableScenario {
        cells: 1,
        io_mode,
        frames_in_flight: 1,
        segment_bytes: 256 << 10,
        ckpt_interval_bytes: 0,
        ckpt_section_bound: None,
        fill: FILL,
        group: Default::default(),
        ..DurableScenario::m2_durable(1)
    };
    Quiet::boot_scenario(&scenario, 0)
}

/// A client on the namespace `name`, created at the fsync class `class` and with `options`.
fn client(quiet: &mut Quiet, name: &[u8], class: &[u8], options: &[&[u8]]) -> MiniClient {
    let mut client = MiniClient::connect(&mut quiet.node, 0);
    let create: &[&[u8]] = &[b"INF.NS", b"CREATE", name, b"MODE", b"durable", b"FSYNC", class];
    assert_eq!(quiet.call(&mut client, &[create, options].concat(), "CREATE"), b"+OK\r\n");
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
fn an_always_write_behind_a_flush(io_mode: SegmentIoMode) {
    let mut quiet = boot(io_mode);
    let mut acked = client(&mut quiet, b"acks", b"always", &[]);
    let mut tick = client(&mut quiet, b"tick", b"everysec", &[]);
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

#[test]
fn a_frame_an_always_write_waits_for_is_not_held_for_fill() {
    an_always_write_behind_a_flush(SegmentIoMode::Direct);
    an_always_write_behind_a_flush(SegmentIoMode::Buffered);
}

/// A value with an extent of its own is written, and the extent's flush is held, so the frame
/// that names it waits and the window of such writers is closed. Oracle: once the flush ends
/// the frame is written, and is not held for fill in its turn (`extent-window-held`).
/// Engagement: the frame waited for the extent and for nothing else (`extent-unwaited`).
fn a_large_value_beside_the_hold(io_mode: SegmentIoMode) {
    let mut quiet = boot(io_mode);
    let tiered: &[&[u8]] =
        &[b"MEM-BUDGET", b"3mb", b"BLOB-THRESHOLD", b"4kb", b"TIER-IO-MODE", b"buffered"];
    let mut blobs = client(&mut quiet, b"blob", b"everysec", tiered);
    let before = stats(&quiet);
    quiet.disk.hold_barriers(Some(|_| true));
    blobs.send(&mut quiet.node, &[b"SET", b"k", &vec![b'v'; 8 << 10]]);
    let waits = step_until(&mut quiet, "extent-unwaited", |_, now| {
        now.frame_waits_extent > before.frame_waits_extent
    });
    assert_eq!(waits.frame_waits_fill, before.frame_waits_fill, "VACUOUS extent-unwaited");
    quiet.disk.hold_barriers(None);
    for _ in 0..STEPS_MAX {
        quiet.step();
        let now = stats(&quiet);
        assert_eq!(
            now.frame_waits_fill, before.frame_waits_fill,
            "extent-window-held: the frame that opens the window is held for fill"
        );
        if now.frames_queued > waits.frames_queued {
            return;
        }
    }
    panic!("the frame was not written in {STEPS_MAX} steps after the extent's flush");
}

#[test]
fn a_frame_large_values_wait_for_is_not_held_for_fill() {
    a_large_value_beside_the_hold(SegmentIoMode::Direct);
    a_large_value_beside_the_hold(SegmentIoMode::Buffered);
}

/// A held frame leaves too little of the staging buffer for the next write, which parks until a
/// frame has drained. Oracle: the held frame is written at once (`full-buffer-held`).
/// Engagement: the first frame was held (`hold-unengaged`), and the write parked, since it was
/// not appended with it (`write-unparked`).
fn a_write_past_the_room_left(io_mode: SegmentIoMode) {
    let mut quiet = boot(io_mode);
    let mut tick = client(&mut quiet, b"tick", b"everysec", &[]);
    let held = append(&mut quiet, &mut tick, 8 << 10);
    assert_eq!(held.fill_hold_open, 1, "VACUOUS hold-unengaged: no everysec frame is held");
    let len = usize::try_from(held.staging_capacity_bytes).expect("fits usize") - (4 << 10);
    tick.send(&mut quiet.node, &[b"SET", b"k", &vec![b'v'; len]]);
    step_until(&mut quiet, "write-unparked", |_, now| {
        now.admission_parked_total > held.admission_parked_total
    });
    for _ in 0..SETTLE_STEPS {
        quiet.step();
    }
    let now = stats(&quiet);
    assert!(
        now.frames_queued > held.frames_queued,
        "full-buffer-held: the frame a parked write waits for is held for fill"
    );
    step_until(&mut quiet, "write-unappended", |_, now| {
        now.records_appended > held.records_appended
    });
}

#[test]
fn a_frame_a_writer_waits_to_drain_is_not_held_for_fill() {
    a_write_past_the_room_left(SegmentIoMode::Direct);
    a_write_past_the_room_left(SegmentIoMode::Buffered);
}

/// A document that fits an empty staging buffer and not what a held frame leaves of it is
/// refused, `-BUSY`, and its client is on no wait list. Oracle: the frame it was refused for is
/// written at once, so the client's next try finds room (`refused-document-held`). Engagement:
/// the first frame was held (`hold-unengaged`), and the document was refused for it.
fn a_document_refused_for_a_held_frame(io_mode: SegmentIoMode) {
    let mut quiet = boot(io_mode);
    let mut docs = client(&mut quiet, b"docs", b"everysec", &[]);
    let mut tick = client(&mut quiet, b"tick", b"everysec", &[]);
    let held = append(&mut quiet, &mut tick, 8 << 10);
    assert_eq!(held.fill_hold_open, 1, "VACUOUS hold-unengaged: no everysec frame is held");
    let len = usize::try_from(held.staging_capacity_bytes).expect("fits usize") - (4 << 10);
    let text = [b"\"", &vec![b'd'; len][..], b"\""].concat();
    let set: &[&[u8]] = &[b"JSON.SET", b"d", b"$", &text];
    let refused = quiet.call(&mut docs, set, "JSON.SET");
    assert!(refused.starts_with(b"-BUSY"), "VACUOUS document-unrefused: {refused:?}");
    for _ in 0..SETTLE_STEPS {
        quiet.step();
    }
    assert!(
        stats(&quiet).frames_queued > held.frames_queued,
        "refused-document-held: the frame a document was refused for is held for fill"
    );
    assert_eq!(quiet.call(&mut docs, set, "JSON.SET again"), b"+OK\r\n");
}

#[test]
fn a_frame_a_document_was_refused_for_is_not_held_for_fill() {
    a_document_refused_for_a_held_frame(SegmentIoMode::Direct);
    a_document_refused_for_a_held_frame(SegmentIoMode::Buffered);
}
