//! A streamed reply at the wire (ADR-0229 D2 to D5, D8): a remote `JSON.GET` of a document whose
//! reply is over one chunk streams from its owner to a client that reads slowly. Cell 1 owns the
//! key; a client of cell 0 asks for it. While that client's sends are held, its connection holds
//! at most the one chunk its receiver copied into `out`, and the stream stays open at the owner;
//! once released, the bytes it reads are the owner's local reply's, byte for byte.

use super::credit::StepEvent;
use super::wire_rig::{Rig, RigCell, frame};
use super::*;

/// The client on cell 0, whose `JSON.GET` crosses to the key's owner.
const REMOTE: RawFd = 100;

/// A client on cell 1, the key's owner, which writes the document and reads
/// it locally.
const LOCAL: RawFd = 101;

/// Rounds a reply may take before the test calls it stalled: the remote
/// reply leaves one 4 KiB send buffer a round.
const ROUNDS_MAX: usize = 4_096;

/// The rig's receive buffer: a request past it arrives in pieces.
const PIECE_BYTES: usize = 4_096;

/// A document whose compact text is about 180 KiB: three chunks.
fn document() -> Vec<u8> {
    let items: Vec<String> =
        (0..4_000).map(|i| format!("{{\"id\":{i},\"name\":\"item-{i:08}-abcdefghij\"}}")).collect();
    format!("[{}]", items.join(",")).into_bytes()
}

/// `request` sent on `fd` of `cell` in receive-buffer pieces.
fn send_pieces(rig: &mut Rig, cell: usize, fd: RawFd, request: &[u8]) {
    for piece in request.chunks(PIECE_BYTES) {
        rig.send(cell, fd, piece);
        rig.rounds(1);
    }
}

/// Runs the node until `fd` of `cell` has written `len` bytes past
/// `before`, and returns them.
fn read_reply(rig: &mut Rig, cell: usize, fd: RawFd, before: usize, len: usize) -> Vec<u8> {
    let mut rounds = 0;
    while rig.written(cell, fd).len() < before + len {
        assert!(rounds < ROUNDS_MAX, "cell {cell} wrote no whole reply in {ROUNDS_MAX} rounds");
        rig.rounds(1);
        rounds += 1;
    }
    rig.rounds(4);
    let written = rig.written(cell, fd);
    assert_eq!(written.len(), before + len, "nothing follows the reply");
    written[before..].to_vec()
}

/// The bytes the client of cell 0 holds staged in `out`.
fn remote_out_bytes(rig: &Rig) -> usize {
    let mut staged = 0;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        staged += conn.link_mut().map_or(0, |link| link.out_len());
    });
    staged
}

/// The document's key on cell 1, set through cell 1's own client, and its
/// local reply.
fn stored(rig: &mut Rig) -> (Vec<u8>, Vec<u8>) {
    stored_after(rig, 0)
}

/// [`stored`], on a local client that has read `read` bytes already.
fn stored_after(rig: &mut Rig, read: usize) -> (Vec<u8>, Vec<u8>) {
    let key = rig.key_on(1, "doc");
    let doc = document();
    send_pieces(rig, 1, LOCAL, &frame(&[b"JSON.SET", &key, b"$", &doc]));
    let set = read_reply(rig, 1, LOCAL, read, 5);
    assert_eq!(set, b"+OK\r\n");
    let before = rig.written(1, LOCAL).len();
    rig.send(1, LOCAL, &frame(&[b"JSON.GET", &key]));
    let mut rounds = 0;
    while !rig.written(1, LOCAL).ends_with(b"]\r\n") {
        assert!(rounds < ROUNDS_MAX, "the local reply never ended");
        rig.rounds(1);
        rounds += 1;
    }
    let local = rig.written(1, LOCAL)[before..].to_vec();
    (key, local)
}

