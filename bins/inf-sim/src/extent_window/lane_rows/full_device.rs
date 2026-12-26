//! A tier device with no room for the flush's next round, beside files of which
//! nothing is left alive. They leave the disk at a checkpoint's landing alone,
//! and its commit seals the open file first (ADR-0247 D3): behind that round,
//! which the device refuses.

use super::walk_room::{VALUE, room};
use super::*;

/// What the tier files may hold together: less than a round over two whole ones.
const CAPACITY: u64 = 8 << 20;
/// A pace that ends a walk at once.
const PACE: u32 = 64 << 20;
const SECOND: u64 = 1_000_000_000;

/// A namespace that filled its device and has deleted every key since, and its
/// client.
fn full_of_dead_bytes() -> (Rig, usize) {
    let (mut rig, user) = room(Some(PACE), &[]);
    rig.disk.set_cold_capacity(Some(CAPACITY));
    let key = |n: usize| format!("k:{n}").into_bytes();
    let keys = (0..16 << 10).find(|&n| rig.call(user, &[b"SET", &key(n), &VALUE]) != OK);
    let keys = keys.expect("VACUOUS: the device took every write");
    assert!(refused(&mut rig, user), "VACUOUS: the last write was refused for another reason");
    for n in 0..keys {
        assert_eq!(rig.call(user, &[b"DEL", &key(n)]), b":1\r\n");
    }
    (rig, user)
}

/// Whether the device's refusal is what a write is answered.
fn refused(rig: &mut Rig, user: usize) -> bool {
    rig.call(user, &[b"SET", b"again", &VALUE]).starts_with(b"-DISKFULL tier device")
}

/// Whether a write asked once a second is let in within `seconds`.
fn let_in(rig: &mut Rig, user: usize, seconds: u64) -> bool {
    (0..seconds).any(|_| {
        let until = rig.clock.now().0 + SECOND;
        while rig.clock.now().0 < until {
            let node = rig.node.as_mut().expect("a life");
            node.step(&mut rig.rng, &rig.clock, &rig.disk, 2_000_000).expect("a step");
        }
        !refused(rig, user)
    })
}

/// The commit goes on by itself once the device has room for the round and the
/// seal behind it, whoever gives that room: the files leave the disk, and
/// writes are let in.
#[test]
fn a_commit_behind_a_refused_round_goes_on_once_there_is_room() {
    let (mut rig, user) = full_of_dead_bytes();
    let_in(&mut rig, user, 40);
    let commits = rig.owner(|node| node.manifests_aborted.get());
    assert!(commits > 0, "VACUOUS: no commit waits for its seal");
    rig.disk.set_cold_capacity(Some(CAPACITY + (4 << 20)));
    assert!(let_in(&mut rig, user, 40), "the device has room, and the commit still waits");
}

/// The same with nobody who gives room: eight MiB of dead bytes lie on the
/// device, and the two that the commit waits for come from no landing.
#[test]
#[ignore = "a commit seals its open file behind the round that the full device refused, so no \
            landing gives the emptied files back and writes stay refused until somebody gives \
            that round's room; red until a commit needs no byte that the device has not got"]
fn a_full_device_gives_its_emptied_files_back_by_itself() {
    let (mut rig, user) = full_of_dead_bytes();
    assert!(let_in(&mut rig, user, 120), "FULL FOR GOOD beside its dead bytes");
}
