//! The windows a subscribe-family command confirms its names in (ADR-0249 D2, D8; ADR-0248 D1):
//! each takes the receivers its confirmations fill before its first effect, a client that does not
//! read is held between two of them, and a bare form's slice asks for its room before its turn. The
//! judge of the account is its gauge after each round, and the frames' oracle is written here: a
//! window is as many names as fit, counted from the frame's own shape.

use core::pin::pin;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::task::{Context, Poll, Waker};
use std::sync::Arc;

use super::conn::Awaits;
use super::dispatch::Drained;
use super::pubsub_cost_tests::Lowered;
use super::push_order_tests::{Client, bulk, exchange, settle};
use super::wire_rig::Rig;
use super::*;
use crate::limits::SUBSCRIPTION_SLICE_NAMES;

const NEAR: usize = 0;
const CLIENT: RawFd = 100;
const OTHER: RawFd = 101;

const CHUNK: usize = inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;

/// The account's bound at the cells read here, in bytes (ADR-0249 D8).
const BOUND: usize = 32 * CHUNK;

/// What a confirmation is charged beside its name: `>3`, a verb of 12 bytes, a length of 8 digits
/// and a count of 20, each line's end with it.
const BESIDE_NAME: usize = 4 + (5 + 12 + 2) + (1 + 8 + 2) + 2 + (1 + 20 + 2);

/// The names of a command, the most its parser takes.
const COMMAND_NAMES: usize = 1_023;

/// Rounds a leg may take before it is stalled: 4 KiB leave a round.
const ROUNDS_MAX: usize = 4_096;

/// The four commands: the verb that gains and the one that ends, and their kind.
const KINDS: [(&str, &str, SubKind); 2] = [
    ("SUBSCRIBE", "UNSUBSCRIBE", SubKind::Channel),
    ("PSUBSCRIBE", "PUNSUBSCRIBE", SubKind::Pattern),
];

/// `count` names of `length` bytes each, in the order of their bytes.
fn names(count: usize, length: usize) -> Vec<Vec<u8>> {
    (0..count).map(|at| format!("{at:06}{}", "n".repeat(length - 6)).into_bytes()).collect()
}

/// `verb` over `names`, and what a client that held `before` names reads for it.
fn command(client: &Client, verb: &str, names: &[Vec<u8>], before: usize) -> (Vec<u8>, String) {
    let argv: Vec<&[u8]> =
        [verb.as_bytes()].into_iter().chain(names.iter().map(Vec::as_slice)).collect();
    let gains = !verb.contains("UNSUB");
    let word = verb.to_ascii_lowercase();
    let confirmed = (names.iter().enumerate())
        .map(|(at, name)| {
            let count = if gains { before + at + 1 } else { before - at - 1 };
            client.confirmed(&word, name, count)
        })
        .collect();
    (wire_rig::frame(&argv), confirmed)
}

/// One message as a client of `proto` reads it.
fn message(proto: Protocol, parts: &[&[u8]]) -> String {
    let kind = if proto == Protocol::Resp3 { '>' } else { '*' };
    let parts_text: String = parts.iter().map(|part| bulk(part)).collect();
    format!("{kind}{}\r\n{parts_text}", parts.len())
}

/// The names of `kind` the client on `fd` holds.
fn held(rig: &Rig, kind: SubKind, fd: RawFd) -> usize {
    let mut held = 0;
    rig.cells[NEAR].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        if conn.link_mut().is_some_and(|link| link.fd == fd) {
            held = conn.cx.subscriptions.names(kind).len();
        }
    });
    held
}

/// Whether the client's pump sleeps for its account's room.
fn waits_for_room(rig: &Rig) -> bool {
    let mut waits = false;
    rig.cells[NEAR].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        waits |= matches!(conn.head(), HeadWait::Destination(Awaits::Room(_)));
    });
    waits
}

fn holds(rig: &Rig) -> u64 {
    rig.cells[NEAR].plane.shared.node.conn_reply_holds.get()
}

/// One round, the account within its bound after it: what is held now, and the most since boot.
fn round_within(rig: &mut Rig, leg: &str) {
    rig.rounds(1);
    let near = &rig.cells[NEAR].plane;
    let most = near.shared.node.conn_reply_bytes_max.get() as usize;
    assert!(most <= BOUND, "confirm-unreserved: {leg}: {most} B of replies, past {BOUND}");
}