/// A remote `JSON.GET` over one chunk is a stream, and a reader that does
/// not read holds the producer's stream open with one chunk in `out`, not
/// the whole reply; read, its bytes are the local reply's.
#[test]
fn a_remote_json_get_streams_to_a_slow_reader_byte_for_byte() {
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    let (key, local) = stored(&mut rig);
    assert!(
        local.len() > 2 * inf_fabric::limits::REPLY_CHUNK_BYTES_MAX,
        "the reply is chunks: {:?}",
        String::from_utf8_lossy(&local[..local.len().min(120)]),
    );
    rig.hold_sends(0, REMOTE, true);
    rig.send(0, REMOTE, &frame(&[b"JSON.GET", &key]));
    rig.rounds(256);
    let (in_use, opened, _) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!(opened, 1, "the owner opened one stream");
    assert_eq!(in_use, 1, "a reader that does not read keeps its stream open");
    let staged = remote_out_bytes(&rig);
    assert!(staged > 0, "the first chunk reached `out`");
    assert!(
        staged <= inf_fabric::limits::REPLY_CHUNK_BYTES_MAX,
        "a slow reader's connection holds one chunk, not the reply: {staged} B",
    );
    rig.hold_sends(0, REMOTE, false);
    let remote = read_reply(&mut rig, 0, REMOTE, 0, local.len());
    assert!(remote == local, "the streamed reply is the local reply, byte for byte");
    let (in_use, opened, diagnosed) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!((in_use, opened, diagnosed), (0, 1, 0), "the stream ended at its last chunk");
    assert_eq!(rig.cells[1].plane.reply_eager_over_chunk(), 0, "no reply over a chunk went whole");
    // The owner's observer heard the stream, not a whole reply: its begin
    // with the frame's length, its chunks, which are the local reply, and
    // its end.
    let heard = rig.cells[1].plane.shared.observer.get();
    assert_eq!((heard.begun, heard.ended, heard.aborted), (1, 1, 0), "one stream, ended");
    assert_eq!(heard.length_bytes, local.len() as u64, "its begin carries the frame's length");
    assert!(heard.chunks == local, "its chunks reassemble into the local reply");
    drop(heard);
    // L5: the owner's chunk scratch, kept between rounds, is in a counted
    // domain once MAINTAIN flushes it.
    rig.clock.advance(inf_foundation::time::Nanos::from_secs(2));
    rig.rounds(4);
    let wire = kept_beside_the_pool(&rig, 1);
    let chunk = inf_fabric::limits::REPLY_CHUNK_BYTES_MAX as u64;
    assert!(wire >= chunk / 2, "the owner's chunk scratch is in its wire buffers: {wire} B");
    assert!(wire <= 2 * chunk, "the scratch keeps about one chunk: {wire} B");
}

/// A stream lost before its first byte answers one whole `-TRYAGAIN`
/// (ADR-0229 D4): no byte of the frame enters `out` at the open, its bulk
/// header leading the first chunk. The owner opens the stream, its database
/// is flushed before the first step, and that `Next` answers `Released`: the
/// client reads the refusal alone, then its next command's reply.
#[test]
fn a_stream_lost_before_its_first_byte_answers_one_whole_tryagain() {
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    let (key, _) = stored(&mut rig);
    rig.send(0, REMOTE, &frame(&[b"JSON.GET", &key]));
    let mut rounds = 0;
    while rig.cells[1].plane.reply_streams_for_sim().1 == 0 {
        assert!(rounds < ROUNDS_MAX, "the owner opened no stream");
        rig.rounds(1);
        rounds += 1;
    }
    let heard = rig.cells[1].plane.shared.observer.get().chunks.len();
    assert_eq!(heard, 0, "engagement: the source is lost before the first step");
    rig.cells[1].plane.shared.store.borrow_mut().flush_all(inf_foundation::time::Nanos(1));
    let refusal = inf_wire::Refusal::CapacityBusy(inf_wire::Domain::Reply).render();
    let want = format!("-{refusal}\r\n").into_bytes();
    let wire = read_settled(&mut rig, 0, REMOTE, want.len());
    assert!(
        wire == want,
        "one whole refusal, no byte of the frame: {:?}",
        String::from_utf8_lossy(&wire)
    );
    rig.send(0, REMOTE, &frame(&[b"PING"]));
    let pong = read_reply(&mut rig, 0, REMOTE, want.len(), 7);
    assert_eq!(pong, b"+PONG\r\n", "the connection stays");
    let heard = rig.cells[1].plane.shared.observer.get();
    assert_eq!((heard.begun, heard.ended, heard.aborted), (1, 0, 1), "the stream ended lost");
}

/// A stream keeps its pipeline's order (ADR-0249 D5): `PING`, a streamed
/// `JSON.GET`, a `SET` its owner executes, `SELECT 1`, a second `JSON.GET`
/// and `PING` in one write to a reader that is held. The open stream holds
/// one entry of the connection's budget: with another free the `SET` behind
/// it is sent and runs, its reply waiting its turn, and with none it waits.
/// `SELECT` waits for every reply before it; the client then reads each reply
/// in command order, the frame whole between them.
#[test]
fn a_stream_keeps_its_pipelines_order() {
    for (entries, ran) in [(1, 1), (2, 2), (crate::limits::conn_streams(2), 2)] {
        keeps_order(entries, ran);
    }
}

