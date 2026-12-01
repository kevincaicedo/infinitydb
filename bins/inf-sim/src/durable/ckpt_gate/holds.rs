//! A frame a seal policy holds across the footer's push: the swap waits for
//! that frame's barrier and for no other (ADR-0221 D1).
//!
//! Each hold is engaged by its own counter, raised since the last frame was
//! sealed, with records in the builder at the step before the footer. The
//! log's barriers are then kept queued: the swap stands. They are let through
//! until the frame is durable and kept queued again, the storm writing on: the
//! swap commits with later frames past the durable log.

use super::*;

const SEEDS: u64 = 24;
/// Keys the storm writes over: the image stays the preload's size.
const REWRITTEN: usize = 64;
/// Sends a step, at most: a frame below the ring.
const BURST: usize = 8;
/// The gate's wait, read as standing.
const STANDS: Nanos = Nanos(50_000_000);
/// The bound a swap no later frame holds ends in: its own barriers', of which
/// a stall episode of the device takes 90 ms each.
const ENDS_IN: Nanos = Nanos(800_000_000);

type Waits = fn(&inf_server::DurableStats) -> u64;

/// One hold: what engages it, and its counter.
struct Held {
    shape: fn(u64) -> Shape,
    value_bytes: usize,
    namespace: &'static [&'static [u8]],
    /// What the device holds from the walk on, so the hold outlasts it.
    from_walk: Option<fn(&Path) -> bool>,
    /// Commands of `blob_bytes` values sent at the walk's begin.
    blob_bytes: Option<usize>,
    waits: Waits,
}

const PLAIN: &[&[u8]] = &[];
const BLOBS: &[&[u8]] =
    &[b"MEM-BUDGET", b"3mb", b"BLOB-THRESHOLD", b"4kb", b"TIER-IO-MODE", b"buffered"];

fn filled(scenario: DurableScenario) -> DurableScenario {
    let fill = inf_server::FillConfig { window: Nanos::from_millis(50), target_bytes: 64 << 10 };
    DurableScenario { fill, frames_in_flight: 1, ..scenario }
}

fn grouped(scenario: DurableScenario) -> DurableScenario {
    let group = inf_server::GroupHoldConfig { window: Nanos::from_millis(20) };
    DurableScenario { group, fill: Default::default(), frames_in_flight: 1, ..scenario }
}

fn rotated(scenario: DurableScenario) -> DurableScenario {
    DurableScenario { fill: Default::default(), frames_in_flight: 4, ..scenario }
}

fn fill(seed: u64) -> Shape {
    let io_mode = Some(SegmentIoMode::Direct);
    Shape { io_mode, tune: filled, pipeline: 1, ..Shape::everysec(seed) }
}

fn group(seed: u64) -> Shape {
    let io_mode = Some(SegmentIoMode::Buffered);
    Shape { class: b"always", io_mode, tune: grouped, pipeline: 8, ..Shape::everysec(seed) }
}

fn extent(seed: u64) -> Shape {
    let pace = 1_000_000;
    Shape { pace, section_bytes: 32 << 10, pipeline: 1, ..Shape::everysec(seed) }
}

fn rotation(seed: u64) -> Shape {
    Shape {
        class: b"always",
        pace: 400_000,
        io_mode: Some(SegmentIoMode::Direct),
        segment_bytes: 64 << 10,
        tune: rotated,
        pipeline: 64,
        ..Shape::everysec(seed)
    }
}

fn is_extent(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(inf_log::blob::parse_extent_file_name)
        .is_some()
}

/// The storm: its connections, each with its unanswered sends. One with none
/// sends the next burst, one connection a step, so the log takes a frame a
/// burst whatever the replies wait for.
struct Writer {
    connections: Vec<(MiniClient, usize)>,
    turn: usize,
    sent: usize,
}

impl Writer {
    fn send(&mut self, life: &mut Life, at: usize, bytes: usize) {
        let (key, value) = (format!("h:{}", self.sent % REWRITTEN), padded("h", self.sent, bytes));
        let (client, unanswered) = &mut self.connections[at];
        client.send(&mut life.node, &[b"SET", key.as_bytes(), &value]);
        self.sent += 1;
        *unanswered += 1;
    }

    fn step(&mut self, life: &mut Life, pipeline: usize, bytes: usize) {
        self.turn = (self.turn + 1) % self.connections.len();
        if self.connections[self.turn].1 == 0 {
            for _ in 0..pipeline.min(BURST) {
                self.send(life, self.turn, bytes);
            }
        }
        life.step();
        for (client, unanswered) in &mut self.connections {
            while let Some(reply) = client.recv(&mut life.node) {
                assert!(!reply.starts_with(b"-"), "a storm command answered {reply:?}");
                *unanswered -= 1;
            }
        }
    }
}

