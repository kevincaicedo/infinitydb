//! The short dispatch path at a pair that holds its attempt back (ADR-0258
//! D4): it waits for nothing, so the command waits where the long path's
//! does, in its pair's line, with what that path holds and nothing more.

use core::cell::Cell;
use std::os::fd::RawFd;

use super::ns_ddl::{SendNow, try_send_apply};
use super::wire_rig::{Rig, frame};
use super::*;

/// The client of cell 0 whose commands go to cell 1.
const CLIENT: RawFd = 100;

/// A client of cell 1, which writes the keys there.
const OWNER: RawFd = 101;

/// The clients of cell 0 that take the pair's credits, from here on.
const FILLERS: RawFd = 200;

const TO: CellId = CellId(1);

/// Why a pair holds a fresh send back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Holds {
    /// Another send waits in its line, with every credit and byte free.
    Waiter,
    /// The one data credit left is the publish fan's.
    Credits,
    /// Its bytes are out in one frame, with credits free.
    Bytes,
}

/// What one run shows: what the client read, and what the short path counted
/// while the pair held its commands back.
#[derive(PartialEq, Eq, Debug)]
struct Ran {
    read: Vec<u8>,
    short: ShortDispatches,
}

/// Runs `name` on a key and a `PING` behind it from cell 0, whose pair holds the first
/// back until the test lets it go.
fn run(holds: Holds, name: &[u8], entries: u32, short: bool) -> Ran {
    let at = format!("{holds:?}, {entries} entries, short {short}");
    let mut rig = Rig::with_progress_credits(2, 1);
    rig.cells[0].plane.set_deasync_dispatch(short);
    let key = rig.key_on(1, "k");
    rig.accept(1, OWNER);
    rig.send(1, OWNER, &frame(&[b"JSON.SET", &key, b"$", b"[1,2]"]));
    rig.rounds(2);
    assert_eq!(rig.written(1, OWNER), b"+OK\r\n");
    rig.accept(0, CLIENT);
    // The smallest frame bound, so the pair's bytes are two program frames.
    rig.send(0, CLIENT, &frame(&[b"CONFIG", b"SET", b"proto-max-bulk-len", b"1mb"]));
    rig.rounds(4);
    let before = rig.written(0, CLIENT);
    assert_eq!(before, b"+OK\r\n");
    rig.freeze(1, true);
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let credits = || shared.fabric.borrow().credits_for_sim(TO);
    let in_line = || shared.fabric.borrow().line_for_sim(TO, pair::Line::Fifo);
    let units = shared.gate.borrow().units(1).expect("a task's units");
    let mut ahead = None;
    let mut out = None;
    match holds {
        Holds::Waiter => {
            let asks = pair::Asks { pace: pair::Pace::First, bytes: 64 };
            ahead = shared.fabric.borrow_mut().join(TO, asks).1;
            assert!(ahead.is_some(), "engagement: a waiter holds the line's head");
        }
        Holds::Credits => {
            for fd in FILLERS.. {
                let free = credits() - 1;
                if free == 0 {
                    break;
                }
                rig.accept(0, fd);
                let get = frame(&[b"GET", &rig.key_on(1, "absent")]);
                rig.send(0, fd, &get.repeat(free.min(8) as usize));
                rig.rounds(2);
            }
        }
        Holds::Bytes => {
            // An idle pair admits a frame of any size: a key past every bound,
            // which its owner refuses.
            let bytes = vec![b'k'; crate::limits::frame_bytes_max(0) as usize * 2];
            let (client, resp2) = (ApplyOrigin::Client, Protocol::Resp2);
            let get: [&[u8]; 2] = [b"GET", &bytes];
            match try_send_apply(&shared, &units, TO.into(), client, resp2, 0, &get, None) {
                SendNow::Sent(waiter) => out = Some(waiter),
                SendNow::Refused(_) | SendNow::NoCredit => panic!("engagement: {at}: not sent"),
            }
        }
    }
    assert_eq!(credits() == 1, holds == Holds::Credits, "engagement: {at}: the free credits");
    let (counted, waited) = (shared.short_dispatches.get(), in_line());
    assert_eq!(waited, u32::from(holds == Holds::Waiter), "engagement: {at}: the line");
    rig.send(0, CLIENT, &[frame(&[name, &key]), frame(&[b"PING"])].concat());
    rig.rounds(8);
    assert_eq!(in_line(), waited + 1, "short-path-passed: {at}: the command waits in its line");
    assert_eq!(rig.written(0, CLIENT), before, "{at}: nothing is answered while it waits");
    assert_eq!(entries_out(&rig), entries, "short-path-kept: {at}: the waiting send's entry");
    let now = shared.short_dispatches.get();
    let paced = ShortDispatches { sent: now.sent - counted.sent, paced: now.paced - counted.paced };
    if let Some(head) = ahead {
        let wake = shared.fabric.borrow_mut().leave_head(head);
        shared.pair_lists.wake(TO, wake);
    }
    rig.freeze(1, false);
    rig.rounds(64);
    assert_eq!((in_line(), entries_out(&rig)), (0, 0), "{at}: both are given back");
    drop(out);
    Ran { read: rig.written(0, CLIENT)[before.len()..].to_vec(), short: paced }
}

