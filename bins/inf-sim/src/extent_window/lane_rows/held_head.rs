//! A tiered table whose head stands far behind its flush, as its budget holds
//! it (ADR-0053 D1): what lies between the two is on the disk and in memory
//! both. A checkpoint names it, a power cut leaves the disk's copy alone, reads
//! bring it back, and a pressed disk has the head follow so that compaction
//! finds files below it. The keys hold a model's values through all of it.

use std::collections::BTreeMap;

use inf_foundation::rng::Entropy;
use inf_runtime::CellPlane;

use super::walk_room::{key, table};
use super::*;

pub(super) const NS: &[u8] = b"held";
/// So many that most of a life's values are the last of their keys, and stand below
/// the mutable region.
const KEYS: u64 = 2048;
/// Commands a round, and rounds a life: about 4 MiB of values, under the 8 MiB
/// budget less its slice.
const COMMANDS: usize = 256;
const ROUNDS: u64 = 16;
/// What stands behind the flush at least, for a life to count as one that holds.
const HELD: u64 = 2 << 20;
/// The default `MAINTAIN-SLICE`, one step of the head.
const SLICE: u64 = 1 << 20;

type Model = BTreeMap<u64, Vec<u8>>;

pub(super) fn select(rig: &mut Rig) -> usize {
    let user = rig.connect(OWNER);
    assert_eq!(rig.call(user, &[b"INF.NS", b"USE", NS]), OK);
    user
}

/// The bytes that are on the disk and in memory still.
fn held(rig: &Rig) -> u64 {
    table(rig, |table| table.space().flushed().to_raw() - table.space().head().to_raw())
}

fn pressed(rig: &Rig) -> bool {
    table(rig, |table| table.disk_pressure(table.disk_admission_used()))
}

fn resolved_cold(rig: &Rig) -> u64 {
    table(rig, |table| table.space().counters().cold_resolves)
}

/// One batch of writes, deletes and reads, each answered as the model says.
fn round(rig: &mut Rig, user: usize, model: &mut Model) {
    let mut wanted = Vec::with_capacity(COMMANDS);
    for _ in 0..COMMANDS {
        let n = rig.rng.next_below(KEYS);
        let name = key(n as usize);
        match rig.rng.next_below(10) {
            0 => {
                rig.send(user, &[b"DEL", &name]);
                let there = model.remove(&n).is_some();
                wanted.push(format!(":{}\r\n", u8::from(there)).into_bytes());
            }
            1 => {
                rig.send(user, &[b"APPEND", &name, b"+"]);
                let value = model.entry(n).or_default();
                value.push(b'+');
                wanted.push(format!(":{}\r\n", value.len()).into_bytes());
            }
            2 | 3 => {
                rig.send(user, &[b"GET", &name]);
                wanted.push(bulk_of(model.get(&n)));
            }
            _ => {
                let len = 256 + rig.rng.next_below(1792) as usize;
                let value = vec![b'a' + rig.rng.next_below(26) as u8; len];
                rig.send(user, &[b"SET", &name, &value]);
                model.insert(n, value);
                wanted.push(OK.to_vec());
            }
        }
    }
    rig.drain();
    assert!(rig.replies(user) == wanted, "HELD-HEAD: a reply is not the model's");
}

fn bulk_of(value: Option<&Vec<u8>>) -> Vec<u8> {
    value.map_or(b"$-1\r\n".to_vec(), |value| bulk(value))
}

/// Every key, there or not, is the model's, and so again: a second read soon after
/// the first brings a cold record back to memory.
fn audit(rig: &mut Rig, user: usize, model: &Model, when: &str) {
    let keys: Vec<u64> = (0..KEYS).collect();
    for some in keys.chunks(64).flat_map(|some| [some, some]) {
        some.iter().for_each(|&n| rig.send(user, &[b"GET", &key(n as usize)]));
        rig.drain();
        let got = rig.replies(user);
        let is_not = |(n, got): &(&u64, &Vec<u8>)| **got != bulk_of(model.get(n));
        let wrong: Vec<_> = some.iter().zip(&got).filter(is_not).map(|(n, _)| n).collect();
        assert!(wrong.is_empty(), "HELD-HEAD: {when}, keys {wrong:?} are not the model's");
    }
}

fn checkpoint(rig: &mut Rig, user: usize) {
    let published = rig.owner(|node| node.ckpt_bytes_total.get());
    assert!(rig.call(user, &[b"INF.CKPT"]).starts_with(b"+"));
    rig.until("the publication", |rig| rig.owner(|node| node.ckpt_bytes_total.get()) > published);
}