/// `ran` keys stand at the owner while the stream is open.
fn keeps_order(entries: u32, ran: u64) {
    let mut rig = Rig::new(2);
    rig.cells[0].plane.set_conn_streams_for_sim(entries);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    let (key, local) = stored(&mut rig);
    let other = rig.key_on(1, "other");
    let keys = |rig: &Rig| rig.cells[1].plane.shared.store.borrow().db(0).map_or(0, |db| db.len());
    let get = frame(&[b"JSON.GET", &key]);
    let pipeline = [
        frame(&[b"PING"]),
        get.clone(),
        frame(&[b"SET", &other, b"v"]),
        frame(&[b"SELECT", b"1"]),
        get,
        frame(&[b"PING"]),
    ]
    .concat();
    rig.hold_sends(0, REMOTE, true);
    rig.send(0, REMOTE, &pipeline);
    rig.rounds(256);
    let (in_use, opened, _) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!((in_use, opened), (1, 1), "engagement: the stream is open, its reader held");
    assert_eq!(keys(&rig) as u64, ran, "keys at the owner, {entries} entries");
    let mut dbs = Vec::new();
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| dbs.push(conn.cx.db));
    assert_eq!(dbs, [0], "SELECT waits behind the stream's reply");
    rig.hold_sends(0, REMOTE, false);
    let mut want = b"+PONG\r\n".to_vec();
    want.extend_from_slice(&local);
    want.extend_from_slice(b"+OK\r\n+OK\r\n$-1\r\n+PONG\r\n");
    let wire = read_reply(&mut rig, 0, REMOTE, 0, want.len());
    assert!(wire == want, "the replies in command order, the stream's frame whole");
}

/// A stream's open asks own bytes for what its emitter keeps (ADR-0229 D9,
/// I23), read before its first step: the stream of a document two containers
/// deep is charged the least charge. The control, a document one container
/// deep, keeps no frames and is charged nothing.
#[test]
fn a_nested_documents_stream_is_charged_its_emitter_at_the_open() {
    let flat: Vec<String> = (0..8_000).map(|i| format!("\"item-{i:08}-abcdefghij\"")).collect();
    let flat = format!("[{}]", flat.join(",")).into_bytes();
    let least = inf_store::limits::REPLY_RETAINED_CHARGE_BYTES_MIN;
    for (doc, charge) in [(document(), least), (flat, 0)] {
        let mut rig = Rig::new(2);
        rig.accept(0, REMOTE);
        rig.accept(1, LOCAL);
        let key = rig.key_on(1, "doc");
        send_pieces(&mut rig, 1, LOCAL, &frame(&[b"JSON.SET", &key, b"$", &doc]));
        assert_eq!(read_reply(&mut rig, 1, LOCAL, 0, 5), b"+OK\r\n");
        rig.send(0, REMOTE, &frame(&[b"JSON.GET", &key]));
        let mut rounds = 0;
        while rig.cells[1].plane.reply_streams_for_sim().1 == 0 {
            assert!(rounds < ROUNDS_MAX, "the owner opened no stream");
            rig.rounds(1);
            rounds += 1;
        }
        let heard = rig.cells[1].plane.shared.observer.get().chunks.len();
        assert_eq!(heard, 0, "engagement: the charge is read before any step");
        let mut owner = rig.cells[1].plane.shared.store.borrow_mut();
        let charged = owner.db_mut(0).cell_mut().holds().retained_charge_bytes();
        drop(owner);
        assert_eq!(
            charged, charge,
            "a nested document's stream charged the least charge at its open"
        );
        let mut want = format!("${}\r\n", doc.len()).into_bytes();
        want.extend_from_slice(&doc);
        want.extend_from_slice(b"\r\n");
        let remote = read_reply(&mut rig, 0, REMOTE, 0, want.len());
        assert!(remote == want, "the streamed reply is the document's text, byte for byte");
    }
}

/// One FABRIC-IN that reads two consumers' `Next`s holds one chunk's bytes,
/// not one a `Next` (L5): two cells' clients each hold a stream of the
/// owner's document, the owner frozen while both stage their next step, so
/// its first drain after the thaw reads both. Each chunk is emitted into the
/// owner's one buffer and staged before the next, so its wire buffers, read
/// before any stream and after both, do not move; a buffer that grew a chunk
/// a `Next` would.
#[test]
fn a_drain_that_reads_two_nexts_holds_one_chunk() {
    const OTHER: RawFd = 104;
    let mut rig = Rig::new(3);
    rig.accept(0, REMOTE);
    rig.accept(2, OTHER);
    rig.accept(1, LOCAL);
    let (key, local) = stored(&mut rig);
    let wire = |rig: &mut Rig| {
        rig.clock.advance(inf_foundation::time::Nanos::from_secs(2));
        rig.rounds(4);
        kept_beside_the_pool(rig, 1)
    };
    let before = wire(&mut rig);
    for (cell, fd) in [(0, REMOTE), (2, OTHER)] {
        rig.hold_sends(cell, fd, true);
        rig.send(cell, fd, &frame(&[b"JSON.GET", &key]));
    }
    rig.rounds(256);
    let (in_use, _, _) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!(in_use, 2, "engagement: two streams open, each first chunk in `out`");
    rig.freeze(1, true);
    for (cell, fd) in [(0, REMOTE), (2, OTHER)] {
        rig.hold_sends(cell, fd, false);
    }
    rig.rounds(16);
    for cell in [0, 2] {
        let out = rig.cells[cell].plane.shared.fabric.borrow().steps_out(CellId(1));
        assert_eq!(out, 1, "engagement: cell {cell}'s Next waits in the frozen owner's ring");
    }
    rig.freeze(1, false);
    for (cell, fd) in [(0, REMOTE), (2, OTHER)] {
        let remote = read_reply(&mut rig, cell, fd, 0, local.len());
        assert!(remote == local, "each reply is the local reply, byte for byte");
    }
    assert_eq!(wire(&mut rig), before, "the owner's wire buffers held one chunk throughout");
}

