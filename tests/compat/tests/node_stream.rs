//! A remote `JSON.GET` streams from its owner to a client that pauses reading, at the shipped
//! topology (ADR-0229 D2 to D5, D8): a two-cell `infinityd`, the document on the cell the
//! connection is not on. The client reads nothing while a second client on its cell polls `INFO
//! tripwires` and a third polls the owner's: at every poll the owner holds the stream open and the
//! reader's cell counts its receiver over the state it had before the `JSON.GET`, within a few
//! chunks, not the reply, past what the loopback socket buffers take. Then the client reads the
//! reply, byte for byte the document's own compact text as a bulk string, which the test built and
//! the server never shaped.

use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

use compat::harness::{infinityd, read_frames};
use inf_foundation::CellId;
use inf_store::SlotRouter;

/// Items of the document: about 13 MB of compact text, under `proto-max-bulk-len`'s 16 MiB and
/// past what the loopback socket buffers take (about 10 MiB), so the node holds the rest.
const ITEMS: usize = 280_000;

/// The node's connection state while the reader pauses, every connection of the node: a
/// streamed reply holds one chunk in `out` and one in its receiver (64 KiB each), so 512 KiB is
/// eight chunks' room, under what the socket buffers leave of the reply.
const PAUSED_STATE_BYTES_MAX: u64 = 512 << 10;

/// A stream's receiver, reserved to one chunk at its open (`REPLY_CHUNK_BYTES_MAX`): the least
/// the reader's cell adds to its connection state while the stream is open.
const RECEIVER_BYTES: u64 = 64 << 10;

/// `INFO` polls while the reader pauses; their spacing bounds a hang, never the verdict.
const POLLS: usize = 30;

/// Polls before the gauges settle or the stream opens: a hang bound.
const SETTLE_POLLS: usize = 50;

/// Polls in a row that read one value of a settled gauge: 400 ms, the two laps of 200 that a
/// cell of few connections may be behind them.
const SETTLED_POLLS: usize = 4;

#[test]
fn a_remote_json_get_to_a_paused_reader_holds_a_few_chunks_and_reads_whole() {
    let Some((_guard, mut reader)) = infinityd(2, Path::new(env!("CARGO_TARGET_TMPDIR"))) else {
        eprintln!("SKIPPED: INFINITYD_BIN unset — the streamed-reply binary lane not run");
        return;
    };
    let near = connection_cell(&mut reader);
    let owner = 1 - near;
    let key = key(2, owner, "stream");
    let doc = document();
    assert_eq!(call(&mut reader, &[b"JSON.SET", &key, b"$", &doc]), b"+OK\r\n");
    let addr = reader.peer_addr().expect("the node's address");
    // Each gauge is its cell's: the watcher reads the reader's cell, the owner's watcher the key's.
    let mut watcher = client_on(addr, near);
    let mut owner_watcher = client_on(addr, owner);
    let in_use = |node: &mut TcpStream| tripwire(node, "reply_streams_in_use");
    assert_eq!(in_use(&mut owner_watcher), 0, "no stream is open before the JSON.GET");
    let baseline = settled(&mut watcher);
    write_command(&mut reader, &[b"JSON.GET", &key]);
    let opened = (0..SETTLE_POLLS).any(|_| {
        pause();
        in_use(&mut owner_watcher) == 1
    });
    assert!(opened, "the owner opened one stream");
    // The gauge is its cell's last lap of its connections, so it follows the open by some polls.
    let counted = (0..SETTLE_POLLS).any(|_| {
        pause();
        tripwire(&mut watcher, "conn_state_bytes") >= baseline + RECEIVER_BYTES
    });
    assert!(counted, "the reader's receiver is counted once its stream is open");
    let mut paused_max = 0u64;
    for _ in 0..POLLS {
        pause();
        let state = tripwire(&mut watcher, "conn_state_bytes");
        assert!(
            state >= baseline + RECEIVER_BYTES,
            "the reader's receiver is counted while its stream is open: {state} B over {baseline} B"
        );
        assert_eq!(in_use(&mut owner_watcher), 1, "the stream is open while the reader pauses");
        paused_max = paused_max.max(state);
    }
    assert!(
        paused_max <= PAUSED_STATE_BYTES_MAX,
        "a paused reader's node holds {paused_max} B of connection state, past a few chunks"
    );
    assert_eq!(in_use(&mut owner_watcher), 1, "the stream is still open when the pause ends");
    let reply = read_frames(&mut reader, &mut Vec::new(), 1);
    let mut want = format!("${}\r\n", doc.len()).into_bytes();
    want.extend_from_slice(&doc);
    want.extend_from_slice(b"\r\n");
    assert_eq!(reply.len(), want.len(), "the reply's length is the document's bulk string");
    assert!(reply == want, "the streamed reply is the document's compact text, byte for byte");
}