/// Three lives a seed, each ended by a power cut; a checkpoint in a round of its
/// own in each, or in none; then a disk pressed by what the head held back.
#[test]
fn a_head_far_behind_the_flush_meets_a_checkpoint_a_cut_and_a_pressed_disk() {
    let (mut lives_held, mut named, mut promoted, mut cold, mut followed) = (0, 0, 0, 0, 0);
    for seed in 0..8 {
        let leg = ExtentWindowLeg::Burst;
        let shape = BootShape { mesh: leg.mesh(), ..BootShape::default() };
        let mut harness = ExtentWindowScenario::m4_extent_window(SEED, leg).harness();
        (harness.segment_bytes, harness.ckpt_stream_bytes_per_sec) = (16 << 20, Some(64 << 20));
        let mut rig = Rig::over(harness, shape, EVERYSEC, b"4kb");
        rig.rng = SplitMix64::new(seed);
        let admin = rig.connect(OWNER);
        let create: [&[u8]; 11] = [
            b"INF.NS",
            b"CREATE",
            NS,
            b"MODE",
            b"durable",
            b"FSYNC",
            EVERYSEC,
            b"MEM-BUDGET",
            b"8mb",
            b"MUTABLE-FRACTION",
            b"100",
        ];
        assert_eq!(rig.call(admin, &create), OK);
        let (mut model, mut user) = (Model::new(), select(&mut rig));
        for life in 0..3 {
            // Behind the last round in every second life, so the next one finds each
            // record on the disk alone; past it, no checkpoint in this life.
            let any = rig.rng.next_below(ROUNDS + 4);
            let checkpoint_at = if rig.rng.next_below(2) == 0 { ROUNDS - 1 } else { any };
            for n in 0..ROUNDS {
                round(&mut rig, user, &mut model);
                if n == checkpoint_at {
                    named += u64::from(held(&rig) > 0);
                    checkpoint(&mut rig, user);
                }
            }
            if life == 0 {
                audit(&mut rig, user, &model, "before a cut");
                assert_eq!(
                    resolved_cold(&rig),
                    0,
                    "a record the budget holds was read from the disk"
                );
            }
            lives_held += u64::from(held(&rig) >= HELD);
            rig.cut_and_boot();
            user = select(&mut rig);
            audit(&mut rig, user, &model, "after a cut");
            promoted += table(&rig, |table| table.promotion_counters().promotions);
            cold += resolved_cold(&rig);
        }
        // The dead bytes the head held back are given back once the disk is pressed.
        (0..ROUNDS).for_each(|_| round(&mut rig, user, &mut model));
        let slices = |rig: &Rig| table(rig, |table| table.space().counters().compact_slices);
        let head = |rig: &Rig| table(rig, |table| table.space().head().to_raw());
        let (before, stood, behind) = (slices(&rig), head(&rig), held(&rig));
        assert!(behind > 0, "VACUOUS: nothing is held back");
        let press: [&[u8]; 5] = [b"INF.NS", b"SET", NS, b"DISK-BUDGET", b"4mb"];
        rig.send(user, &press);
        let mut slices_on = 0;
        for _ in 0..STALL_STEPS {
            let was = head(&rig);
            rig.step();
            let more = held(&rig) >= SLICE && pressed(&rig);
            if head(&rig) == was + SLICE && more {
                let node = rig.node.as_mut().expect("a life");
                assert!(node.plane_mut(OWNER).before_park(), "HEAD-WAITS-OUT-A-PARK");
                slices_on += 1;
            }
            if head(&rig) > stood && !more {
                break;
            }
        }
        followed += slices_on;
        rig.drain();
        assert_eq!(rig.replies(user), [OK]);
        // Where one open file holds the dead bytes, a refused write asks for its seal.
        let refused = rig.call(user, &[b"SET", b"new", &[b'n'; 1024]]);
        assert!(refused.starts_with(b"-DISKFULL"), "VACUOUS: the disk is not pressed");
        // Files of the lives before are below the head already: one of them taken says
        // nothing of the head.
        rig.until("the head's step on a pressed disk", |rig| head(rig) > stood);
        rig.until("a file taken under pressure", |rig| slices(rig) > before);
        rig.until("the pressure's end", |rig| !pressed(rig));
        audit(&mut rig, user, &model, "behind a pressed disk");
        rig.cut_and_boot();
        user = select(&mut rig);
        audit(&mut rig, user, &model, "after the last cut");
        rig.finish();
    }
    let met = format!(
        "{lives_held} lives held, {named} named, {cold} cold, {promoted} promoted, \
         {followed} slices behind which the cell did not park"
    );
    println!("HELD {met}");
    assert!(lives_held >= 8 && named >= 8, "VACUOUS: {met}");
    assert!(cold >= 1_000 && promoted >= 300 && followed >= 8, "VACUOUS: {met}");
}