/// What `cell`'s wire buffers hold beside its receive pool, which the gauge
/// counts whole: a gauge that lost the pool ends the test by name.
fn kept_beside_the_pool(rig: &Rig, cell: usize) -> u64 {
    let RigCell { reactor, plane, .. } = &rig.cells[cell];
    let pool = reactor.pool().reserved_bytes() as u64;
    let gauge = plane.shared.node.wire_buffers_bytes.get();
    gauge
        .checked_sub(pool)
        .unwrap_or_else(|| panic!("THE POOL IS NOT COUNTED: {gauge} of {pool} B"))
}

/// Runs the node until `fd` of `cell` has written `want` bytes, or wrote
/// nothing new for a while, and returns what it wrote.
fn read_settled(rig: &mut Rig, cell: usize, fd: RawFd, want: usize) -> Vec<u8> {
    let (mut idle, mut seen) = (0, 0);
    for _ in 0..ROUNDS_MAX {
        let len = rig.written(cell, fd).len();
        if len >= want || idle > 64 {
            break;
        }
        (idle, seen) = if len == seen { (idle + 1, seen) } else { (0, len) };
        rig.rounds(1);
    }
    rig.written(cell, fd)
}

/// Only the whole form streams (ADR-0229 D2, I31): a remote `JSON.GET` of
/// `paths` over one chunk is answered whole, byte for byte as its owner
/// answers it locally, ending in `ends`, and the owner counts it an eager
/// reply.
fn hold_paths_to_the_local_reply(paths: &[&[u8]], ends: &[u8]) {
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    let (key, _) = stored(&mut rig);
    let argv: Vec<&[u8]> =
        [b"JSON.GET", key.as_slice()].into_iter().chain(paths.iter().copied()).collect();
    let request = frame(&argv);
    let before = rig.written(1, LOCAL).len();
    rig.send(1, LOCAL, &request);
    let local = read_settled(&mut rig, 1, LOCAL, usize::MAX)[before..].to_vec();
    assert!(local.ends_with(ends), "the local reply is the paths' own");
    rig.send(0, REMOTE, &request);
    let remote = read_settled(&mut rig, 0, REMOTE, local.len());
    assert!(remote == local, "a path's reply is the local reply, byte for byte");
    let (_, opened, _) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!(opened, 0, "a path's reply opens no stream");
    assert_eq!(rig.cells[1].plane.reply_eager_over_chunk(), 1, "counted an eager reply");
}

#[test]
fn a_remote_json_get_of_a_path_is_the_local_reply() {
    hold_paths_to_the_local_reply(&[b"$"], b"]]\r\n");
}

#[test]
fn a_remote_json_get_of_several_paths_is_the_local_reply() {
    hold_paths_to_the_local_reply(&[b"$", b"."], b"]}\r\n");
}

/// A frame is never split (ADR-0229 D2, D8): a RESP3 push that reaches a
/// subscriber while its streamed reply's frame is open in `out` waits
/// behind the frame and follows its last chunk. The client reads the
/// local reply whole, then the push.
#[test]
fn a_push_mid_stream_follows_the_frame() {
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    let (key, local) = stored(&mut rig);
    rig.send(0, REMOTE, &frame(&[b"HELLO", b"3"]));
    rig.send(0, REMOTE, &frame(&[b"SUBSCRIBE", b"news"]));
    rig.rounds(16);
    let before = rig.written(0, REMOTE).len();
    rig.hold_sends(0, REMOTE, true);
    rig.send(0, REMOTE, &frame(&[b"JSON.GET", &key]));
    rig.rounds(256);
    let open = remote_out_bytes(&rig);
    assert!(open > 0, "engagement: the frame is open in `out`");
    rig.send(1, LOCAL, &frame(&[b"PUBLISH", b"news", b"mid"]));
    rig.rounds(64);
    let push = b">3\r\n$7\r\nmessage\r\n$4\r\nnews\r\n$3\r\nmid\r\n";
    assert_eq!(remote_out_bytes(&rig), open + push.len(), "engagement: the push reached the link");
    rig.hold_sends(0, REMOTE, false);
    let wire = read_reply(&mut rig, 0, REMOTE, before, local.len() + push.len());
    assert!(wire[..local.len()] == local[..], "the frame is whole: the local reply, byte for byte");
    assert_eq!(&wire[local.len()..], push, "the push follows the frame");
}