/// The stream entries out of cell 0's connections.
fn entries_out(rig: &Rig) -> u32 {
    let out = Cell::new(0);
    let conns = &rig.cells[0].plane.shared.conns;
    conns.borrow_mut().for_each_mut(|conn| out.set(out.get() + conn.streams.out()));
    out.get()
}

/// A first attempt that its pair holds back, for a waiter ahead, a credit or
/// bytes, hands its command to the long path (ADR-0258 D4): one attempt, no
/// passing of the line, its stream entry given back, and the replies and
/// their order the long path's.
#[test]
fn a_paced_short_attempt_waits_in_its_pairs_line() {
    let commands: [(&[u8], u32, &[u8]); 2] =
        [(b"JSON.GET", 1, b"$5\r\n[1,2]\r\n+PONG\r\n"), (b"TYPE", 0, b"+ReJSON-RL\r\n+PONG\r\n")];
    for holds in [Holds::Waiter, Holds::Credits, Holds::Bytes] {
        for (name, entries, read) in commands {
            let long = run(holds, name, entries, false);
            assert_eq!(long, Ran { read: read.to_vec(), short: ShortDispatches::default() });
            let short = run(holds, name, entries, true);
            let once = ShortDispatches { sent: 0, paced: 1 };
            assert_eq!(short, Ran { read: long.read, short: once }, "{holds:?}: one attempt");
        }
    }
}

/// Each first attempt is counted once, under what became of it, and the long
/// path's not at all: the pair run of the two paths reads these counts to
/// know that the short one sent. Its round trip is the node's to report on
/// either path.
#[test]
fn a_short_attempt_with_nothing_ahead_is_counted_as_sent() {
    for (short, sent) in [(false, 0), (true, 3)] {
        let mut rig = Rig::new(2);
        rig.cells[0].plane.set_deasync_dispatch(short);
        let key = rig.key_on(1, "k");
        rig.accept(0, CLIENT);
        rig.send(0, CLIENT, &frame(&[b"GET", &key]).repeat(3));
        rig.rounds(8);
        assert_eq!(rig.written(0, CLIENT), b"$-1\r\n".repeat(3), "short {short}");
        let counted = rig.cells[0].plane.shared.short_dispatches.get();
        assert_eq!(counted, ShortDispatches { sent, paced: 0 }, "short {short}");
        let hops = rig.cells[0].plane.shared.gate.borrow().round_trips().count();
        assert_eq!(hops, 3, "short {short}: the fabric's round trips");
    }
}

/// A command whose keys two cells own is not one owner's: the short path hands it to the long
/// path unsent (ADR-0258 D4), and both leave one answer and one keyspace.
#[test]
fn a_command_of_two_owners_is_never_sent_whole() {
    // Whether a value follows each key, and what the command and a `GET` of each key answer.
    let rows: [(&[u8], bool, &[u8]); 6] = [
        (b"RENAME", false, b"+OK\r\n$-1\r\n$1\r\nv\r\n"),
        (b"RENAMENX", false, b":1\r\n$-1\r\n$1\r\nv\r\n"),
        (b"COPY", false, b":1\r\n$1\r\nv\r\n$1\r\nv\r\n"),
        (b"MSET", true, b"+OK\r\n$1\r\nw\r\n$1\r\nw\r\n"),
        (b"MGET", false, b"*2\r\n$1\r\nv\r\n$-1\r\n$1\r\nv\r\n$-1\r\n"),
        (b"DEL", false, b":1\r\n$-1\r\n$-1\r\n"),
    ];
    for (name, valued, read) in rows {
        for (short, sent) in [(false, 0), (true, 3)] {
            let at = format!("{}, short {short}", name.escape_ascii());
            let mut rig = Rig::new(3);
            rig.cells[0].plane.set_deasync_dispatch(short);
            let [from, to] = [rig.key_on(1, "from"), rig.key_on(2, "to")];
            rig.accept(0, CLIENT);
            rig.send(0, CLIENT, &frame(&[b"SET", &from, b"v"]));
            rig.rounds(8);
            assert_eq!(rig.written(0, CLIENT), b"+OK\r\n", "{at}");
            let argv: &[&[u8]] =
                if valued { &[name, &from, b"w", &to, b"w"] } else { &[name, &from, &to] };
            rig.send(0, CLIENT, &frame(argv));
            rig.rounds(32);
            rig.send(0, CLIENT, &[frame(&[b"GET", &from]), frame(&[b"GET", &to])].concat());
            rig.rounds(16);
            let answers = rig.written(0, CLIENT)[b"+OK\r\n".len()..].to_vec();
            assert_eq!(answers.escape_ascii().to_string(), read.escape_ascii().to_string(), "{at}");
            let counted = rig.cells[0].plane.shared.short_dispatches.get();
            assert_eq!(counted, ShortDispatches { sent, paced: 0 }, "{at}: one owner's alone");
        }
    }
}
