//! The Keep at the wire (ADR-0249 D9): a stream that waits its turn is kept at its producer while
//! its client takes what it is offered, and no longer; and the producer's S slots with 32 slow
//! readers in them. The rig's clock moves by a test's hand alone, so a second is a second of the
//! stall clock.

use inf_foundation::time::Nanos;

use super::*;

/// S, the producer's slots.
const SLOTS: u64 = crate::limits::REPLY_STREAMS_PER_CELL_MAX as u64;

/// `field` of the tripwires that `cell` reads of itself, by a client of its own.
fn tripwire(rig: &mut Rig, cell: usize, field: &str) -> u64 {
    const READER: RawFd = 9_500;
    if rig.written(cell, READER).is_empty() {
        rig.accept(cell, READER);
    }
    rig.rounds(1); // MAINTAIN flushes the counters
    let before = rig.written(cell, READER).len();
    rig.send(cell, READER, &frame(&[b"INFO", b"tripwires"]));
    rig.rounds(8);
    let written = rig.written(cell, READER);
    let text = String::from_utf8_lossy(&written[before..]);
    let line = text.lines().find_map(|line| line.strip_prefix(field)?.strip_prefix(':'));
    let line = line.unwrap_or_else(|| panic!("INFO names no {field}"));
    line.trim().parse().expect("a count")
}

/// The refusals of one clause at cell 1, and its longest stretch of them.
fn refusals(rig: &mut Rig, clause: &str) -> (u64, u64) {
    let stretch = format!("{clause}_stall_ms_max");
    (tripwire(rig, 1, clause), tripwire(rig, 1, &stretch))
}

/// The answer of an open that no slot is free for.
fn refusal() -> Vec<u8> {
    let refused = inf_wire::Refusal::CapacityBusy(inf_wire::Domain::Reply).render();
    format!("-{refused}\r\n").into_bytes()
}

/// A document over one chunk and under two, stored at cell 1; its key and its reply.
fn short_stored(rig: &mut Rig) -> (Vec<u8>, Vec<u8>) {
    let key = rig.key_on(1, "short");
    let items: Vec<String> =
        (0..2_400).map(|i| format!("\"item-{i:08}-abcdefghijklmnopq\"")).collect();
    let doc = format!("[{}]", items.join(",")).into_bytes();
    send_pieces(rig, 1, LOCAL, &frame(&[b"JSON.SET", &key, b"$", &doc]));
    assert_eq!(read_reply(rig, 1, LOCAL, 0, 5), b"+OK\r\n");
    let reply = [format!("${}\r\n", doc.len()).as_bytes(), &doc, b"\r\n"].concat();
    assert!(reply.len() > inf_fabric::limits::REPLY_CHUNK_BYTES_MAX, "the reply streams");
    (key, reply)
}

