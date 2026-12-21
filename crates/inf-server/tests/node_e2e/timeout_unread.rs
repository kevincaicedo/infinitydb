//! `timeout` and a client that does not read a large reply streamed from
//! another cell (ADR-0229 D10): once the sockets are full the head of its
//! pipeline waits on the client's read alone, so the server closes it, as it
//! closes one whose reply is its own cell's and as Redis closes both. A
//! client that reads slowly is kept to the reply's end.
//!
//! The verdict is an order of closes, no elapsed time: a client admitted on
//! the same cell after the stuck one asked, and silent since, is closed by a
//! sweep that judges the stuck one's older clock too.

use super::*;

const CELLS: u16 = 4;

/// The reply's text: past the 4.2 MB that loopback's socket buffers take
/// from a server whose client reads nothing.
const TEXT_BYTES: usize = 12 << 20;

/// The reply: the text in its quotes, in a bulk frame.
const REPLY_BYTES: usize = "$12582914\r\n".len() + TEXT_BYTES + 2 + "\r\n".len();

/// What the slow reader takes at once, and its pause before it: the reply
/// lasts at least 2.8 s, longer than `timeout`, and one pause a thirtieth of
/// it.
const SIP_BYTES: usize = 256 << 10;
// nextest-clock: a reader's pause, no bound: the pauses together outlast `timeout`
const SIP_PAUSE: Duration = Duration::from_millis(60);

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

/// The control's reads: the whole reply in sips over longer than `timeout`,
/// then a `PING` its connection answers.
fn sipped(mut conn: TcpStream) {
    let mut sip = vec![0u8; SIP_BYTES];
    let mut left = REPLY_BYTES;
    while left > 0 {
        #[allow(clippy::disallowed_methods)] // test harness thread, not cell code
        std::thread::sleep(SIP_PAUSE);
        let take = left.min(SIP_BYTES);
        conn.read_exact(&mut sip[..take]).expect("a client that reads was closed");
        left -= take;
    }
    conn.write_all(&cmd(&[b"PING"])).expect("write");
    read_exactly(&mut conn, b"+PONG\r\n");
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

/// Four cells under `timeout 2`, a client of cell 0 that reads nothing of a
/// 12 MiB document of cell 1, one that reads nothing of a document of its
/// own cell, and one that reads a document of cell 2 slowly. Two silent
/// clients admitted one after the other on cell 0 are closed; by then both
/// stuck clients are, the owner's stream slot is free, and the slow reader
/// has its whole reply. Engagement: the owner's stream was open, and each
/// stuck client reads less than its reply before the close, else `VACUOUS`:
/// the sockets took the reply whole.
#[test]
fn timeout_closes_a_client_that_does_not_read_a_reply_of_another_cell() {
    let node = Node::start(CELLS);
    let (on_owner, on_own, on_third) = (stored(&node, 1), stored(&node, 0), stored(&node, 2));
    let mut admin = node.connect();
    admin.write_all(&cmd(&[b"CONFIG", b"SET", b"timeout", b"2"])).expect("write");
    read_exactly(&mut admin, b"+OK\r\n");
    let mut remote = asked(&node, &on_owner);
    let mut local = asked(&node, &on_own);
    let slow = asked(&node, &on_third);
    let reader = std::thread::spawn(move || sipped(slow));
    {
        let deadline = hang::Deadline::hang("the owner's stream");
        while streams_in_use(&node, 1) == 0 {
            deadline.check(|| "the owner never opened a stream".to_owned());
        }
    }
    for _ in 0..2 {
        assert_closed(&mut conn_on_cell(&node, 0), "a silent client admitted after the stuck ones");
    }
    let kept = streams_in_use(&node, 1);
    reader.join().expect("the client that reads slowly");
    assert_unread(&mut local, "its own cell's");
    assert_eq!(
        kept, 0,
        "unread-kept: two clients admitted after the one that does not read another cell's reply \
         are closed, and that one is still open"
    );
    assert_unread(&mut remote, "another cell's");
    node.stop();
}
