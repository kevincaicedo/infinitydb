//! What a swap that waits for the log waits on.
//!
//! The gate waits for a barrier, never for a tick: the slice that pushes the
//! footer owes the log's sync at once (ADR-0221 D2). A quiet `everysec` cell
//! has no other barrier to come, so without it the swap, and a stop's
//! checkpoint, stand until the next tick, up to a second away. A swap that a
//! slow barrier holds is counted and timed, and a request made meanwhile is
//! latched, never stacked.

use inf_server::StopPhase;

use super::*;

/// The seeds each row sweeps.
const SEEDS: u64 = 16;
/// The tick's period.
const TICK: Nanos = Nanos(1_000_000_000);
/// How far the next tick is, at least, where the footer is pushed.
const TICK_AHEAD: Nanos = Nanos(400_000_000);
/// A walk of a quarter second: whole between two ticks.
const PACE: u32 = 250_000;

fn shape(seed: u64) -> Shape {
    Shape { pace: PACE, ..Shape::everysec(seed) }
}

/// Steps to the next everysec tick of a clean cell and answers its time.
fn to_the_tick(life: &mut Life) -> Nanos {
    let ticks = life.stats().everysec_idle_ticks;
    life.until("an idle tick", |life| life.stats().everysec_idle_ticks > ticks);
    life.clock.now()
}

/// What the log owes where the footer is pushed and no tick is near.
struct Footer {
    at: Nanos,
    /// The log's end, past the durable one.
    written: u64,
}

impl Footer {
    /// Read in the step that pushed it.
    fn read(life: &Life, log: &Log, tick: Nanos) -> Footer {
        let at = life.clock.now();
        assert!(
            at.saturating_add(TICK_AHEAD) < tick.saturating_add(TICK),
            "VACUOUS footer-near-a-tick: pushed {} ms after one",
            at.0.saturating_sub(tick.0) / 1_000_000
        );
        let written = log.read(&life.disk).last().map_or(0, |(lsn, _)| *lsn);
        Footer { at, written }
    }
}

/// The last write stands before the footer, the tick most of a second away:
/// the swap commits before it.
#[test]
fn a_quiet_cells_swap_waits_for_no_tick() {
    let (mut engaged, mut late) = (0u64, Vec::new());
    for seed in 0..SEEDS {
        let shape = shape(seed);
        let observer = TraceObserver::default();
        let (mut life, mut client, mut storm, log) = loaded(&shape, &observer);
        let tick = to_the_tick(&mut life);
        life.ok(&mut client, &[b"INF.CKPT"]);
        let footers = life.footers();
        while life.footers() == footers {
            let argv = storm.next(&life);
            let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
            let reply = life.call(&mut client, &argv);
            assert!(!reply.starts_with(b"-"), "a storm command answered {reply:?}");
        }
        let footer = Footer::read(&life, &log, tick);
        engaged += u64::from(life.stats().last_durable_lsn <= footer.written);
        life.until("the swap", |life| life.stats().manifests_published == WATCHED_CKPT);
        let asked = life.footers() - footers;
        assert_eq!(asked, 1, "seed {seed:#x}: the checkpoint asked for {asked} syncs");
        let committed = life.clock.now();
        if committed >= tick.saturating_add(TICK) {
            let waited = committed.0.saturating_sub(footer.at.0) / 1_000_000;
            late.push(format!("seed {seed:#x}: {waited} ms after its footer"));
        }
    }
    assert!(late.is_empty(), "a tick's barrier ended the swap:\n{}", late.join("\n"));
    assert!(engaged > 0, "VACUOUS end-durable-at-the-footer: no seed's end waited for a barrier");
}

/// A walk of some 60 ms, begun this long ahead of a tick.
const SHORT_WALK: u32 = 1_000_000;
const AHEAD_OF_A_TICK: Nanos = Nanos(30_000_000);
/// How far the tick after that one is, at least, where the footer is pushed.
const TICK_FAR: Nanos = Nanos(900_000_000);

/// A quiet cell's checkpoint, begun just ahead of a tick: that tick's barrier
/// is its marker's, and the next is a second away. Answers the next one's
/// time.
fn begun_ahead_of_a_tick(seed: u64) -> (Life, MiniClient, Nanos) {
    let shape = Shape { pace: SHORT_WALK, ..Shape::everysec(seed) };
    let (mut life, mut client, _storm, _log) = loaded(&shape, &TraceObserver::default());
    let tick = to_the_tick(&mut life);
    life.run_for(Nanos(TICK.0 - AHEAD_OF_A_TICK.0));
    life.ok(&mut client, &[b"INF.CKPT"]);
    // A write sent before a step is read whole in it.
    life.node.nets[0].borrow_mut().deliver_whole();
    (life, client, tick.saturating_add(TICK).saturating_add(TICK))
}

/// Every record staged is in a queued frame, and every queued byte durable.
fn all_durable(life: &Life) -> bool {
    let stats = life.stats();
    stats.records_staged == 0 && stats.watermark_lag_lsn == 0
}