/// 32 connections that each ask for 32 large replies hold all S of a cell's slots for as long as
/// they read, however slowly: nobody is ended for another, and a large reply asked for meanwhile
/// answers `-TRYAGAIN` with nothing applied. The slots come back as they end, by their last byte
/// or their close, and the next large reply is served (ADR-0249 D5, D9; F16's counters).
#[test]
fn thirty_two_slow_readers_fill_a_cells_slots_and_give_them_back() {
    const READERS: core::ops::Range<RawFd> = 1_000..1_032;
    const OPENER: RawFd = 9_000;
    const PIPELINE: usize = 32;
    let mut rig = Rig::with_progress_credits(2, 16);
    rig.accept(0, OPENER);
    rig.accept(1, LOCAL);
    let (key, reply) = short_stored(&mut rig);
    let get = frame(&[b"JSON.GET", &key]);
    for fd in READERS {
        rig.accept(0, fd);
        rig.hold_sends(0, fd, true);
        rig.send(0, fd, &get.repeat(PIPELINE));
    }
    rig.rounds(1_024);
    assert_eq!(tripwire(&mut rig, 1, "reply_streams_in_use"), SLOTS, "engagement: S are held");
    let mut answered = 0;
    for pass in 1..=4 {
        // One send every four seconds: a chunk lasts each reader longer than the test.
        for fd in READERS {
            rig.hold_sends(0, fd, false);
        }
        rig.rounds(1);
        for fd in READERS {
            rig.hold_sends(0, fd, true);
        }
        for _ in 0..4 {
            rig.clock.advance(Nanos::from_secs(1));
            rig.rounds(256);
        }
        rig.send(0, OPENER, &get);
        assert_eq!(read_reply(&mut rig, 0, OPENER, answered, refusal().len()), refusal());
        answered += refusal().len();
        assert_eq!(refusals(&mut rig, "reply_stream_opens_refused"), (pass, (pass - 1) * 4_000));
    }
    assert!(tripwire(&mut rig, 0, "reply_stream_keeps") > SLOTS, "engagement: past one each");
    assert_eq!(tripwire(&mut rig, 1, "reply_stream_count_releases"), 0, "no reader was ended");
    assert_eq!(rig.closed(0), [], "no reader was closed");

    let (reading, leaving) = (READERS.start..READERS.start + 4, READERS.start + 4..READERS.end);
    for fd in leaving {
        rig.reset(0, fd);
        rig.hold_sends(0, fd, false);
    }
    rig.rounds(1_024);
    let in_use = tripwire(&mut rig, 1, "reply_streams_in_use");
    assert_eq!(in_use, 4 * PIPELINE as u64, "a closed connection's slots are free");
    rig.send(0, OPENER, &get);
    let served = read_reply(&mut rig, 0, OPENER, answered, reply.len());
    assert!(served == reply, "a large reply is served again");
    for fd in reading.clone() {
        rig.hold_sends(0, fd, false);
    }
    for fd in reading {
        let whole = read_reply(&mut rig, 0, fd, 0, PIPELINE * reply.len());
        assert!(whole == reply.repeat(PIPELINE), "a slow reader's replies are whole");
    }
    assert_eq!(tripwire(&mut rig, 1, "reply_streams_in_use"), 0, "each slot came back");
}

/// A client that takes nothing is sent no Keep past three periods, so an open that finds every
/// slot held ends its streams 10 s after, and is served (ADR-0249 D9): silence never holds a slot
/// for good. Until then the open is refused.
#[test]
fn a_silent_clients_stream_gives_way_to_an_open() {
    const OPENER: RawFd = 9_000;
    const PIPELINE: usize = 32;
    let mut rig = Rig::with_progress_credits(2, 16);
    rig.accept(0, OPENER);
    rig.accept(1, LOCAL);
    let (key, reply) = short_stored(&mut rig);
    let get = frame(&[b"JSON.GET", &key]);
    for fd in 1_000..1_032 {
        rig.accept(0, fd);
        rig.hold_sends(0, fd, true);
        rig.send(0, fd, &get.repeat(PIPELINE));
    }
    rig.rounds(1_024);
    assert_eq!(tripwire(&mut rig, 1, "reply_streams_in_use"), SLOTS, "engagement: S are held");
    let mut answered = 0;
    for second in 1..=17 {
        rig.clock.advance(Nanos::from_secs(1));
        rig.rounds(256);
        if second == 13 {
            rig.send(0, OPENER, &get);
            assert_eq!(read_reply(&mut rig, 0, OPENER, 0, refusal().len()), refusal());
            answered = refusal().len();
        }
    }
    let keeps = tripwire(&mut rig, 0, "reply_stream_keeps");
    // Every stream but each head's, whose chunk is in `out`, waits: due at 2 and at 4 seconds.
    assert_eq!(keeps, 2 * SLOTS, "silent-kept: no Keep once a send stood three periods");
    rig.send(0, OPENER, &get);
    rig.rounds(1_024);
    let served = &rig.written(0, OPENER)[answered..];
    assert!(served == reply, "silent-holds-a-slot: {} bytes", served.len());
    assert_eq!(tripwire(&mut rig, 1, "reply_stream_count_releases"), 1, "one open, one victim");
}

