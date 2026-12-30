//! A tiered fill over a device that stands still for three seconds: it takes
//! writes and answers no barrier, as a drive does that cleans up behind heavy
//! writes. What the budget holds in memory behind the flush (ADR-0053 D1) is on
//! the disk already, so the writers have its room, slice by slice, before one of
//! them is refused: as much as where the head follows each flush.

use std::collections::VecDeque;

use inf_foundation::rng::Entropy;
use inf_log::fs::sim::Still;

use super::held_head::{NS, select};
use super::*;

/// `mixed-audit`'s fill: its connections, their depth and its values.
const WRITERS: usize = 8;
const DEPTH: usize = 64;
const VALUE: usize = 512;
const BUDGET: u64 = 8 << 20;
/// The default `MAINTAIN-SLICE`, one step of the head.
const SLICE: u64 = 1 << 20;
/// Three times the default `TAIL-STALL-TIMEOUT`.
const STILL_NS: u64 = 3_000_000_000;
/// The writes a connection has refused in that time at most: it waits a second for
/// each, one after another, and the third finds room again.
const REFUSED_EACH: usize = 2;

/// What a fill's writers met.
#[derive(Debug, Default)]
struct Met {
    refused: usize,
    longest_ns: u64,
    /// What the budget held behind the flush as the stall began, and at its end.
    held: [u64; 2],
    /// The same as the first writer was refused.
    held_at_refusal: Option<u64>,
}

/// Head, flush and tail; all 0 before the first record.
fn ends(rig: &Rig) -> [u64; 3] {
    let keyspace = rig.node().plane(OWNER).keyspace();
    let mut tables = keyspace.tiered_namespaces();
    tables.find(|(_, table)| !table.is_empty()).map_or([0; 3], |(_, table)| {
        let space = table.space();
        [space.head(), space.flushed(), space.tail()].map(|at| at.to_raw())
    })
}

/// The fill of one seed. The device stands still once the tail is `at` bytes along,
/// and a budget more is written behind the stall.
fn fill(seed: u64, at: u64) -> Met {
    let leg = ExtentWindowLeg::Burst;
    let shape = BootShape { mesh: leg.mesh(), ..BootShape::default() };
    let mut harness = ExtentWindowScenario::m4_extent_window(SEED, leg).harness();
    harness.segment_bytes = 64 << 20;
    let mut rig = Rig::over(harness, shape, EVERYSEC, b"4kb");
    rig.rng = SplitMix64::new(seed);
    let admin = rig.connect(OWNER);
    let create: [&[u8]; 9] =
        [b"INF.NS", b"CREATE", NS, b"MODE", b"durable", b"FSYNC", EVERYSEC, b"MEM-BUDGET", b"8mb"];
    assert_eq!(rig.call(admin, &create), OK);
    let writers: Vec<usize> = (0..WRITERS).map(|_| select(&mut rig)).collect();
    let mut sent = vec![VecDeque::new(); WRITERS];
    let (mut met, mut next) = (Met::default(), 0u64);
    let (mut still_until, mut last_tail) = (None, u64::MAX);
    loop {
        let writing = ends(&rig)[2] < last_tail;
        for (of, &writer) in writers.iter().enumerate() {
            while writing && sent[of].len() < DEPTH {
                rig.send(writer, &[b"SET", format!("t:{next:014}").as_bytes(), &[b'v'; VALUE]]);
                sent[of].push_back(rig.clock.now().0);
                next += 1;
            }
        }
        if !writing && sent.iter().all(VecDeque::is_empty) {
            break;
        }
        rig.step();
        let now = rig.clock.now().0;
        for (of, &writer) in writers.iter().enumerate() {
            for reply in rig.replies(writer) {
                let waited = now - sent[of].pop_front().expect("a reply to a write");
                met.longest_ns = met.longest_ns.max(waited);
                if reply != OK {
                    assert!(reply.starts_with(b"-STALLED"), "STILL-DEVICE: {reply:?}");
                    met.refused += 1;
                }
            }
        }
        let [head, flushed, tail] = ends(&rig);
        if met.refused > 0 && met.held_at_refusal.is_none() {
            met.held_at_refusal = Some(flushed - head);
        }
        match still_until {
            None if tail >= at => {
                rig.disk.stand_still_until(now + STILL_NS, Still::Barriers);
                still_until = Some(now + STILL_NS);
                met.held[0] = flushed - head;
            }
            Some(until) if now >= until && last_tail == u64::MAX => {
                met.held[1] = flushed - head;
                last_tail = tail + BUDGET;
            }
            _ => {}
        }
    }
    rig.finish();
    met
}

#[test]
fn a_device_that_stands_still_refuses_no_write_for_what_the_budget_holds() {
    for (begins, at) in [("in the first budget", BUDGET * 2 / 3), ("past it", BUDGET * 3)] {
        for seed in 0..4 {
            let met = fill(seed, at + SplitMix64::new(seed ^ 0x5711).next_below(SLICE));
            println!("STILL-DEVICE {begins}, seed {seed}: {met:?}");
            assert!(met.held[0] >= 2 * SLICE, "VACUOUS: the budget held {met:?}");
            assert!(met.refused > 0, "VACUOUS: no writer waited its time out, {met:?}");
            let held = (met.held_at_refusal, met.held[1]);
            assert_eq!(held, (Some(0), 0), "HELD-FROM-A-WAITING-WRITER: {begins}, seed {seed}");
            assert!(met.refused <= WRITERS * REFUSED_EACH, "STILL-DEVICE-REFUSED: {met:?}");
        }
    }
}
