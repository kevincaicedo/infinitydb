//! A tiered table full of live bytes but for a few, below 7/8 of its budget on
//! the disk, and a client whose new keys are refused. The refusal is remembered
//! and asks compaction for room (ADR-0063 D3). A copy moves the mutable region
//! off its oldest records, so one made for a few dead bytes takes from the hot
//! keys the place where a write to them needs none.

use super::walk_room::{VALUE, key, room, table};
use super::*;

/// The keys rewritten once a second, the newest of the table.
const HOT: usize = 64;
/// What the seventeen dead records of the fill hold together, and more.
const FEW: u64 = 1 << 10;
const SECOND: u64 = 1_000_000_000;

/// The table of a namespace of 3 MiB of memory and 6 of disk, filled until
/// twenty writes stood refused; its client, and how many keys it holds. New bytes
/// stop at 95 % of the budget, those of the region with them, so a table of five
/// times its memory or more ends above 7/8 on the disk, where any dead byte has its
/// file copied (ADR-0266 D2). One small record is written over as it goes, each time
/// below the region: nothing else in the files is dead as the first write is refused.
fn filled() -> (Rig, usize, usize) {
    let (mut rig, user) = room(Some(64 << 20), &[b"DISK-BUDGET", b"6mb"]);
    let (mut keys, mut refused, mut few, mut marked) = (0, 0, 0, false);
    while refused < 20 {
        if refused == 0 && keys > 0 {
            few = dead(&rig);
            marked = table(&rig, |table| table.disk_pressure(table.disk_admission_used()));
        }
        let answer = rig.call(user, &[b"SET", &key(keys), &VALUE]);
        if answer == OK {
            keys += 1;
            if keys % HOT == 0 {
                rig.call(user, &[b"SET", b"counter", b"10"]);
            }
        } else if answer.starts_with(b"-DISKFULL") {
            refused += 1;
            rig.settle();
        }
        assert!(keys < 32 << 10, "VACUOUS: the disk takes every write");
    }
    assert!(0 < few && few < FEW, "VACUOUS: {few} dead bytes");
    assert!(!marked, "VACUOUS: above 7/8 of the budget on the disk");
    (rig, user, keys)
}

/// The dead bytes of the namespace's files.
pub(super) fn dead(rig: &Rig) -> u64 {
    let ks = rig.node().plane(OWNER).keyspace();
    let tables = ks.tiered_namespaces();
    tables.flat_map(|(_, table)| table.live_set().files()).map(|file| file.dead_bytes).sum()
}

/// The most that any file holds of them, in a thousand of its bytes.
fn most_dead(rig: &Rig) -> u64 {
    table(rig, |table| {
        let files = table.live_set().files().iter();
        files.map(|file| file.dead_bytes * 1000 / file.data_len.max(1)).max().expect("a file")
    })
}

/// The node's own work for one second.
fn second(rig: &mut Rig) {
    let until = rig.clock.now().0 + SECOND;
    while rig.clock.now().0 < until {
        let node = rig.node.as_mut().expect("a life");
        node.step(&mut rig.rng, &rig.clock, &rig.disk, 2_000_000).expect("a step");
    }
}

/// A minute of writes to the hot keys, each of its own length, beside a new key
/// that is refused each second: every one is let in, and no file is copied.
#[test]
fn a_refused_write_beside_a_few_dead_bytes_leaves_the_hot_keys_in_place() {
    let (mut rig, user, keys) = filled();
    let tail = |rig: &Rig| table(rig, |table| table.space().tail().to_raw());
    let stood = tail(&rig);
    let (mut let_in, mut refused) = (0, 0);
    for _ in 0..60 {
        let new = rig.call(user, &[b"SET", &key(keys), &VALUE]);
        refused += usize::from(new.starts_with(b"-DISKFULL"));
        for n in keys - HOT..keys {
            let_in += usize::from(rig.call(user, &[b"SET", &key(n), &VALUE]) == OK);
        }
        second(&mut rig);
    }
    assert_eq!(let_in, 60 * HOT, "HOT KEYS REFUSED: whole files copied for a few dead bytes");
    assert_eq!(tail(&rig), stood, "a file was copied for a few dead bytes");
    let marked = table(&rig, |table| {
        table.disk_pressure(table.disk_admission_used()) || table.disk_full().is_some()
    });
    assert_eq!((refused, marked), (60, false), "VACUOUS: something else presses, or nothing");
}

/// Whether a new key is let in within so many `seconds`, asked once in each.
fn let_in(rig: &mut Rig, user: usize, new: usize, seconds: usize) -> bool {
    (0..seconds).any(|_| {
        second(rig);
        rig.call(user, &[b"SET", &key(new), &VALUE]) == OK
    })
}

/// Deletes the oldest keys from the `next` on, till `permille` of the file they
/// lie in is dead.
fn delete_to(rig: &mut Rig, user: usize, next: &mut usize, permille: u64) {
    while most_dead(rig) < permille {
        assert_eq!(rig.call(user, &[b"DEL", &key(*next)]), b":1\r\n");
        *next += 1;
    }
}

/// What the few bytes wait for: deletes in one file. Under an eighth of it a new
/// key is refused still, a checkpoint asked for or not, and from there on it is
/// let in with nobody's help.
#[test]
fn a_new_key_is_let_in_once_an_eighth_of_a_file_is_dead() {
    let (mut rig, user, keys) = filled();
    let mut next = 0;
    delete_to(&mut rig, user, &mut next, 115);
    assert!(!let_in(&mut rig, user, keys, 10), "copied under an eighth");
    assert!(rig.call(user, &[b"INF.CKPT"]).starts_with(b"+"));
    assert!(!let_in(&mut rig, user, keys, 10), "a checkpoint gave back what is under an eighth");
    delete_to(&mut rig, user, &mut next, 126);
    let given = let_in(&mut rig, user, keys, 20);
    assert!(given, "FULL FOR GOOD beside a file of which an eighth is dead");
}

/// The same behind a crash, whose boot knows of each deleted record that it is
/// gone and not how long it was: the file is far under an eighth by that count.
/// The refused write waits for the file to be read, and then its bytes decide.
#[test]
fn a_crash_hides_no_eighth_from_a_refused_key() {
    for (permille, pays) in [(115, false), (135, true)] {
        let (mut rig, user, keys) = filled();
        assert!(rig.call(user, &[b"INF.CKPT"]).starts_with(b"+"));
        rig.until("the checkpoint", |rig| rig.owner(|node| node.ckpt_bytes_last.get()) > 0);
        delete_to(&mut rig, user, &mut 0, permille);
        rig.cut_and_boot();
        let user = rig.connect(OWNER);
        assert_eq!(rig.call(user, &[b"INF.NS", b"USE", b"room"]), OK);
        assert!(most_dead(&rig) < 125, "VACUOUS: the boot counted the bytes");
        // The boot files its tail anew, and there may be room for some keys again.
        let mut refused = |n: &usize| rig.call(user, &[b"SET", &key(*n), &VALUE]) != OK;
        let new = (keys..keys + 1024).find(&mut refused).expect("VACUOUS: no write is refused");
        let given = let_in(&mut rig, user, new, 30);
        assert_eq!(given, pays, "FULL FOR GOOD, or a thin file copied: {permille} permille");
        let low = table(&rig, |table| table.live_set().low_files().0);
        assert_eq!(low, 0, "a file is not counted yet");
    }
}