/// `request` from the client, as many bytes a round as the fixture's pool takes.
fn offer(rig: &mut Rig, request: &[u8], leg: &str) {
    for piece in request.chunks(512 << 10) {
        rig.send(NEAR, CLIENT, piece);
        round_within(rig, leg);
    }
}

/// Rounds within the bound until the client's window waits for room.
fn round_until_held(rig: &mut Rig, leg: &str) {
    let mut rounds = 0;
    while !waits_for_room(rig) {
        let held = holds(rig);
        assert!(rounds < ROUNDS_MAX, "confirm-unpaced: {leg}: no window waits, {held} did");
        round_within(rig, leg);
        rounds += 1;
    }
}

/// Rounds within the bound until the client read `length` bytes.
fn read_whole(rig: &mut Rig, client: &mut Client, length: usize, leg: &str) -> String {
    let (mut read, mut rounds) = (String::new(), 0);
    while read.len() < length {
        assert!(rounds < ROUNDS_MAX, "confirm-stalled: {leg}: {} B of {length}", read.len());
        round_within(rig, leg);
        read += &client.taken(rig);
        rounds += 1;
    }
    rig.rounds(8);
    read + &client.taken(rig)
}

/// The client gains `names` in commands of the most it may write, reading each answer.
fn gain(rig: &mut Rig, client: &mut Client, verb: &str, names: &[Vec<u8>]) {
    let mut before = 0;
    for names in names.chunks(COMMAND_NAMES) {
        let (request, confirmed) = command(client, verb, names, before);
        offer(rig, &request, verb);
        assert!(read_whole(rig, client, confirmed.len(), verb) == confirmed, "{verb}: its names");
        before += names.len();
    }
}

/// Nothing of any client's subscriptions stands on a cell.
fn nothing_stands(rig: &Rig, leg: &str) {
    for (cell, at) in rig.cells.iter().enumerate() {
        let bytes = at.plane.shared.pubsub.borrow().state_bytes();
        assert_eq!(bytes, 0, "subs-left: {leg}: cell {cell}");
    }
}

/// Each of the four commands over 1,023 names of 3 KB, its client reading nothing: a first window
/// as wide as the account takes effect, the other waits whole for the client's read, and the count
/// of a `PUBLISH` says so of each side. Then every name is confirmed, in the command's order.
#[test]
fn a_command_past_the_account_is_confirmed_in_two_windows() {
    const LENGTH: usize = 3 << 10;
    let first = BOUND / (LENGTH + BESIDE_NAME);
    let names = names(COMMAND_NAMES, LENGTH);
    for (cells, proto) in [(1, Protocol::Resp2), (4, Protocol::Resp3)] {
        for (gains, ends, kind) in KINDS {
            for verb in [gains, ends] {
                let leg = format!("{verb}, {cells} cells");
                let mut rig = Rig::new(cells);
                let mut client = Client::connect(&mut rig, NEAR, CLIENT, proto);
                let mut other = Client::connect(&mut rig, NEAR, OTHER, Protocol::Resp2);
                let before = if verb == ends { COMMAND_NAMES } else { 0 };
                if verb == ends {
                    gain(&mut rig, &mut client, gains, &names);
                }
                let waited = holds(&rig);
                rig.hold_sends(NEAR, CLIENT, true);
                let (request, confirmed) = command(&client, verb, &names, before);
                offer(&mut rig, &request, &leg);
                round_until_held(&mut rig, &leg);
                (0..64).for_each(|_| round_within(&mut rig, &leg));
                let stand = if verb == ends { COMMAND_NAMES - first } else { first };
                assert_eq!(
                    held(&rig, kind, CLIENT),
                    stand,
                    "confirm-window: {leg}: one took effect"
                );
                assert_eq!(holds(&rig) - waited, 1, "{leg}: one window waited");
                let (one, last) = (&names[first - 1], &names[COMMAND_NAMES - 1]);
                let publishes: [&[&[u8]]; 2] =
                    [&[b"PUBLISH", one, b"m"], &[b"PUBLISH", last, b"m"]];
                let counts = exchange(&mut rig, &mut other, &publishes);
                let (name, met) =
                    if verb == ends { (last, ":0\r\n:1\r\n") } else { (one, ":1\r\n:0\r\n") };
                assert_eq!(counts, met, "{leg}: the first window's last name, and the command's");
                rig.hold_sends(NEAR, CLIENT, false);
                let one_window: String = {
                    let ended = names[..first].to_vec();
                    command(&client, verb, &ended, before).1
                };
                let message = match kind {
                    SubKind::Channel => message(proto, &[b"message", name, b"m"]),
                    SubKind::Pattern => message(proto, &[b"pmessage", name, name, b"m"]),
                };
                let want = [&one_window, &message, &confirmed[one_window.len()..]].concat();
                let read = read_whole(&mut rig, &mut client, want.len(), &leg);
                assert!(read == want, "{leg}: {} B read of {}", read.len(), want.len());
                assert_eq!(holds(&rig) - waited, 1, "{leg}: a window waited once");
            }
        }
    }
}