/// A stream lost while it waits gives its slot back at its next Keep, its reply's turn not come
/// (ADR-0249 D9): both of a client's streams lose their document to a flush, and with no byte
/// read the producer holds no slot two seconds later. The client reads the chunk it was sent and
/// its connection ends, as a stream lost at its own step does.
#[test]
fn a_stream_lost_while_it_waits_gives_its_slot_back_at_its_keep() {
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    let (key, local) = stored(&mut rig);
    rig.hold_sends(0, REMOTE, true);
    rig.send(0, REMOTE, &frame(&[b"JSON.GET", &key]).repeat(2));
    rig.rounds(64);
    assert_eq!(rig.cells[1].plane.reply_streams_for_sim().0, 2, "engagement: two streams");
    let before = rig.written(1, LOCAL).len();
    rig.send(1, LOCAL, &frame(&[b"FLUSHALL"]));
    assert_eq!(read_reply(&mut rig, 1, LOCAL, before, 5), b"+OK\r\n");
    assert_eq!(rig.cells[1].plane.reply_streams_for_sim().0, 2, "a flush visits no stream");
    for _ in 0..2 {
        rig.clock.advance(Nanos::from_secs(1));
        rig.rounds(16);
    }
    assert_eq!(rig.cells[1].plane.reply_streams_for_sim().0, 0, "lost-keeps-its-slot");
    assert_eq!(rig.closed(0), [], "the loss waits for the chunk in hand");
    rig.hold_sends(0, REMOTE, false);
    rig.rounds(256);
    let written = rig.written(0, REMOTE);
    assert!(!written.is_empty() && local.starts_with(&written), "the chunk it was sent, alone");
    assert_eq!(rig.closed(0), [REMOTE], "the reply cannot go on");
}

/// No iteration ends owing the steps' pass (ADR-0249 D3): what an iteration wants, a Keep of
/// MAINTAIN's walk last, its own FABRIC-OUT stages, and what finds no credit waits for a result,
/// so a cell with streams that wait parks between its Keeps.
#[test]
fn a_keep_is_staged_by_the_iteration_that_wants_it_and_the_cell_parks_after() {
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    let (key, _) = stored(&mut rig);
    rig.hold_sends(0, REMOTE, true);
    rig.send(0, REMOTE, &frame(&[b"JSON.GET", &key]).repeat(3));
    rig.rounds(64);
    let staged = |rig: &Rig| rig.cells[0].plane.shared.fabric.borrow().keeps();
    let mut most_wanted = 0;
    for _ in 0..2 {
        rig.clock.advance(Nanos::from_secs(1));
        for _ in 0..16 {
            rig.rounds(1);
            let waits = |conn: &mut Conn| conn.step_waits();
            let conn = rig.cells[0].plane.shared.conns.borrow().key_at(0).expect("the client");
            let wanted = rig.cells[0].plane.shared.with_conn(conn, waits).expect("its slot");
            most_wanted += usize::from(wanted);
            let owed = rig.cells[0].plane.shared.fabric.borrow().steps_owed();
            assert!(!owed, "an iteration ended owing the pass");
        }
    }
    // One progress credit a pair: the second and the third waited for a result with no pass owed.
    assert!(most_wanted > 0, "engagement: a Keep waited for a credit");
    assert_eq!(staged(&rig), 3, "each stream was kept");
    assert!(!rig.cells[0].plane.before_park(), "a cell whose streams were kept parks");
}

/// One sweep keeps every client's streams, each at the cell that serves it (ADR-0249 D9): a client
/// with a reply at each of two cells, and one with a single reply. Read again, each is whole.
#[test]
fn a_sweep_keeps_each_clients_streams_at_their_own_cells() {
    const SECOND: RawFd = 102;
    let mut rig = Rig::new(3);
    for fd in [REMOTE, SECOND] {
        rig.accept(0, fd);
        rig.hold_sends(0, fd, true);
    }
    rig.accept(1, LOCAL);
    let (key, reply) = short_stored(&mut rig);
    let other = rig.key_on(2, "short");
    let doc = &reply[reply.iter().position(|&byte| byte == b'[').expect("an array")..];
    set_again(&mut rig, &other, doc.strip_suffix(b"\r\n").expect("its frame's end"));
    let get = |key: &[u8]| frame(&[b"JSON.GET", key]);
    rig.send(0, REMOTE, &[get(&key), get(&other)].concat());
    rig.send(0, SECOND, &get(&key));
    rig.rounds(64);
    let in_use = [1, 2].map(|cell| tripwire(&mut rig, cell, "reply_streams_in_use"));
    assert_eq!(in_use, [2, 1], "engagement: three streams, at two cells");
    for _ in 0..2 {
        rig.clock.advance(Nanos::from_secs(1));
        rig.rounds(16);
    }
    assert_eq!(tripwire(&mut rig, 0, "reply_stream_keeps"), 3, "sweep-skips-a-stream");
    for (fd, replies) in [(REMOTE, 2), (SECOND, 1)] {
        rig.hold_sends(0, fd, false);
        let read = read_settled(&mut rig, 0, fd, replies * reply.len());
        assert!(read == reply.repeat(replies), "each reply as it was asked for");
    }
}

