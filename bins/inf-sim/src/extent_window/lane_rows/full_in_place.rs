//! What a tiered table that has no byte left still lets in (ADR-0063 D1): a
//! write that keeps the length of a record of the mutable region takes none,
//! whichever command asks it, and whether the budget or the device is full. One
//! that needs bytes is refused by its placement, and counted once.

use super::walk_room::{VALUE, key, room, table};
use super::*;

/// The newest keys, all of them in the mutable region.
const HOT: usize = 64;

/// Writes new keys until one is refused for the disk however long it waits, and
/// gives how many were taken, and the newest of the counters between them.
fn fill(rig: &mut Rig, user: usize) -> (usize, Vec<u8>) {
    let (mut last, mut refusals, mut newest) = (0, 0, Vec::new());
    while refusals < 20 {
        let answer = rig.call(user, &[b"SET", &key(last), &VALUE]);
        if answer == OK {
            last += 1;
            let counter = format!("counter:{last}").into_bytes();
            if last % HOT == 0 && rig.call(user, &[b"SET", &counter, b"10"]) == OK {
                newest = counter;
            }
        } else if answer.starts_with(b"-DISKFULL") {
            refusals += 1;
            rig.settle();
        }
        assert!(last < 32 << 10, "VACUOUS: the disk takes every write");
    }
    (last, newest)
}

/// The table's refusals for the disk, and whether no byte at all fits.
fn refusals(rig: &Rig) -> (u64, bool) {
    table(rig, |table| (table.diskfull_refusals(), table.disk_full().is_some()))
}

/// Every write in place of the newest keys is let in, and each that needs bytes
/// is refused, typed and counted once. `last` keys stand in the full table, and
/// `counter` beside the newest.
fn lets_in_what_takes_no_byte(rig: &mut Rig, user: usize, (last, counter): (usize, Vec<u8>)) {
    let (before, full) = refusals(rig);
    assert!(full, "VACUOUS: some byte fits");
    let newer = [b'w'; VALUE.len()];
    for n in last - HOT..last {
        assert_eq!(rig.call(user, &[b"SET", &key(n), &newer]), OK, "REFUSED IN PLACE: key {n}");
    }
    let hot = key(last - 1);
    let bulk = [b"$1024\r\n", &newer[..], b"\r\n"].concat();
    let whole = b":1024\r\n".to_vec();
    let in_place: [(&[&[u8]], &[u8]); 6] = [
        (&[b"INCR", &counter], b":11\r\n"),
        (&[b"GETSET", &hot, &VALUE], &bulk),
        (&[b"SET", &hot, &newer, b"XX"], OK),
        (&[b"SETRANGE", &hot, b"8", b"other"], &whole),
        (&[b"APPEND", &hot, b""], &whole),
        (&[b"MSET", &hot, &VALUE, &key(last - 2), &VALUE], OK),
    ];
    for (command, answer) in in_place {
        let name = String::from_utf8_lossy(command[0]).into_owned();
        assert_eq!(rig.call(user, command), answer, "REFUSED IN PLACE: {name}");
    }
    assert_eq!(refusals(rig), (before, true), "a write in place is no refusal");

    let longer = [b'l'; VALUE.len() + 1];
    let needs_bytes: [&[&[u8]]; 7] = [
        &[b"INCRBY", &counter, b"89"],
        &[b"SET", &hot, &longer],
        &[b"SET", &hot, b"short"],
        &[b"APPEND", &hot, b"more"],
        &[b"SETRANGE", &hot, b"1024", b"past"],
        &[b"SET", &key(last), &VALUE],
        &[b"SETNX", b"another", b"1"],
    ];
    for (n, command) in needs_bytes.iter().enumerate() {
        let answer = rig.call(user, command);
        assert!(answer.starts_with(b"-DISKFULL"), "{}", String::from_utf8_lossy(&answer));
        let refused = before + n as u64 + 1;
        assert_eq!(refusals(rig).0, refused, "each refusal is counted once");
    }
    let value = [b"$1024\r\n", &VALUE[..], b"\r\n"].concat();
    assert_eq!(rig.call(user, &[b"GET", &hot]), value, "a refused write changes nothing");
}

/// A budget that the region and the files fill together, with no checkpoint and
/// no restart.
#[test]
fn a_full_budget_lets_a_write_in_place_in() {
    let (mut rig, user) = room(None, &[b"DISK-BUDGET", b"2mb"]);
    let filled = fill(&mut rig, user);
    lets_in_what_takes_no_byte(&mut rig, user, filled);
}

/// The same behind a boot, which finds the table full. No byte of it is dead:
/// the copies compaction would make lie above the newest keys, and the mutable
/// region passes them.
#[test]
fn a_full_budget_lets_a_write_in_place_in_behind_a_boot() {
    let (mut rig, user) = room(None, &[b"DISK-BUDGET", b"22mb"]);
    let filled = fill(&mut rig, user);
    rig.cut_and_boot();
    let user = rig.connect(OWNER);
    assert_eq!(rig.call(user, &[b"INF.NS", b"USE", b"room"]), OK);
    // The boot's own flush ends first.
    for _ in 0..20 {
        rig.settle();
    }
    lets_in_what_takes_no_byte(&mut rig, user, filled);
}

/// The device is full, and the budget is none.
#[test]
fn a_full_device_lets_a_write_in_place_in() {
    let (mut rig, user) = room(None, &[]);
    rig.disk.set_cold_capacity(Some(8 << 20));
    let filled = fill(&mut rig, user);
    lets_in_what_takes_no_byte(&mut rig, user, filled);
}