/// The test's thread waits on another process's cadence (its MAINTAIN): no cell code.
fn pause() {
    #[allow(clippy::disallowed_methods, reason = "a test thread spacing its polls")]
    std::thread::sleep(Duration::from_millis(100));
}

/// The reader's cell's connection state once [`SETTLED_POLLS`] polls in a row read the same: the
/// clients the test dropped while it looked for its watchers have closed, and a lap has seen it.
fn settled(watcher: &mut TcpStream) -> u64 {
    let mut last = tripwire(watcher, "conn_state_bytes");
    let mut same = 0;
    for _ in 0..SETTLE_POLLS {
        pause();
        let now = tripwire(watcher, "conn_state_bytes");
        same = if now == last { same + 1 } else { 0 };
        if same == SETTLED_POLLS {
            return now;
        }
        last = now;
    }
    panic!("the connection state never settled: {last} B");
}

/// A client whose connection is on `cell`.
fn client_on(addr: SocketAddr, cell: u16) -> TcpStream {
    (0..64)
        .map(|_| TcpStream::connect(addr).expect("a client"))
        .find_map(|mut client| (connection_cell(&mut client) == cell).then_some(client))
        .expect("a client on the cell")
}

/// A compact JSON array whose text the server answers unchanged.
fn document() -> Vec<u8> {
    let items: Vec<String> =
        (0..ITEMS).map(|i| format!("{{\"id\":{i},\"name\":\"item-{i:08}-abcdefghij\"}}")).collect();
    format!("[{}]", items.join(",")).into_bytes()
}

/// The connection's cell's `field`, of `INFO tripwires`.
fn tripwire(node: &mut TcpStream, field: &str) -> u64 {
    let info = call(node, &[b"INFO", b"tripwires"]);
    let prefix = format!("{field}:");
    std::str::from_utf8(&info)
        .expect("INFO text")
        .lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("{field} in INFO tripwires"))
        .trim()
        .parse()
        .expect("a count")
}

fn connection_cell(node: &mut TcpStream) -> u16 {
    let info = call(node, &[b"INFO", b"server"]);
    std::str::from_utf8(&info)
        .expect("INFO text")
        .lines()
        .find_map(|line| line.strip_prefix("cell:"))
        .expect("connection cell")
        .trim()
        .parse()
        .expect("u16")
}

fn write_command(stream: &mut TcpStream, argv: &[&[u8]]) {
    let mut wire = format!("*{}\r\n", argv.len()).into_bytes();
    for arg in argv {
        wire.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        wire.extend_from_slice(arg);
        wire.extend_from_slice(b"\r\n");
    }
    stream.write_all(&wire).expect("write command");
}

fn call(stream: &mut TcpStream, argv: &[&[u8]]) -> Vec<u8> {
    write_command(stream, argv);
    read_frames(stream, &mut Vec::new(), 1)
}

fn key(cells: u16, owner: u16, prefix: &str) -> Vec<u8> {
    let router = SlotRouter::new_contiguous(cells);
    (0..10000)
        .map(|n| format!("{prefix}:{n}").into_bytes())
        .find(|k| router.cell_of(SlotRouter::slot_of(k)) == CellId(owner))
        .expect("owner has a key")
}