/// A window is as wide as its own connection's account, whatever a connection of the cell is
/// admitted with elsewhere: over three receivers, each of the four commands and each bare form is
/// confirmed whole, within them. A window sized by another count waits for room no read makes.
#[test]
fn a_window_is_as_wide_as_its_own_account() {
    const RECEIVERS: u32 = 3;
    let names = names(COMMAND_NAMES, 1_000);
    for cells in [1, 4] {
        for (gains, ends, kind) in KINDS {
            let mut rig = Rig::new(cells);
            rig.cells[NEAR].plane.shared.conn_receivers.set(RECEIVERS);
            let mut client = Client::connect(&mut rig, NEAR, CLIENT, Protocol::Resp2);
            gain(&mut rig, &mut client, gains, &names);
            let (request, confirmed) = command(&client, ends, &names, COMMAND_NAMES);
            for request in [request, wire_rig::frame(&[ends.as_bytes()])] {
                assert_eq!(held(&rig, kind, CLIENT), COMMAND_NAMES, "{ends}: names to end");
                offer(&mut rig, &request, ends);
                let read = read_whole(&mut rig, &mut client, confirmed.len(), ends);
                assert!(read == confirmed, "{ends}, {cells} cells: {} B read", read.len());
                gain(&mut rig, &mut client, gains, &names);
            }
            let node = &rig.cells[NEAR].plane.shared.node;
            let most = node.conn_reply_bytes_max.get() as usize;
            assert!(most <= RECEIVERS as usize * CHUNK, "{ends}: {most} B of its account");
        }
    }
}

/// A bare form of 5,000 names of 1 KB: its first slice takes 17 receivers, so its second waits for
/// the client's read, whole, and the names left are subscribed until then. While it waits it is in
/// no line for a turn: another client's bare form has one a turn, to its end.
#[test]
fn a_slice_waits_for_its_room_before_its_turn() {
    const NAMES: usize = 5_000;
    const OTHERS: usize = 4 * SUBSCRIPTION_SLICE_NAMES;
    let names = names(NAMES, 1_000);
    for (cells, (gains, ends, kind)) in [(1, KINDS[0]), (1, KINDS[1]), (4, KINDS[0])] {
        let leg = format!("{ends}, {cells} cells");
        let mut rig = Rig::new(cells);
        let mut client = Client::connect(&mut rig, NEAR, CLIENT, Protocol::Resp3);
        gain(&mut rig, &mut client, gains, &names);
        let mut other = Client::connect(&mut rig, NEAR, OTHER, Protocol::Resp2);
        let theirs = rig.keys_on(NEAR as u16, "t", OTHERS);
        for names in theirs.chunks(COMMAND_NAMES) {
            let argv: Vec<&[u8]> =
                [&b"SUBSCRIBE"[..]].into_iter().chain(names.iter().map(Vec::as_slice)).collect();
            exchange(&mut rig, &mut other, &[&argv]);
        }
        settle(&mut rig);
        rig.hold_sends(NEAR, CLIENT, true);
        client.send(&rig, &[&[ends.as_bytes()]]);
        other.send(&rig, &[&[b"UNSUBSCRIBE"]]);
        let mut slices = Vec::new();
        let mut left = OTHERS;
        while left > 0 {
            assert!(slices.len() < 64, "{leg}: {left} names of the other left");
            round_within(&mut rig, &leg);
            let now = held(&rig, SubKind::Channel, OTHER);
            slices.push(left - now);
            left = now;
        }
        slices.retain({
            let mut begun = false;
            move |&ended| {
                begun |= ended > 0;
                begun
            }
        });
        assert_eq!(slices, [SUBSCRIPTION_SLICE_NAMES; 4], "subs-turn-asleep: {leg}: a turn lost");
        round_until_held(&mut rig, &leg);
        (0..64).for_each(|_| round_within(&mut rig, &leg));
        let left = NAMES - SUBSCRIPTION_SLICE_NAMES;
        assert_eq!(held(&rig, kind, CLIENT), left, "confirm-window: {leg}: one slice took effect");
        rig.hold_sends(NEAR, CLIENT, false);
        let (_, want) = command(&client, ends, &names, NAMES);
        let read = read_whole(&mut rig, &mut client, want.len(), &leg);
        assert!(read == want, "{leg}: {} B read of {}", read.len(), want.len());
    }
}

