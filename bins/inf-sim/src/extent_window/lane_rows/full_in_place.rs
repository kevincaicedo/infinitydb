//! What a tiered table that has no byte left still lets in (ADR-0063 D1). At a
//! full budget that is a write that keeps the length of a record of the mutable
//! region, which takes none, whichever command asks it, and a rewrite that is not
//! longer than what it displaces, by the rewrites' own line (ADR-0266 D1); one that
//! adds bytes is refused by its placement. A full device refuses each of them, for
//! the boot behind it.
//! Each refusal is typed and counted once.

use super::walk_room::{VALUE, key, room, table};
use super::*;

/// The newest keys, all of them in the mutable region.
const HOT: usize = 64;
/// What the first round of writes in place gives them.
const NEWER: [u8; VALUE.len()] = [b'w'; VALUE.len()];
/// The device's room, less than the window over two whole files.
const CAPACITY: u64 = 8 << 20;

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

/// Gives one key what still fits, to the byte: a table that refuses a 1 KiB value
/// may have room for a shorter one.
fn close(rig: &mut Rig, user: usize) {
    let fits = |bytes: &usize| table(rig, |table| !table.budget_refuses_add(*bytes));
    let Some(left) = (1..4 * VALUE.len()).take_while(fits).last() else { return };
    let value = left.checked_sub(inf_store::TieredTable::RECORD_HEADER_LEN + b"pad".len());
    let value = vec![b'p'; value.expect("VACUOUS: less is left than a record takes")];
    assert_eq!(rig.call(user, &[b"SET", b"pad", &value]), OK);
}

/// The table's refusals for the disk, and whether no byte at all fits.
fn refusals(rig: &Rig) -> (u64, bool) {
    table(rig, |table| (table.diskfull_refusals(), table.disk_full().is_some()))
}

/// A boot, and its client of the namespace.
fn boot(rig: &mut Rig) -> usize {
    rig.cut_and_boot();
    let user = rig.connect(OWNER);
    assert_eq!(rig.call(user, &[b"INF.NS", b"USE", b"room"]), OK);
    user
}

/// Every command that writes in place, asked of the two newest keys, which hold
/// [`NEWER`], and of `counter`, at 10; each with its answer where it is let in.
fn in_place(last: usize, counter: &[u8]) -> Vec<(Vec<Vec<u8>>, Vec<u8>)> {
    let argv = |parts: &[&[u8]]| parts.iter().map(|part| part.to_vec()).collect::<Vec<_>>();
    let (hot, next) = (key(last - 1), key(last - 2));
    let (ok, whole) = (OK.to_vec(), b":1024\r\n".to_vec());
    vec![
        (argv(&[b"INCR", counter]), b":11\r\n".to_vec()),
        (argv(&[b"GETSET", &hot, &VALUE]), bulk(&NEWER)),
        (argv(&[b"SET", &hot, &NEWER, b"XX"]), ok.clone()),
        (argv(&[b"SETRANGE", &hot, b"8", b"other"]), whole.clone()),
        (argv(&[b"APPEND", &hot, b""]), whole),
        (argv(&[b"MSET", &hot, &VALUE, &next, &VALUE]), ok),
    ]
}

/// What one of these commands is answered.
fn answer_of(rig: &mut Rig, user: usize, argv: &[Vec<u8>]) -> Vec<u8> {
    rig.call(user, &argv.iter().map(Vec::as_slice).collect::<Vec<_>>())
}

