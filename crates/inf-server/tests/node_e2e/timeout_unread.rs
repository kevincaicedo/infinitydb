//! `timeout` and a client that does not read a large reply streamed from
//! another cell (ADR-0229 D10): once the sockets are full the head of its
//! pipeline waits on the client's read alone, so the server closes it, as it
//! closes one whose reply is its own cell's and as Redis closes both.
//!
//! The verdict is an order of closes, no elapsed time: a client admitted on
//! the same cell after the stuck one asked, and silent since, is closed by a
//! sweep that judges the stuck one's older clock too. A client that reads
//! slowly keeps its gaps under `timeout`, a pace no wall clock may judge
//! (ADR-0240 A1.2): the simulator's `m0-admission` holds it.

use super::*;

const CELLS: u16 = 4;

/// The reply's text: past the 4.2 MB that loopback's socket buffers take
/// from a server whose client reads nothing.
const TEXT_BYTES: usize = 12 << 20;

/// The reply: the text in its quotes, in a bulk frame.
const REPLY_BYTES: usize = "$12582914\r\n".len() + TEXT_BYTES + 2 + "\r\n".len();

/// The silent clients whose closes the stuck one is judged by: two on a quiet
/// box, the rest for one whose sockets fill slowly, since each send taken
/// restarts the stuck client's clock. Red once so many were closed.
const SILENT_MIN: usize = 2;
const SILENT_MAX: usize = 8;

/// `reply_streams_in_use` of `cell`: the reply streams it produces now.
fn streams_in_use(node: &Node, cell: u16) -> u64 {
    info_field(&info_text(&mut conn_on_cell(node, cell), b"tripwires"), "reply_streams_in_use")
}

/// A document of [`TEXT_BYTES`] stored on `owner`, its key returned.
fn stored(node: &Node, owner: u16) -> Vec<u8> {
    let key = key_for_cell_prefixed(CELLS, owner, "unread");
    let doc = format!("\"{}\"", "x".repeat(TEXT_BYTES));
    let mut setter = node.connect();
    setter.write_all(&cmd(&[b"JSON.SET", &key, b"$", doc.as_bytes()])).expect("write");
    read_exactly(&mut setter, b"+OK\r\n");
    key
}

/// A client of cell 0 that asked for `key` and has read nothing.
fn asked(node: &Node, key: &[u8]) -> TcpStream {
    let mut conn = conn_on_cell(node, 0);
    conn.write_all(&cmd(&[b"JSON.GET", key])).expect("write");
    conn
}

/// A stuck client reads what was sent before its close, less than its reply:
/// the close found bytes no socket took.
fn assert_unread(conn: &mut TcpStream, whose: &str) {
    let mut delivered = 0;
    drain_to_close(conn, &format!("a client that did not read {whose} reply"), |bytes| {
        delivered += bytes.len();
    });
    assert!(
        delivered < REPLY_BYTES,
        "VACUOUS unread-fits: the sockets took {whose} reply of {REPLY_BYTES} B whole"
    );
}

/// Four cells, a client of cell 0 that reads nothing of a 12 MiB document of
/// cell 1, and one that reads nothing of a document of its own cell; then
/// `timeout 2`. Silent clients admitted one after the other on cell 0 are
/// closed; by then both stuck clients are, and the owner's stream slot is free.
/// Engagement: the owner's stream was open, which nothing ends before `timeout`
/// is set, and each stuck client reads less than its reply before the close,
/// else `VACUOUS`: the sockets took the reply whole.
#[test]
fn timeout_closes_a_client_that_does_not_read_a_reply_of_another_cell() {
    let node = Node::start(CELLS);
    let (on_owner, on_own) = (stored(&node, 1), stored(&node, 0));
    let mut remote = asked(&node, &on_owner);
    let mut local = asked(&node, &on_own);
    {
        let deadline = hang::Deadline::hang("the owner's stream");
        while streams_in_use(&node, 1) == 0 {
            deadline.check(|| "the owner never opened a stream".to_owned());
        }
    }
    let mut admin = node.connect();
    admin.write_all(&cmd(&[b"CONFIG", b"SET", b"timeout", b"2"])).expect("write");
    read_exactly(&mut admin, b"+OK\r\n");
    let mut silent = 0;
    while silent < SILENT_MIN || (silent < SILENT_MAX && streams_in_use(&node, 1) != 0) {
        assert_closed(&mut conn_on_cell(&node, 0), "a silent client admitted after the stuck ones");
        silent += 1;
    }
    assert_eq!(
        streams_in_use(&node, 1),
        0,
        "unread-kept: {silent} clients admitted after the one that does not read another cell's \
         reply are closed, and that one is still open"
    );
    assert_unread(&mut local, "its own cell's");
    assert_unread(&mut remote, "another cell's");
    node.stop();
}