/// A bare form's first slice is in no line: a client that ends its few names is answered in the
/// iteration that reads its command, though another's bare form has slices left for turns.
#[test]
fn a_first_slice_waits_for_no_turn() {
    for (gains, ends, kind) in KINDS {
        let mut rig = Rig::new(1);
        let mut long = Client::connect(&mut rig, NEAR, CLIENT, Protocol::Resp2);
        gain(&mut rig, &mut long, gains, &names(4 * SUBSCRIPTION_SLICE_NAMES, 16));
        let mut short = Client::connect(&mut rig, NEAR, OTHER, Protocol::Resp2);
        exchange(&mut rig, &mut short, &[&[gains.as_bytes(), b"a", b"b"]]);
        settle(&mut rig);
        long.send(&rig, &[&[ends.as_bytes()]]);
        rig.rounds(1);
        assert!(held(&rig, kind, CLIENT) > 0, "engagement: {ends}: slices are left");
        short.send(&rig, &[&[ends.as_bytes()]]);
        rig.rounds(1);
        assert_eq!(held(&rig, kind, OTHER), 0, "subs-first-turn: {ends}: it waited for a turn");
        assert!(held(&rig, kind, CLIENT) > 0, "engagement: {ends}: slices are left still");
    }
}

/// A command whose confirmations the account holds is one window, whatever receivers it takes: no
/// message stands between two of them, though the first name is a target while its client reads.
#[test]
fn no_message_stands_between_confirmations_the_account_holds() {
    let names = names(COMMAND_NAMES, 1_000);
    for (gains, ends, _) in KINDS {
        for verb in [gains, ends] {
            let mut rig = Rig::new(4);
            let mut client = Client::connect(&mut rig, NEAR, CLIENT, Protocol::Resp2);
            let other = Client::connect(&mut rig, NEAR, OTHER, Protocol::Resp2);
            let before = if verb == ends { COMMAND_NAMES } else { 0 };
            if verb == ends {
                gain(&mut rig, &mut client, gains, &names);
            }
            // Subscribed first, or ended last: a target for as long as any name is.
            let name = if verb == ends { &names[COMMAND_NAMES - 1] } else { &names[0] };
            other.send(&rig, &[&[b"PUBLISH", name, b"m"]]);
            settle(&mut rig);
            let (request, confirmed) = command(&client, verb, &names, before);
            // Its last piece ends the frame, and a publish meets each step of what it begins.
            offer(&mut rig, &request, verb);
            let (mut read, mut rounds, mut after) = (String::new(), 0, 0);
            while after < 64 {
                assert!(rounds < ROUNDS_MAX, "confirm-stalled: {verb}: {} B read", read.len());
                other.send(&rig, &[&[b"PUBLISH", name, b"m"]]);
                round_within(&mut rig, verb);
                read += &client.taken(&rig);
                rounds += 1;
                after += usize::from(read.len() >= confirmed.len());
            }
            assert!(read.contains("message\r\n"), "engagement: {verb}: a message was delivered");
            assert!(read.contains(&confirmed), "confirm-split: {verb}: between two confirmations");
        }
    }
}