/// The steps from a request's answer to the one that pushes its footer, where
/// no write stands between them.
fn steps_to_the_footer(seed: u64) -> u32 {
    let (mut life, _client, _) = begun_ahead_of_a_tick(seed);
    let footers = life.footers();
    for step in 1..STEPS_MAX {
        life.step();
        if life.footers() > footers {
            return step;
        }
    }
    panic!("stalled: the footer");
}

/// The one write the log does not hold durable is staged in the footer's own
/// iteration: it is in the builder and in no queued frame, and the image's
/// end is past it. The footer's sync owes the frame that seals it too, so the
/// swap commits before the tick. No barrier is held, and a run without the
/// write finds the iteration.
#[test]
fn a_write_in_the_footers_own_iteration_waits_for_no_tick() {
    let (mut engaged, mut late) = (0u64, Vec::new());
    for seed in 0..SEEDS {
        let steps = steps_to_the_footer(seed);
        let (mut life, mut client, next) = begun_ahead_of_a_tick(seed);
        let before = life.footers();
        for _ in 1..steps {
            life.step();
        }
        assert!(all_durable(&life), "VACUOUS durable-before-it: seed {seed:#x}");
        let records = life.stats().records_appended;
        client.send(&mut life.node, &[b"SET", b"last", b"v"]);
        life.step();
        let footer = life.clock.now();
        assert_eq!(life.footers(), before + 1, "VACUOUS footer's-own: seed {seed:#x}");
        let staged = life.stats().records_appended - records;
        assert_eq!(staged, 1, "VACUOUS staged-in-it: seed {seed:#x}");
        assert!(!all_durable(&life), "VACUOUS undurable: seed {seed:#x}");
        // A device that stalls the image's writes may bring the tick near.
        if footer.saturating_add(TICK_FAR) >= next {
            continue;
        }
        engaged += 1;
        life.until("the swap", |life| life.stats().manifests_published == WATCHED_CKPT);
        let committed = life.clock.now();
        if committed >= footer.saturating_add(TICK_FAR) {
            let waited = committed.0.saturating_sub(footer.0) / 1_000_000;
            late.push(format!("seed {seed:#x}: {waited} ms after its footer"));
        }
    }
    assert!(late.is_empty(), "a tick's barrier ended the swap:\n{}", late.join("\n"));
    assert!(engaged > SEEDS / 2, "VACUOUS tick-far: {engaged} of {SEEDS} seeds");
}

/// A stop in that window: its checkpoint publishes before the tick, and the
/// cell drains clean.
#[test]
fn a_stops_checkpoint_waits_for_no_tick() {
    let mut late = Vec::new();
    for seed in 0..SEEDS {
        let shape = shape(seed);
        let observer = TraceObserver::default();
        let (mut life, mut client, mut storm, _log) = loaded(&shape, &observer);
        let tick = to_the_tick(&mut life);
        for _ in 0..4 {
            let argv = storm.next(&life);
            let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
            let reply = life.call(&mut client, &argv);
            assert!(!reply.starts_with(b"-"), "a storm command answered {reply:?}");
        }
        let published = life.stats().manifests_published;
        life.node.plane_mut(0).request_stop();
        life.until("the cell's quiet", |life| life.node.plane(0).stop_phase() == StopPhase::Quiet);
        life.node.plane_mut(0).finish_stop();
        life.until("the drain", |life| life.node.plane(0).stop_phase() == StopPhase::Drained);
        assert_eq!(life.stats().manifests_published, published + 1, "the stop's checkpoint");
        let drained = life.clock.now();
        if drained >= tick.saturating_add(TICK) {
            late.push(format!(
                "seed {seed:#x}: {} ms after the tick",
                (drained.0 - tick.0) / 1_000_000
            ));
        }
    }
    assert!(late.is_empty(), "a tick's barrier ended the stop's checkpoint:\n{}", late.join("\n"));
}

/// Drives the storm, one write at a time, to the step that pushes a footer.
fn to_the_footer(life: &mut Life, client: &mut MiniClient, storm: &mut impl Load) {
    let (footers, mut answered) = (life.footers(), true);
    while life.footers() == footers {
        if std::mem::take(&mut answered) {
            let argv = storm.next(life);
            let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
            client.send(&mut life.node, &argv);
        }
        life.step();
        while let Some(reply) = client.recv(&mut life.node) {
            assert!(!reply.starts_with(b"-"), "a storm command answered {reply:?}");
            answered = true;
        }
    }
}