/// Sets `key`'s document again at its owner.
fn set_again(rig: &mut Rig, key: &[u8], doc: &[u8]) {
    let before = rig.written(1, LOCAL).len();
    send_pieces(rig, 1, LOCAL, &frame(&[b"JSON.SET", key, b"$", doc]));
    assert_eq!(read_reply(rig, 1, LOCAL, before, 5), b"+OK\r\n");
}

/// Two replies of the document behind a client that takes nothing yet, and the document set again
/// under them: the bytes its owner charges for the version they hold.
fn held_under(rig: &mut Rig, key: &[u8]) -> u64 {
    rig.hold_sends(0, REMOTE, true);
    rig.send(0, REMOTE, &frame(&[b"JSON.GET", key]).repeat(2));
    rig.rounds(64);
    set_again(rig, key, format!("\"{}\"", "n".repeat(80 << 10)).as_bytes());
    let mut owner = rig.cells[1].plane.shared.store.borrow_mut();
    owner.db_mut(0).cell_mut().holds().retained_charge_bytes()
}

/// A Keep that FABRIC-IN has read shields its stream from an open read behind it in the same
/// iteration, as a `Next` does (ADR-0249 D9, `Asked`): the owner stalled 12 s with the version of
/// a client that reads, and the open's own bytes fit only in that version's place.
#[test]
fn a_keep_read_before_an_open_shields_its_stream() {
    const OPENER: RawFd = 9_000;
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(0, OPENER);
    rig.accept(1, LOCAL);
    let (key, reply) = short_stored(&mut rig);
    let charge = held_under(&mut rig, &key);
    assert!(charge >= reply.len() as u64 / 2, "engagement: the set left a version held");
    rig.hold_sends(0, REMOTE, false);
    let read = read_settled(&mut rig, 0, REMOTE, 2 * reply.len());
    assert!(read == reply.repeat(2), "the first pass reads the version it asked for");
    rig.rounds(64);
    rig.cells[1].plane.shared.store.borrow_mut().set_retained_cap_for_sim(charge);

    let doc = &reply[reply.iter().position(|&byte| byte == b'[').expect("an array")..];
    set_again(&mut rig, &key, doc.strip_suffix(b"\r\n").expect("its frame's end"));
    assert_eq!(held_under(&mut rig, &key), charge, "engagement: no room beside the version");
    rig.freeze(0, true);
    for _ in 0..12 {
        rig.clock.advance(Nanos::from_secs(1));
        rig.rounds(1);
    }
    rig.freeze(1, true);
    rig.freeze(0, false);
    for _ in 0..2 {
        rig.clock.advance(Nanos::from_secs(1));
        rig.rounds(1);
    }
    let keeps = rig.cells[0].plane.shared.fabric.borrow().keeps();
    rig.send(0, OPENER, &frame(&[b"JSON.GET", &key, b"INDENT", b"  "]));
    rig.rounds(2);
    rig.freeze(1, false);
    let answer = read_reply(&mut rig, 0, OPENER, 0, refusal().len());
    assert_eq!(answer, refusal(), "asked-keep-lost: the open took the version");
    assert!(keeps > 0, "engagement: the Keep left before the open");
    rig.hold_sends(0, REMOTE, false);
    let read = read_settled(&mut rig, 0, REMOTE, 4 * reply.len());
    assert!(read == reply.repeat(4), "asked-keep-lost: the client reads its replies whole");
}