/// A name whose confirmation alone is past the account is a window of one, which waits for all of
/// it: the short names before it are confirmed first, unread, and those behind it wait for its
/// read. It is charged its length as it enters, as any reply rendered whole is, and the gauge reads
/// that charge (ADR-0249 D8).
#[test]
fn a_name_past_the_account_is_a_window_of_one() {
    let long = "l".repeat(BOUND + 1).into_bytes();
    let names = [b"a".to_vec(), long, b"z".to_vec()];
    for (gains, ends, kind) in KINDS {
        let mut rig = Rig::new(1);
        let mut client = Client::connect(&mut rig, NEAR, CLIENT, Protocol::Resp3);
        for (verb, before, first) in [(gains, 0, 1), (ends, names.len(), names.len() - 1)] {
            rig.cells[NEAR].plane.shared.node.conn_reply_bytes_max.set(0);
            rig.hold_sends(NEAR, CLIENT, true);
            // Its answer is in flight, so what the command confirms stands in the output.
            client.send(&rig, &[&[b"PING"]]);
            rig.rounds(1);
            let (request, confirmed) = command(&client, verb, &names, before);
            for piece in request.chunks(512 << 10) {
                rig.send(NEAR, CLIENT, piece);
                rig.rounds(1);
            }
            rig.rounds(64);
            assert!(waits_for_room(&rig), "confirm-unpaced: {verb}: the long name does not wait");
            assert_eq!(held(&rig, kind, CLIENT), first, "confirm-window: {verb}: one took effect");
            rig.hold_sends(NEAR, CLIENT, false);
            let want = ["+PONG\r\n", &confirmed].concat();
            let (mut read, mut rounds) = (String::new(), 0);
            while read.len() < want.len() {
                assert!(rounds < ROUNDS_MAX, "confirm-stalled: {verb}: {} B", read.len());
                rig.rounds(1);
                read += &client.taken(&rig);
                rounds += 1;
            }
            assert!(read == want, "{verb}: {} B read of {}", read.len(), want.len());
            let most = rig.cells[NEAR].plane.shared.node.conn_reply_bytes_max.get();
            assert!(most > BOUND as u64, "confirm-unnoted: {verb}: the gauge reads {most} B");
            rig.rounds(8);
        }
        nothing_stands(&rig, ends);
    }
}

/// A window's confirmations are one write: their block is grown once, by whole receivers. Appended
/// a name at a time it doubles past two chunks, and 2.1 chunks of them would hold four.
#[test]
fn a_window_grows_its_block_once() {
    const NAMES: usize = 900;
    const LENGTH: usize = 120;
    let receivers = (NAMES * (LENGTH + BESIDE_NAME)).div_ceil(CHUNK);
    assert_eq!(receivers, 3, "engagement: a window of three receivers");
    let names = names(NAMES, LENGTH);
    for (gains, ends, _) in KINDS {
        let mut rig = Rig::new(1);
        let mut client = Client::connect(&mut rig, NEAR, CLIENT, Protocol::Resp2);
        gain(&mut rig, &mut client, gains, &names);
        rig.hold_sends(NEAR, CLIENT, true);
        let (request, confirmed) = command(&client, ends, &names, NAMES);
        assert!(confirmed.len() > 2 * CHUNK, "engagement: {} B", confirmed.len());
        offer(&mut rig, &request, ends);
        (0..64).for_each(|_| round_within(&mut rig, ends));
        let walked = rig.cells[NEAR].plane.conn_reply_bytes_for_sim() as usize;
        assert!(walked >= confirmed.len(), "engagement: {ends}: unread, {walked} B");
        assert!(walked <= receivers * CHUNK, "confirm-grown: {ends}: {walked} B held");
    }
}

/// A pipeline of subscriptions written before one confirmation is read is held at its account
/// (ADR-0249's RB13), and confirmed whole, in order, once its client reads.
#[test]
fn a_pipeline_of_subscriptions_unread_is_held() {
    let names = names(50_000, 6);
    let mut rig = Rig::new(1);
    let mut client = Client::connect(&mut rig, NEAR, CLIENT, Protocol::Resp2);
    rig.hold_sends(NEAR, CLIENT, true);
    let (mut sent, mut want) = (0, String::new());
    // A hundred commands a round, and as many behind the held one as its queue takes.
    for part in names.chunks(100) {
        let mut request = Vec::new();
        for name in part {
            let (one, confirmed) = command(&client, "SUBSCRIBE", core::slice::from_ref(name), sent);
            request.extend(one);
            want += &confirmed;
            sent += 1;
        }
        offer(&mut rig, &request, "RB13");
        if waits_for_room(&rig) {
            break;
        }
    }
    round_until_held(&mut rig, "RB13");
    (0..64).for_each(|_| round_within(&mut rig, "RB13"));
    let stand = held(&rig, SubKind::Channel, CLIENT);
    assert!(waits_for_room(&rig) && stand < sent, "RB13: {stand} names of {sent} stand");
    assert!(stand > 20_000, "engagement: {stand} names stand");
    rig.hold_sends(NEAR, CLIENT, false);
    let read = read_whole(&mut rig, &mut client, want.len(), "RB13");
    assert!(read == want, "RB13: {} B read of {}", read.len(), want.len());
}