/// A named namespace's remote `JSON.GET` takes the same mark by the same
/// arm (ADR-0229 D5): through `ApplyNs` its owner opens the stream, and the
/// client reads the owner's local reply, byte for byte.
#[test]
fn a_named_namespaces_remote_json_get_streams() {
    let namespace = inf_store::NsSpec {
        id: NsId(inf_store::FIRST_NAMED_NS_ID),
        name: b"docs".to_vec(),
        mode: NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    };
    let mut rig = Rig::with_namespaces(2, &[namespace]);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    for (cell, fd) in [(0, REMOTE), (1, LOCAL)] {
        rig.send(cell, fd, &frame(&[b"INF.NS", b"USE", b"docs"]));
        assert_eq!(read_reply(&mut rig, cell, fd, 0, 5), b"+OK\r\n");
    }
    let (key, local) = stored_after(&mut rig, 5);
    rig.send(0, REMOTE, &frame(&[b"JSON.GET", &key]));
    let remote = read_reply(&mut rig, 0, REMOTE, 5, local.len());
    assert!(remote == local, "the streamed reply is the local reply, byte for byte");
    let (in_use, opened, _) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!((in_use, opened), (0, 1), "the owner opened one stream through `ApplyNs`");
    assert_eq!(rig.cells[1].plane.reply_eager_over_chunk(), 0, "no reply over a chunk went whole");
    let owner = rig.cells[1].plane.shared.store.borrow();
    let held = owner.ns_store(NsId(inf_store::FIRST_NAMED_NS_ID)).map_or(0, |store| store.len());
    assert_eq!(held, 1, "the document is the namespace's");
}

/// The connection's [`HeadWait`] on cell 0.
fn remote_head(rig: &Rig) -> HeadWait {
    let mut head = None;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| head = Some(conn.head()));
    head.expect("the client is connected")
}

/// The head waits on the client while a stream's chunk is in `out`, and on
/// the server at each other wait of the stream (ADR-0229 D10): for its first
/// outcome and for a step's result, the owner frozen at each. A `PING`
/// queued behind it takes nothing of it, and once both are answered the pump
/// is parked idle.
#[test]
fn the_head_waits_on_its_client_while_a_chunk_is_in_out() {
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    let (key, local) = stored(&mut rig);
    assert_eq!(remote_head(&rig), HeadWait::None, "a silent client's pump is parked");
    rig.freeze(1, true);
    rig.hold_sends(0, REMOTE, true);
    rig.send(0, REMOTE, &frame(&[b"JSON.GET", &key]));
    rig.rounds(16);
    assert_eq!(remote_head(&rig), HeadWait::Server, "its first outcome is the owner's to send");
    rig.freeze(1, false);
    rig.rounds(256);
    assert_eq!(
        remote_head(&rig),
        HeadWait::Destination(Awaits::Chunk),
        "a chunk is in `out`, its client asleep"
    );
    rig.send(0, REMOTE, &frame(&[b"PING"]));
    rig.rounds(16);
    assert_eq!(
        remote_head(&rig),
        HeadWait::Destination(Awaits::Chunk),
        "a command behind the head moves nothing"
    );
    rig.freeze(1, true);
    rig.hold_sends(0, REMOTE, false);
    rig.rounds(64);
    let out = rig.cells[0].plane.shared.fabric.borrow().steps_out(CellId(1));
    assert_eq!(out, 1, "engagement: the chunk left and the next step is out");
    assert_eq!(remote_head(&rig), HeadWait::Server, "a step's result is the owner's to send");
    rig.freeze(1, false);
    let mut want = local;
    want.extend_from_slice(b"+PONG\r\n");
    let read = read_reply(&mut rig, 0, REMOTE, 0, want.len());
    assert!(read == want, "the local reply byte for byte, then the PING's");
    assert_eq!(remote_head(&rig), HeadWait::None, "its pump is parked again");
}