/// Every write in place of the newest keys is let in, and each that needs bytes
/// is refused, typed and counted once, but a rewrite: one that is not longer has
/// room above the line of new bytes (ADR-0266 D1). `last` keys stand in the full
/// table, and `counter` beside the newest.
fn lets_in_what_takes_no_byte(rig: &mut Rig, user: usize, last: usize, counter: &[u8]) {
    close(rig, user);
    let (before, full) = refusals(rig);
    assert!(full, "VACUOUS: some byte fits");
    for n in last - HOT..last {
        assert_eq!(rig.call(user, &[b"SET", &key(n), &NEWER]), OK, "REFUSED IN PLACE: key {n}");
    }
    for (argv, answer) in in_place(last, counter) {
        let name = String::from_utf8_lossy(&argv[0]).into_owned();
        assert_eq!(answer_of(rig, user, &argv), answer, "REFUSED IN PLACE: {name}");
    }
    assert_eq!(refusals(rig), (before, true), "a write in place is no refusal");

    let hot = key(last - 1);
    let longer = [b'l'; VALUE.len() + 1];
    let needs_bytes: [&[&[u8]]; 6] = [
        &[b"INCRBY", counter, b"89"],
        &[b"SET", &hot, &longer],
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
    assert_eq!(rig.call(user, &[b"GET", &hot]), bulk(&VALUE), "a refused write changes nothing");
    let refused = refusals(rig).0;
    assert_eq!(rig.call(user, &[b"SET", &hot, b"short"]), OK, "REFUSED beside the rewrites' room");
    assert_eq!(refusals(rig).0, refused, "and is no refusal");
}

/// A budget that the region and the files fill together, with no checkpoint and
/// no restart.
#[test]
fn a_full_budget_lets_a_write_in_place_in() {
    let (mut rig, user) = room(None, &[b"DISK-BUDGET", b"2mb"]);
    let (last, counter) = fill(&mut rig, user);
    lets_in_what_takes_no_byte(&mut rig, user, last, &counter);
}

/// The same behind a boot, which finds the table full. No byte of it is dead:
/// the copies compaction would make lie above the newest keys, and the mutable
/// region passes them.
#[test]
fn a_full_budget_lets_a_write_in_place_in_behind_a_boot() {
    let (mut rig, user) = room(None, &[b"DISK-BUDGET", b"22mb"]);
    let (last, counter) = fill(&mut rig, user);
    let user = boot(&mut rig);
    // The boot's own flush ends first.
    for _ in 0..20 {
        rig.settle();
    }
    lets_in_what_takes_no_byte(&mut rig, user, last, &counter);
}

/// A full device refuses a write in place too. It takes no byte while the node
/// lives, but the next boot's replay appends it (ADR-0174 D2), and a boot that
/// the device has no room for is refused, which is worse than the write's
/// refusal (ADR-0063 D1's deviation). The node boots behind these.
#[test]
fn a_full_device_refuses_a_write_in_place_too() {
    let (mut rig, user) = room(None, &[]);
    rig.disk.set_cold_capacity(Some(CAPACITY));
    let (last, counter) = fill(&mut rig, user);
    let (before, full) = refusals(&rig);
    assert!(full, "VACUOUS: some byte fits");
    for (n, (argv, _)) in in_place(last, &counter).iter().enumerate() {
        let answer = answer_of(&mut rig, user, argv);
        let (name, said) = (String::from_utf8_lossy(&argv[0]), String::from_utf8_lossy(&answer));
        let full = said.starts_with("-DISKFULL tier device");
        assert!(full, "LET IN ON A FULL DEVICE: {name} is answered {said}");
        assert_eq!(refusals(&rig).0, before + n as u64 + 1, "each refusal is counted once");
    }
    let user = boot(&mut rig);
    for n in last - HOT..last {
        assert_eq!(rig.call(user, &[b"GET", &key(n)]), bulk(&VALUE), "key {n} behind the boot");
    }
}

/// One write in place behind each new key until the device is full. The life
/// took no byte for them, and the boot's replay asks one for each.
#[test]
#[ignore = "a boot's replay appends each logged write in place, so a boot over a device that its \
            last life filled is refused until somebody gives it room; red until \
            TIER-REPLAY-REWRITE-ROOM: a boot needs no byte that the life did not take"]
fn a_boot_over_a_full_device_takes_no_byte_for_a_write_in_place() {
    let (mut rig, user) = room(None, &[]);
    rig.disk.set_cold_capacity(Some(CAPACITY));
    let taken = |rig: &mut Rig, n: usize| rig.call(user, &[b"SET", &key(n), &VALUE]) == OK;
    let last = (0..32 << 10).find(|&n| !(taken(&mut rig, n) && taken(&mut rig, n)));
    let last = last.expect("VACUOUS: the device took every write");
    assert!(refusals(&rig).1, "VACUOUS: the last write was refused for another reason");
    let user = boot(&mut rig);
    for n in last - HOT..last {
        assert_eq!(rig.call(user, &[b"GET", &key(n)]), bulk(&VALUE), "key {n} behind the boot");
    }
}

/// A key below the region is tried by the shadow path, which always inserts. Where
/// the budget has no room for a new key the try is nobody's refusal: the write goes
/// on to its read and is let in as a rewrite, until those have no room either. That
/// refusal is its answer, and is counted once (ADR-0266 D1).
#[test]
fn a_cold_key_refused_on_the_shadow_path_is_counted_once() {
    let (mut rig, user) = room(None, &[b"DISK-BUDGET", b"8mb"]);
    let (last, _) = fill(&mut rig, user);
    let on: [&[u8]; 4] = [b"CONFIG", b"SET", b"tiered-shadow-overwrite", b"yes"];
    assert_eq!(rig.call(user, &on), OK);
    let before = refusals(&rig).0;
    let mut write = |n| rig.call(user, &[b"SET", &key(n), &VALUE]);
    let (n, answer) = (0..last).map(|n| (n, write(n))).find(|(_, said)| said != OK).expect("full");
    assert!(answer.starts_with(b"-DISKFULL"), "{}", String::from_utf8_lossy(&answer));
    assert!(n > 0, "REFUSED beside the rewrites' room");
    assert_eq!(refusals(&rig).0, before + 1, "the refusal is counted once, beside {n} let in");
}

/// Two clients write more cold keys over at once than the rewrites' room holds. A
/// shadow write takes its place at once, and the others wait for their reads side by
/// side: each asks for its bytes as it is placed, so those that come too late are
/// refused, and every key holds the value it was answered for (ADR-0266 D1).
#[test]
fn cold_rewrites_that_wait_side_by_side_take_the_room_once() {
    const EACH: usize = 400;
    for shadow in [b"yes".as_slice(), b"no"] {
        let (mut rig, user) = room(None, &[b"DISK-BUDGET", b"8mb"]);
        let (last, _) = fill(&mut rig, user);
        assert!(last > 4 * EACH, "VACUOUS: {last} keys, and the region's among them");
        assert_eq!(rig.call(user, &[b"CONFIG", b"SET", b"tiered-shadow-overwrite", shadow]), OK);
        let other = rig.connect(OWNER);
        assert_eq!(rig.call(other, &[b"INF.NS", b"USE", b"room"]), OK);
        let clients = [user, other];
        for n in 0..EACH {
            for (at, client) in clients.into_iter().enumerate() {
                rig.send(client, &[b"SET", &key(2 * n + at), &NEWER]);
            }
        }
        rig.drain();
        let answers = clients.map(|client| rig.replies(client));
        let taken = answers.iter().flatten().filter(|said| *said == OK).count();
        assert!(0 < taken && taken < 2 * EACH, "VACUOUS: {taken} let in");
        // The disk's own bound: the budget, with the room or a file copied past it.
        let top = table(&rig, |t| {
            let longest = t.live_set().files().iter().map(|file| file.data_len).max();
            t.disk_budget() + t.disk_rewrite_room().max(longest.unwrap_or(0))
        });
        let gross = table(&rig, |t| {
            t.disk_admission_used() + t.space().tail().to_raw() - t.live_set().filed_end()
        });
        assert!(gross <= top, "PAST THE TOP: {gross} of {top} beside {taken} let in");
        for (at, answers) in answers.iter().enumerate() {
            assert_eq!(answers.len(), EACH);
            for (n, said) in answers.iter().enumerate() {
                assert!(said == OK || said.starts_with(b"-DISKFULL"), "{said:?}");
                let held = bulk(if said == OK { &NEWER } else { &VALUE });
                assert_eq!(rig.call(user, &[b"GET", &key(2 * n + at)]), held, "key {n} of {at}");
            }
        }
    }
}

/// A value that takes an extent is refused where no byte fits before it waits
/// for its extent's turn: at a window that is full of other writes' extents,
/// whose barriers the device withholds, it has its answer at once.
#[test]
fn a_blob_over_a_full_budget_waits_for_no_turn() {
    const WINDOW: usize = inf_log::limits::EXTENT_SEAL_WINDOW_ENTRIES as usize;
    let (mut rig, admin) = room(None, &[b"BLOB-THRESHOLD", b"4kb"]);
    let users: Vec<usize> = (0..WINDOW + 2).map(|_| rig.connect(OWNER)).collect();
    for &user in &users {
        assert_eq!(rig.call(user, &[b"INF.NS", b"USE", b"room"]), OK);
    }
    rig.withhold(Some(is_extent), None);
    let value = vec![b'b'; 512 << 10];
    let write = |rig: &mut Rig, n: usize| rig.send(users[n], &[b"SET", &key(n), &value]);
    (0..=WINDOW).for_each(|n| write(&mut rig, n));
    rig.until("VACUOUS: a write at the window", |rig| {
        rig.owner(|node| node.extent_parks.get()) > 0
    });
    let budget: [&[u8]; 5] = [b"INF.NS", b"SET", b"room", b"DISK-BUDGET", b"4mb"];
    assert_eq!(rig.call(admin, &budget), OK);
    let last = users[WINDOW + 1];
    write(&mut rig, WINDOW + 1);
    rig.until("the answer, beside a full window", |rig| rig.clients[last].owed == 0);
    let answer = rig.replies(last).concat();
    assert!(answer.starts_with(b"-DISKFULL"), "{}", String::from_utf8_lossy(&answer));
    rig.withhold(None, None);
    rig.drain();
}