/// A client gone while a window of its command waits for its read: the pump wakes, the rest of the
/// command runs with its confirmations dropped, and nothing of it stands on any cell.
#[test]
fn a_close_under_a_waiting_window_leaves_nothing() {
    let names = names(COMMAND_NAMES, 3 << 10);
    let (gains, ends, kind) = KINDS[0];
    for cells in [1, 4] {
        for verb in [gains, ends, "UNSUBSCRIBE of all"] {
            let leg = format!("{verb}, {cells} cells");
            let mut rig = Rig::new(cells);
            let mut client = Client::connect(&mut rig, NEAR, CLIENT, Protocol::Resp3);
            if verb != gains {
                gain(&mut rig, &mut client, gains, &names);
            }
            rig.hold_sends(NEAR, CLIENT, true);
            let request = match verb {
                "UNSUBSCRIBE of all" => wire_rig::frame(&[b"UNSUBSCRIBE"]),
                verb => command(&client, verb, &names, COMMAND_NAMES).0,
            };
            offer(&mut rig, &request, &leg);
            round_until_held(&mut rig, &leg);
            assert!(held(&rig, kind, CLIENT) > 0, "engagement: {leg}: names stand");
            rig.reset(NEAR, CLIENT);
            for _ in 0..256 {
                rig.rounds(1);
                let drift = |cell: &wire_rig::RigCell| cell.plane.pubsub_receiver_drift_for_sim();
                let drifted: usize = rig.cells.iter().map(drift).sum();
                assert_eq!(drifted, 0, "confirm-drift: {leg}: a name stands where none is held");
            }
            nothing_stands(&rig, &leg);
            let live = rig.cells[NEAR].plane.shared.conns.borrow().live();
            assert_eq!(live, 0, "{leg}: the slot vacates");
        }
    }
}

/// A stream that ends, or a node that stops, while a window waits for its client's read owes the
/// command whole: the windows left run as the client reads, each in its account, every
/// confirmation is read, and the connection then closes with nothing of it left on any cell.
#[test]
fn a_command_begun_before_its_streams_end_is_confirmed_whole() {
    let names = names(COMMAND_NAMES, 3 << 10);
    let (gains, ends, kind) = KINDS[0];
    // The cells, the names held before the command, and whether it is a bare form.
    for (cells, before, bare) in
        [(1, 0, false), (4, 0, false), (1, COMMAND_NAMES, false), (1, COMMAND_NAMES, true)]
    {
        let verb = if before == 0 { gains } else { ends };
        for stops in [false, true] {
            let end = if stops { "a stop" } else { "its end" };
            let leg = format!("{verb}, bare: {bare}, {cells} cells, {end}");
            let mut rig = Rig::new(cells);
            let mut client = Client::connect(&mut rig, NEAR, CLIENT, Protocol::Resp3);
            if before > 0 {
                gain(&mut rig, &mut client, gains, &names);
            }
            rig.hold_sends(NEAR, CLIENT, true);
            let (named, want) = command(&client, verb, &names, before);
            let request = if bare { wire_rig::frame(&[verb.as_bytes()]) } else { named };
            offer(&mut rig, &request, &leg);
            round_until_held(&mut rig, &leg);
            if stops {
                rig.cells.iter_mut().for_each(|cell| cell.plane.request_stop());
            } else {
                rig.eof(NEAR, CLIENT);
            }
            (0..64).for_each(|_| round_within(&mut rig, &leg));
            assert!(waits_for_room(&rig), "engagement: {leg}: its window waits still");
            assert!(held(&rig, kind, CLIENT) > 0, "engagement: {leg}: names stand");
            rig.hold_sends(NEAR, CLIENT, false);
            let read = read_whole(&mut rig, &mut client, want.len(), &leg);
            assert!(read == want, "confirm-cut: {leg}: {} B read of {}", read.len(), want.len());
            rig.rounds(256);
            assert_eq!(rig.closed(NEAR), [CLIENT], "{leg}: closed once it was answered");
            nothing_stands(&rig, &leg);
        }
    }
}