/// A walk captures a key once: a write behind its cursor is in no image of
/// it. So a request made mid-walk is answered by the next walk's commit.
#[test]
fn a_request_made_mid_walk_is_answered_by_the_next_walk() {
    const MID_WALK: Nanos = Nanos(50_000_000);
    const WAIT: &[&[u8]] = &[b"INF.CKPT", b"WAIT"];
    for seed in 0..4 {
        let (mut life, mut first, _storm, _log) = loaded(&shape(seed), &TraceObserver::default());
        let mut second = life.client();
        first.send(&mut life.node, WAIT);
        life.until("the walk", |life| life.stats().ckpt_in_progress == 1);
        life.run_for(MID_WALK);
        assert_eq!(life.stats().ckpt_in_progress, 1, "VACUOUS mid-walk: seed {seed}");
        second.send(&mut life.node, WAIT);
        life.until("the first commit", |life| life.stats().manifests_published == WATCHED_CKPT);
        life.until("the next walk", |life| life.stats().ckpt_in_progress == 1);
        life.run_for(MID_WALK);
        assert_eq!(life.stats().manifests_published, WATCHED_CKPT, "VACUOUS next-walk: {seed}");
        assert!(first.recv(&mut life.node).is_some(), "seed {seed}: the first is answered");
        let early = second.recv(&mut life.node);
        assert!(early.is_none(), "seed {seed}: answered by the walk it arrived in: {early:?}");
        life.until("the next commit", |life| life.stats().manifests_published > WATCHED_CKPT);
        life.run_for(MID_WALK);
        let reply = second.recv(&mut life.node).expect("the second is answered");
        assert!(!reply.starts_with(b"-"), "seed {seed}: the second answered {reply:?}");
    }
}

/// The log's barriers kept queued from the footer on: the swap stands at the
/// gate and nothing else of the cell does. A second request finds it there:
/// nothing begins until the first commits, and each request is answered.
#[test]
fn a_held_swap_is_counted_and_a_second_request_waits_for_it() {
    const HELD: Nanos = Nanos(1_500_000_000);
    const WAIT: &[&[u8]] = &[b"INF.CKPT", b"WAIT"];
    for seed in 0..4 {
        let shape = shape(seed);
        let observer = TraceObserver::default();
        let (mut life, mut first, mut storm, _log) = loaded(&shape, &observer);
        let mut second = life.client();
        let before = life.stats();
        assert_eq!(before.ckpt_gate_waits, 0, "the base's end was durable at its footer");
        let (mut writes, mut again) = (life.client(), life.client());
        first.send(&mut life.node, WAIT);
        to_the_footer(&mut life, &mut writes, &mut storm);
        let footer = life.clock.now();
        life.disk.hold_barriers(Some(is_log));
        life.until("the gate", |life| life.stats().ckpt_gate_waits == 1);
        let named = life.clock.now();
        second.send(&mut life.node, WAIT);
        let staged = life.stats().records_appended;
        life.run_for(HELD);
        let held = life.stats();
        assert_eq!(held.manifests_published, 1, "seed {seed}: published past the gate");
        assert_eq!(held.ckpt_in_progress, 0, "seed {seed}: a second transition began");
        assert_eq!(held.records_appended, staged, "seed {seed}: a marker behind an open swap");
        assert_eq!(held.ckpt_gate_waits, 1, "seed {seed}: one wait, however long");
        assert!(first.recv(&mut life.node).is_none(), "seed {seed}: answered before the commit");
        life.disk.hold_barriers(None);
        let lifted = life.clock.now();
        life.until("the swap", |life| life.stats().manifests_published == WATCHED_CKPT);
        let (committed, stats) = (life.clock.now(), life.stats());
        // The wait, named to covered, and the sync, footer to covered.
        let within = |ns: u64, from: Nanos| {
            let least = lifted.0.saturating_sub(from.0);
            let most = committed.0.saturating_sub(from.0);
            assert!((least..=most).contains(&ns), "seed {seed}: {ns} ns, not {least} to {most}");
        };
        within(stats.ckpt_gate_wait_ns_sum, named);
        let longest = stats.ckpt_gate_wait_ns_sum;
        assert_eq!(stats.ckpt_gate_wait_ns_max, longest, "one wait");
        within(stats.ckpt_end_sync_ns_sum - before.ckpt_end_sync_ns_sum, footer);
        // Held a second time, and for less: the sum is above the longest.
        to_the_footer(&mut life, &mut again, &mut storm);
        life.disk.hold_barriers(Some(is_log));
        life.until("the gate again", |life| life.stats().ckpt_gate_waits == 2);
        life.run_for(TICK_AHEAD);
        life.disk.hold_barriers(None);
        life.until("the second request's commit", |life| {
            life.stats().manifests_published == WATCHED_CKPT + 1
        });
        life.run_for(Nanos(100_000_000));
        for (client, which) in [(&mut first, "first"), (&mut second, "second")] {
            let reply = client.recv(&mut life.node).expect(which);
            assert!(!reply.starts_with(b"-"), "seed {seed}: the {which} answered {reply:?}");
        }
        assert_eq!(life.stats().manifests_published, WATCHED_CKPT + 1, "seed {seed}: one each");
        let stats = life.stats();
        assert!(stats.ckpt_gate_wait_ns_sum > stats.ckpt_gate_wait_ns_max, "two waits");
        assert_eq!(stats.ckpt_gate_wait_ns_max, longest, "the longer wait");
        let info = life.call(&mut first, &[b"INFO", b"persistence"]);
        assert_told(
            &info,
            &stats,
            &life.stats(),
            &[
                "ckpt_end_syncs",
                "ckpt_end_sync_ns_sum",
                "ckpt_gate_waits",
                "ckpt_gate_wait_ns_max",
                "ckpt_gate_wait_ns_sum",
            ],
        );
    }
}
