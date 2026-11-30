//! What a swap that waits for the log waits on.
//!
//! The gate waits for a barrier, never for a tick: the slice that pushes the
//! footer owes the log's sync at once (ADR-0221 D2). A quiet `everysec` cell
//! has no other barrier to come, so without it the swap, and a stop's
//! checkpoint, stand until the next tick, up to a second away.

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
        let committed = life.clock.now();
        if committed >= tick.saturating_add(TICK) {
            let waited = committed.0.saturating_sub(footer.at.0) / 1_000_000;
            late.push(format!("seed {seed:#x}: {waited} ms after its footer"));
        }
    }
    assert!(late.is_empty(), "a tick's barrier ended the swap:\n{}", late.join("\n"));
    assert!(engaged > 0, "VACUOUS end-durable-at-the-footer: no seed's end waited for a barrier");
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