/// The connection's bound is asked of the whole command, before its first window: a command whose
/// first window alone would pass is refused whole, with no name gained (ADR-0248 D8).
#[test]
fn a_command_of_two_windows_is_refused_whole() {
    const LENGTH: usize = 3 << 10;
    let names = names(COMMAND_NAMES, LENGTH);
    for (gains, _, kind) in KINDS {
        let mut rig = Rig::new(1);
        let mut client = Client::connect(&mut rig, NEAR, CLIENT, Protocol::Resp2);
        let _lowered = Lowered::to(kind, COMMAND_NAMES as u64 - 1, LENGTH, 1);
        let (request, _) = command(&client, gains, &names, 0);
        offer(&mut rig, &request, gains);
        rig.rounds(64);
        assert_eq!(client.taken(&rig), "-ERR subscription limit reached\r\n", "{gains}");
        assert_eq!(held(&rig, kind, CLIENT), 0, "confirm-refused: {gains}: a window was gained");
        nothing_stands(&rig, gains);
    }
}

/// Whatever woke a pump whose window waits, one that finds its room has the server for its head:
/// the client's read is not what the command waits for any more.
#[test]
fn a_granted_window_waits_for_the_server() {
    let mut rig = Rig::new(1);
    let _client = Client::connect(&mut rig, NEAR, CLIENT, Protocol::Resp2);
    rig.cells[NEAR].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        let held = conn.reserve(Wants::ONE).expect("an empty account has room");
        conn.set_head_for_test(HeadWait::Destination(Awaits::Room(Wants::ONE)));
        let grant = conn.reserve_window(Some(held), Wants::ONE).expect("it fits");
        assert_eq!(conn.head(), HeadWait::Server);
        conn.give_back(grant);
        assert!(conn.owes_nothing(), "the first grant was given back");
        conn.set_head_for_test(HeadWait::None);
    });
}

/// The wakes a wait gives itself.
#[derive(Default)]
struct OwnWakes(AtomicUsize);

impl std::task::Wake for OwnWakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// A pump is woken by its id, whatever ended: a window that finds no room sleeps on, counted held
/// once however often it was woken, and its receivers are its once they fit. It wakes itself never,
/// and no send wakes it before they fit, so a client that reads slowly costs its cell no poll.
#[test]
fn a_wake_that_frees_no_room_moves_nothing() {
    let mut rig = Rig::new(1);
    let mut client = Client::connect(&mut rig, NEAR, CLIENT, Protocol::Resp2);
    // One answer is in flight, and the next stands in the output.
    rig.hold_sends(NEAR, CLIENT, true);
    for _ in 0..2 {
        client.send(&rig, &[&[b"PING"]]);
        rig.rounds(8);
    }
    let shared = Rc::clone(&rig.cells[NEAR].plane.shared);
    let mut key = None;
    shared.conns.borrow_mut().for_each_keyed_mut(|at, _| key = Some(at));
    let key = key.expect("the client's connection");
    let mut dispatched = None;
    let mut drained = Drained::over_no_window(&mut dispatched);
    let mut room = pin!(drained.room(&shared, key, Wants::for_test(32)));
    let own = Arc::new(OwnWakes::default());
    let waker = Waker::from(Arc::clone(&own));
    let mut woken = || room.as_mut().poll(&mut Context::from_waker(&waker));
    for wake in 0..4 {
        assert!(woken().is_pending(), "confirm-woken: wake {wake}: granted with no room");
        assert_eq!(shared.node.conn_reply_holds.get(), 1, "confirm-woken: held once");
        assert_eq!(own.0.load(Ordering::Relaxed), 0, "confirm-polls: a wait woke itself");
        let wakes = shared.with_conn(key, Conn::made_room);
        assert_eq!(wakes, Some(false), "confirm-polls: a send wakes it with 31 receivers of 32");
    }
    rig.hold_sends(NEAR, CLIENT, false);
    rig.rounds(8);
    assert_eq!(client.taken(&rig), "+PONG\r\n+PONG\r\n", "engagement: it read both");
    let Poll::Ready(Some(grant)) = woken() else { panic!("confirm-woken: it fits, and sleeps") };
    assert_eq!(shared.node.conn_reply_holds.get(), 1, "confirm-woken: held once");
    shared.with_conn(key, |conn| {
        assert!(!conn.owes_nothing(), "its receivers are promised");
        conn.give_back(grant);
        conn.set_head_for_test(HeadWait::None);
    });
}