/// A close owes its open stream's Cancel (ADR-0229 D5, I33): a client
/// reset with its stream open leaves no producer slot in use once the
/// close drains, and its results reach its entry, none a stray. The close
/// finds a send in flight, whose buffer only its completion returns: the
/// pool panics on a release before it.
#[test]
fn a_close_mid_stream_cancels_its_stream() {
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    let (key, _) = stored(&mut rig);
    rig.hold_sends(0, REMOTE, true);
    rig.send(0, REMOTE, &frame(&[b"JSON.GET", &key]));
    rig.rounds(256);
    let (in_use, _, _) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!(in_use, 1, "engagement: a close with its stream open");
    let mut in_flight = 0;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        in_flight += usize::from(conn.link_mut().is_some_and(|link| link.send_inflight()));
    });
    assert_eq!(in_flight, 1, "engagement: a close with its send in flight");
    // The reset lands while the send is still held, so the close meets it
    // in flight; released, the send completes after the close.
    rig.reset(0, REMOTE);
    rig.rounds(1);
    rig.hold_sends(0, REMOTE, false);
    rig.rounds(256);
    let (in_use, opened, _) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!((in_use, opened), (0, 1), "the close's Cancel freed the owner's slot");
    assert_eq!(rig.cells[0].plane.reply_stray_results(), 0, "no result of the close is a stray");
    let heard = rig.cells[1].plane.shared.observer.get();
    assert_eq!(
        (heard.begun, heard.ended, heard.aborted),
        (1, 0, 1),
        "the Cancel aborts its stream"
    );
}

/// A close frees no route with its step out (ADR-0229 D5, I25): a client
/// reset while its step is out, its owner frozen so the result cannot have
/// landed, keeps the route until the result is read; the result reaches the
/// closed connection's entry, no stray, and its Cancel frees the owner's slot.
#[test]
fn a_close_with_its_step_out_keeps_the_route_until_the_result() {
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    let (key, _) = stored(&mut rig);
    rig.hold_sends(0, REMOTE, true);
    rig.send(0, REMOTE, &frame(&[b"JSON.GET", &key]));
    rig.rounds(256);
    rig.freeze(1, true);
    rig.hold_sends(0, REMOTE, false);
    rig.rounds(16);
    let out = rig.cells[0].plane.shared.fabric.borrow().steps_out(CellId(1));
    assert_eq!(out, 1, "engagement: a step out at the close");
    rig.reset(0, REMOTE);
    rig.rounds(16);
    rig.freeze(1, false);
    rig.rounds(256);
    let strays = rig.cells[0].plane.reply_stray_results();
    assert_eq!(strays, 0, "the closed connection's result reached its entry, no stray");
    let (in_use, opened, _) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!((in_use, opened), (0, 1), "the close's Cancel freed the owner's slot");
}

/// The connections of cell 0 with a stream whose next step waits for its turn.
fn waiting_steps(rig: &Rig) -> usize {
    let mut waiting = 0;
    let conns = &rig.cells[0].plane.shared.conns;
    conns.borrow_mut().for_each_mut(|conn| waiting += usize::from(conn.step_waits()));
    waiting
}

/// A close while its stream's Next waits for a turn stages the Cancel in the
/// Next's place (ADR-0249 D3, I33): with the owner frozen, one client's step
/// holds the pair's one progress credit and a second client's waits beside
/// it; the second resets. Thawed, the turn stages its Cancel, so the owner
/// serves that stream no chunk past its first, ends it by the Cancel, and
/// frees its slot. A step chosen before its turn stages a Next, and the
/// owner serves one more chunk that the closed connection drops.
#[test]
fn a_close_at_a_waiting_step_stages_its_cancel() {
    const WAITER: RawFd = 102;
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(0, WAITER);
    rig.accept(1, LOCAL);
    let (key, local) = stored(&mut rig);
    for fd in [REMOTE, WAITER] {
        rig.hold_sends(0, fd, true);
        rig.send(0, fd, &frame(&[b"JSON.GET", &key]));
        rig.rounds(64);
    }
    // Each stream served its first chunk, which waits in its client's `out`.
    let first = rig.cells[1].plane.shared.observer.get().chunks.len() / 2;
    rig.freeze(1, true);
    for fd in [REMOTE, WAITER] {
        rig.hold_sends(0, fd, false);
        rig.rounds(16);
    }
    let steps = rig.cells[0].plane.shared.fabric.borrow().steps_out(CellId(1));
    assert_eq!((steps, waiting_steps(&rig)), (1, 1), "engagement: one step out, one waiting");
    rig.reset(0, WAITER);
    rig.rounds(16);
    rig.freeze(1, false);
    let remote = read_reply(&mut rig, 0, REMOTE, 0, local.len());
    assert!(remote == local, "the first client reads the local reply, byte for byte");
    rig.rounds(64);
    let (in_use, opened, _) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!((in_use, opened), (0, 2), "the Cancel freed the closed client's slot");
    let heard = rig.cells[1].plane.shared.observer.get();
    assert_eq!((heard.ended, heard.aborted), (1, 1), "one stream ended, one cancelled");
    assert_eq!(
        heard.chunks.len(),
        local.len() + first,
        "the waiting turn staged the Cancel: its stream served its first chunk alone",
    );
}