/// A stream ahead of a command that waits at its dispatch is kept though nothing is in flight to
/// its client (ADR-0249 D9): `PUBSUB CHANNELS` waits 15 s on a cell that does not answer, the pump
/// writes nothing meanwhile, and an open whose bytes fit only in place of the stream's version is
/// refused. The document then arrives as it was asked for, and the list once.
#[test]
fn a_stream_ahead_of_a_command_that_waits_is_kept() {
    const OPENER: RawFd = 9_000;
    const SUBSCRIBER: RawFd = 9_001;
    let mut rig = Rig::new(3);
    for fd in [REMOTE, OPENER, SUBSCRIBER] {
        rig.accept(0, fd);
    }
    rig.accept(1, LOCAL);
    let (key, reply) = short_stored(&mut rig);
    rig.send(0, SUBSCRIBER, &frame(&[b"SUBSCRIBE", b"news"]));
    rig.rounds(16);
    let charge = held_under(&mut rig, &key);
    rig.hold_sends(0, REMOTE, false);
    let first = read_settled(&mut rig, 0, REMOTE, 2 * reply.len()).len();
    assert_eq!(first, 2 * reply.len(), "the first pass reads its replies whole");
    rig.rounds(64);
    rig.cells[1].plane.shared.store.borrow_mut().set_retained_cap_for_sim(charge);

    let doc = &reply[reply.iter().position(|&byte| byte == b'[').expect("an array")..];
    set_again(&mut rig, &key, doc.strip_suffix(b"\r\n").expect("its frame's end"));
    rig.freeze(2, true);
    let mut late = frame(&[b"JSON.GET", &key]);
    late.extend(frame(&[b"PUBSUB", b"CHANNELS"]));
    rig.send(0, REMOTE, &late);
    rig.rounds(64);
    assert_eq!(tripwire(&mut rig, 1, "reply_streams_in_use"), 1, "engagement: a stream waits");
    set_again(&mut rig, &key, format!("\"{}\"", "n".repeat(80 << 10)).as_bytes());
    let mut answered = 0;
    for _ in 0..15 {
        rig.clock.advance(Nanos::from_secs(1));
        rig.rounds(8);
        rig.send(0, OPENER, &frame(&[b"JSON.GET", &key, b"INDENT", b"  "]));
        let answer = read_reply(&mut rig, 0, OPENER, answered, refusal().len());
        assert_eq!(answer, refusal(), "waiting-window-unkept: the open took the version");
        answered += refusal().len();
    }
    assert_eq!(rig.written(0, REMOTE).len(), first, "engagement: the pump has written nothing");
    assert!(tripwire(&mut rig, 0, "reply_stream_keeps") >= 6, "engagement: a Keep every 2 s");
    assert_eq!(refusals(&mut rig, "reply_own_bytes_refused"), (15, 14_000), "one stretch");
    for clause in ["reply_stream_opens_refused", "reply_captures_refused"] {
        assert_eq!(refusals(&mut rig, clause), (0, 0), "{clause}: another clause's");
    }
    rig.freeze(2, false);
    let want = [&reply[..], b"*1\r\n$4\r\nnews\r\n"].concat();
    let read = read_settled(&mut rig, 0, REMOTE, first + want.len());
    assert!(read[first..] == want, "the document as it was asked for, then the list once");
}

/// An answer that lands while its connection closes, the close ordered and not yet complete, wakes
/// the pump of a head whose chunk was still in `out` (ADR-0249 D4, D9): the slot sends nothing
/// more, so that chunk is done with, and every slot comes back before the close completes.
#[test]
fn a_keep_answered_while_its_connection_closes_gives_its_slots_back() {
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    let (key, _) = stored(&mut rig);
    rig.hold_sends(0, REMOTE, true);
    rig.send(0, REMOTE, &frame(&[b"JSON.GET", &key]).repeat(2));
    rig.rounds(64);
    rig.freeze(1, true);
    for _ in 0..2 {
        rig.clock.advance(Nanos::from_secs(1));
        rig.rounds(4);
    }
    let keeps = rig.cells[0].plane.shared.fabric.borrow().keeps();
    assert_eq!(keeps, 1, "engagement: a Keep is out toward the stopped cell");
    rig.hold_closes(0, REMOTE);
    rig.reset(0, REMOTE);
    rig.rounds(4);
    assert_eq!(rig.cells[1].plane.reply_streams_for_sim().0, 2, "engagement: both slots are held");
    rig.freeze(1, false);
    rig.rounds(64);
    assert_eq!(rig.cells[1].plane.reply_streams_for_sim().0, 0, "closing-keeps-its-slots");
    rig.deliver_closed(0, REMOTE);
    rig.rounds(64);
    assert_eq!(rig.cells[0].plane.shared.conns.borrow().live(), 0, "the slot retired");
}