/// Whether the hold was engaged at the footer, and whether a later frame was
/// past the durable log at the commit.
fn run(held: &Held, seed: u64) -> (bool, bool) {
    let shape = (held.shape)(seed);
    let observer = TraceObserver::default();
    let mut life = Life::first(&shape, &observer);
    let mut setup = MiniClient::connect(&mut life.node, 0);
    let create: &[&[u8]] =
        &[b"INF.NS", b"CREATE", b"gate", b"MODE", b"durable", b"FSYNC", shape.class];
    life.ok(&mut setup, &[create, held.namespace].concat());
    let mut client = life.client();
    // The walk finds the log at another block of its segment each seed.
    for n in 0..KEYS + usize::try_from(seed % 16).expect("small") {
        let (key, value) = (format!("k:{n}"), padded("k", n, VALUE_BYTES));
        life.ok(&mut client, &[b"SET", key.as_bytes(), &value]);
    }
    life.base_checkpoint(&mut client);
    let connections = 1.max(shape.pipeline / BURST);
    let mut writer = Writer { connections: vec![(client, 0)], turn: 0, sent: 0 };
    while writer.connections.len() < connections {
        writer.connections.push((life.client(), 0));
    }
    life.ok(&mut setup, &[b"INF.CKPT"]);
    life.until("the walk", |life| life.stats().ckpt_in_progress == 1);
    life.disk.hold_barriers(held.from_walk);
    if let Some(bytes) = held.blob_bytes {
        writer.send(&mut life, 0, bytes);
    }
    let (footers, gated) = (life.footers(), life.stats().ckpt_gate_waits);
    let mut sealed = life.stats();
    let mut before = life.stats();
    while life.footers() == footers {
        before = life.stats();
        if before.frames_queued > sealed.frames_queued {
            sealed = before;
        }
        writer.step(&mut life, shape.pipeline, held.value_bytes);
    }
    let engaged = before.records_staged > 0
        && before.frames_queued == sealed.frames_queued
        && (held.waits)(&before) > (held.waits)(&sealed);
    // The frame, whoever held it, is the next one sealed, or the last.
    let at_footer = life.stats();
    let queued_end =
        |stats: &inf_server::DurableStats| stats.last_durable_lsn + stats.watermark_lag_lsn;
    let mut end = (at_footer.records_staged == 0).then(|| queued_end(&at_footer));
    let is_held = held.from_walk.unwrap_or(is_log);
    life.disk.hold_barriers(Some(is_held));
    let named = life.clock.now().saturating_add(Nanos(1_000_000_000));
    while life.stats().ckpt_gate_waits == gated && life.clock.now() < named {
        writer.step(&mut life, shape.pipeline, held.value_bytes);
        let now = life.stats();
        if end.is_none() && now.frames_queued > at_footer.frames_queued {
            end = Some(queued_end(&now));
        }
    }
    let stands = life.clock.now().saturating_add(STANDS);
    while life.clock.now() < stands {
        writer.step(&mut life, shape.pipeline, held.value_bytes);
        let now = life.stats();
        if end.is_none() && now.frames_queued > at_footer.frames_queued {
            end = Some(queued_end(&now));
        }
        // An end durable before the hold is one nothing waits for.
        if end.is_none_or(|end| now.last_durable_lsn < end) {
            assert_eq!(now.manifests_published, 1, "seed {seed}: published past the held frame");
        }
    }
    life.disk.hold_barriers(None);
    while end.is_none_or(|end| life.stats().last_durable_lsn < end) {
        writer.step(&mut life, shape.pipeline, held.value_bytes);
        let now = life.stats();
        if end.is_none() && now.frames_queued > at_footer.frames_queued {
            end = Some(queued_end(&now));
        }
    }
    life.disk.hold_barriers(Some(is_log));
    let by = life.clock.now().saturating_add(ENDS_IN);
    while life.stats().manifests_published == 1 {
        writer.step(&mut life, shape.pipeline, held.value_bytes);
        assert!(life.clock.now() < by, "seed {seed}: the swap waits past the held frame");
    }
    let later = life.stats().watermark_lag_lsn > 0 || life.stats().records_staged > 0;
    life.disk.hold_barriers(None);
    (engaged, later)
}

fn each_seed(held: &Held) {
    let (mut engaged, mut later) = (0u64, 0u64);
    for seed in 0..SEEDS {
        let (at_footer, past) = run(held, seed);
        engaged += u64::from(at_footer);
        later += u64::from(at_footer && past);
    }
    eprintln!("the hold engaged at {engaged} of {SEEDS} footers, a later frame at {later}");
    assert!(engaged > 0, "VACUOUS held-frame: no footer found the hold open");
    assert!(later > 0, "VACUOUS held-frame: no later frame was past the durable log");
}

#[test]
fn a_swap_waits_for_the_frame_its_fill_held() {
    each_seed(&Held {
        shape: fill,
        value_bytes: VALUE_BYTES,
        namespace: PLAIN,
        from_walk: None,
        blob_bytes: None,
        waits: |stats| stats.frame_waits_fill,
    });
}

#[test]
fn a_swap_waits_for_the_frame_its_group_held() {
    each_seed(&Held {
        shape: group,
        value_bytes: VALUE_BYTES,
        namespace: PLAIN,
        from_walk: None,
        blob_bytes: None,
        waits: |stats| stats.frame_waits_group,
    });
}

#[test]
fn a_swap_waits_for_the_frame_an_extent_held() {
    each_seed(&Held {
        shape: extent,
        value_bytes: 64,
        namespace: BLOBS,
        from_walk: Some(is_extent),
        blob_bytes: Some(5 << 10),
        waits: |stats| stats.frame_waits_extent,
    });
}

#[test]
fn a_swap_waits_for_the_frame_a_rotation_held() {
    each_seed(&Held {
        shape: rotation,
        value_bytes: 3 << 10,
        namespace: PLAIN,
        from_walk: Some(is_log),
        blob_bytes: None,
        waits: |stats| stats.frame_waits_rotation,
    });
}