/// A result whose key names no route moves nothing (ADR-0229 D4, I25): the
/// owner sends a stray under a spent token, with the stream and sequence of
/// the step out and other bytes, ahead of that step's own result in the
/// same ring, so it is read beside the step's route. It is counted and
/// reaches no connection: the client reads the local reply, byte for byte.
#[test]
fn a_stray_beside_a_step_out_reaches_no_connection() {
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    let (key, local) = stored(&mut rig);
    rig.hold_sends(0, REMOTE, true);
    rig.send(0, REMOTE, &frame(&[b"JSON.GET", &key]));
    rig.rounds(256);
    rig.cells[1].plane.reply_stray_result_for_sim();
    rig.hold_sends(0, REMOTE, false);
    let remote = read_settled(&mut rig, 0, REMOTE, local.len());
    let strays = rig.cells[0].plane.reply_stray_results();
    assert_eq!(strays, 1, "engagement: one stray read beside a step out");
    assert!(remote == local, "the stray reached no connection: the reply is the local reply");
    let (in_use, opened, _) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!((in_use, opened), (0, 1), "the stream ended at its last chunk");
}

/// The lap (ADR-0249 D3): one connection of 32 streams beside 31 of one, all opened by one pass of
/// their owner and each read as fast as it arrives, over one progress credit and over 16. From the
/// moment a connection's step is wanted until it is staged no other connection steps twice: none
/// waits longer than a turn of each. Every reply comes whole, in order.
#[test]
fn a_connection_of_many_streams_takes_one_turn_a_lap() {
    const WIDE: RawFd = 150;
    let singles = 200..231;
    for credits in [1, 16] {
        let mut rig = Rig::with_progress_credits(2, credits);
        rig.accept(1, LOCAL);
        rig.accept(0, WIDE);
        let (key, local) = stored(&mut rig);
        for fd in singles.clone() {
            rig.accept(0, fd);
        }
        // The owner stops while they ask, so it opens every stream at once: only then does one
        // connection owe many steps, since a reply past its first chunk waits for its turn.
        rig.freeze(1, true);
        for fd in singles.clone().chain([WIDE]) {
            rig.hold_sends(0, fd, true);
            let streams = if fd == WIDE { 32 } else { 1 };
            rig.send(0, fd, &frame(&[b"JSON.GET", &key]).repeat(streams));
        }
        rig.rounds(8);
        rig.freeze(1, false);
        rig.rounds(256);
        assert_eq!(rig.cells[1].plane.reply_streams_for_sim().0, 63, "engagement: every stream");
        for fd in singles.clone().chain([WIDE]) {
            rig.hold_sends(0, fd, false);
        }
        for fd in singles.clone() {
            assert!(read_reply(&mut rig, 0, fd, 0, local.len()) == local, "{credits} credits");
        }
        let wide = read_reply(&mut rig, 0, WIDE, 0, 32 * local.len());
        assert!(wide == local.repeat(32), "stream-order: {credits} credits");
        let log = rig.cells[0].plane.shared.fabric.borrow_mut().take_step_log();
        let laps = most_steps_past_a_waiting_one(&log);
        assert_eq!(laps, 1, "one-step-a-turn: a connection stepped past one that waited");
    }
}

/// The most steps one connection staged while another's waited for its turn.
fn most_steps_past_a_waiting_one(log: &[StepEvent]) -> usize {
    let (mut most, mut staged) = (0, 0);
    // For each connection that waits, the steps each other took since it asked.
    let mut waiting: std::collections::BTreeMap<u32, std::collections::BTreeMap<u32, usize>> =
        std::collections::BTreeMap::new();
    for event in log {
        match *event {
            StepEvent::Wanted { slot, .. } => {
                waiting.entry(slot).or_default();
            }
            StepEvent::Staged { slot, .. } => {
                staged += 1;
                // It takes its turn; if it owes another it waits again from here.
                if let Some(passed) = waiting.get_mut(&slot) {
                    passed.clear();
                }
                for (_, passed) in waiting.iter_mut().filter(|(other, _)| **other != slot) {
                    let steps = passed.entry(slot).or_default();
                    *steps += 1;
                    most = most.max(*steps);
                }
            }
            StepEvent::Done { slot, .. } => {
                waiting.remove(&slot);
            }
        }
    }
    assert!(staged > 63, "engagement: {staged} steps");
    most
}

/// A `DEL` under a held remote read keeps the body the read holds (ADR-0229
/// D9): for a document over the inline bound the hold names the document
/// arena's blob, not the record that points at it, so the `DEL` retires the
/// blob Held and a same-sized document set next takes other bytes. The
/// client reads the document it asked for, byte for byte, and the stream
/// ends at its last chunk. A hold on the record alone lets the `DEL` free
/// the blob inline: the next document takes its bytes, and the stream sends
/// that document's text or ends lost.
#[test]
fn a_delete_under_a_held_remote_read_keeps_the_body_it_reads() {
    let mut rig = Rig::new(2);
    rig.accept(0, REMOTE);
    rig.accept(1, LOCAL);
    let (key, local) = stored(&mut rig);
    rig.hold_sends(0, REMOTE, true);
    rig.send(0, REMOTE, &frame(&[b"JSON.GET", &key]));
    rig.rounds(256);
    let (in_use, _, _) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!(in_use, 1, "engagement: the read's stream is open past its first chunk");
    let before = rig.written(1, LOCAL).len();
    rig.send(1, LOCAL, &frame(&[b"DEL", &key]));
    assert_eq!(read_reply(&mut rig, 1, LOCAL, before, 4), b":1\r\n");
    let mut owner = rig.cells[1].plane.shared.store.borrow_mut();
    let charged = owner.db_mut(0).cell_mut().holds().retained_charge_bytes();
    drop(owner);
    assert!(charged > 0, "engagement: the DEL retired the read's version Held");
    // The same length in other bytes: its blob takes a freed blob's place.
    let other = rig.key_on(1, "other");
    let before = rig.written(1, LOCAL).len();
    let next = document().to_ascii_uppercase();
    send_pieces(&mut rig, 1, LOCAL, &frame(&[b"JSON.SET", &other, b"$", &next]));
    assert_eq!(read_reply(&mut rig, 1, LOCAL, before, 5), b"+OK\r\n");
    rig.hold_sends(0, REMOTE, false);
    let remote = read_settled(&mut rig, 0, REMOTE, local.len());
    let heard = rig.cells[1].plane.shared.observer.get();
    assert_eq!((heard.begun, heard.ended, heard.aborted), (1, 1, 0), "the stream ran to its end");
    drop(heard);
    assert!(remote == local, "the client reads the document it asked for, byte for byte");
}

/// An open at a full producer cell ends no stream whose client reads (ADR-0249 D9): a client that
/// takes one 4 KiB send a second needs over 16 s for the chunk in its `out`, so its stream is asked
/// for nothing for 10 s; the other S - 1 streams are fresher and hold every slot. An open is
/// refused.
#[test]
fn an_open_at_a_full_cell_closes_no_client_that_reads() {
    const OPENER: RawFd = 9_000;
    let streams = crate::limits::REPLY_STREAMS_PER_CELL_MAX as RawFd;
    let second = |rig: &mut Rig| {
        rig.clock.advance(inf_foundation::time::Nanos::from_secs(1));
        rig.hold_sends(0, REMOTE, false);
        rig.rounds(1);
        rig.hold_sends(0, REMOTE, true);
        rig.rounds(3);
    };
    let mut rig = Rig::with_binary_pool(2);
    rig.accept(0, REMOTE);
    rig.accept(0, OPENER);
    rig.accept(1, LOCAL);
    let (key, local) = stored(&mut rig);
    let get = frame(&[b"JSON.GET", &key]);
    rig.hold_sends(0, REMOTE, true);
    rig.send(0, REMOTE, &get);
    rig.rounds(16);
    for _ in 0..4 {
        second(&mut rig);
    }
    for fd in 1_000..1_000 + streams - 1 {
        rig.accept(0, fd);
        rig.hold_sends(0, fd, true);
        rig.send(0, fd, &get);
    }
    rig.rounds(4 * streams as usize); // one progress credit a pair in the rig's mesh
    assert_eq!(rig.cells[1].plane.reply_streams_for_sim().0, streams as u32, "engagement: S");
    for _ in 0..8 {
        let before = rig.written(0, REMOTE).len();
        second(&mut rig);
        assert!(rig.written(0, REMOTE).len() > before, "engagement: the client reads");
    }
    let taken = rig.written(0, REMOTE).len();
    assert!(taken < inf_fabric::limits::REPLY_CHUNK_BYTES_MAX, "engagement: one chunk, unpulled");
    rig.send(0, OPENER, &get);
    rig.rounds(16);
    rig.hold_sends(0, REMOTE, false);
    // Its next step takes its turn behind the others' Keeps, one a round at the rig's one credit.
    rig.rounds(2 * streams as usize);
    assert!(!rig.closed(0).contains(&REMOTE), "a client that reads was closed");
    assert!(rig.written(0, REMOTE) == local, "its reply is whole");
    let refused = inf_wire::Refusal::CapacityBusy(inf_wire::Domain::Reply).render();
    assert_eq!(rig.written(0, OPENER), format!("-{refused}\r\n").into_bytes());
}

#[cfg(test)]
#[path = "stream_keep_tests.rs"]
mod stream_keep_tests;
