//! What a `JSON.GET` leaves of itself at its key's owner, wherever its client is: a read that is
//! served is one hit of `INFO stats` and one mark of the key's access, a miss is one miss, and a
//! read refused for want of room is neither. A read answered by another cell, whole or as a
//! stream, leaves what one on the key's own cell leaves.
//!
//! The marks are read by `OBJECT FREQ`, which counts by chance from a seeded stream: the same
//! number of marks from the same boot reads the same frequency, so each leg is held to a twin
//! node's, and the twin's to one marked twice as often.

use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;

use super::wire_rig::{Rig, frame};
use super::*;

/// A client of the owner's cell, which writes the keys and reads the counts there.
const OWNER: RawFd = 100;

/// The first client whose reads are counted, one a pipeline.
const READER: RawFd = 200;

/// The key's owner on a node of four cells; a node of one is its own.
const OWNER_CELL: u16 = 2;

/// The reads of one leg: enough that a frequency counted by chance tells them from twice as many.
const READS: usize = 400;

/// The pipeline a leg is sent in: a connection's receivers.
const PIPELINE: usize = 32;

/// Looks at a client's answers before the test calls it stalled, some rounds apart.
const LOOKS_MAX: usize = 1_024;

/// Where the reading client is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Client {
    /// The one cell of its node.
    Alone,
    /// The key's owner, one cell of four.
    Local,
    /// Another cell of the four.
    Remote,
}

/// A node, the key's owner on it and the cell of the reading client.
struct Node {
    rig: Rig,
    owner: u16,
    reader: usize,
}

/// What the reads of a leg left at the owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Left {
    hits: u64,
    misses: u64,
    frequency: i64,
}

impl Node {
    fn new(client: Client) -> Node {
        let (cells, owner, reader) = match client {
            Client::Alone => (1, 0, 0),
            Client::Local => (4, OWNER_CELL, usize::from(OWNER_CELL)),
            Client::Remote => (4, OWNER_CELL, 0),
        };
        let mut node = Node { rig: Rig::new(cells), owner, reader };
        node.rig.accept(usize::from(owner), OWNER);
        let policy = [&b"CONFIG"[..], b"SET", b"maxmemory-policy", b"allkeys-lfu"];
        assert_eq!(node.ask(&policy), b"+OK\r\n");
        node
    }

    fn key(&self) -> Vec<u8> {
        self.rig.key_on(self.owner, "read")
    }

    /// One command of the owner's client, and its whole answer.
    fn ask(&mut self, argv: &[&[u8]]) -> Vec<u8> {
        let owner = usize::from(self.owner);
        let before = self.rig.written(owner, OWNER).len();
        for piece in frame(argv).chunks(4_096) {
            self.rig.send(owner, OWNER, piece);
            self.rig.rounds(1);
        }
        self.rig.rounds(8);
        self.rig.written(owner, OWNER).split_off(before)
    }

    /// `count` times `argv` from clients on the reader's cell, each answered `reply`.
    fn read(&mut self, argv: &[&[u8]], count: usize, reply: &[u8]) {
        for (fd, first) in (READER..).zip((0..count).step_by(PIPELINE)) {
            let want = reply.repeat(PIPELINE.min(count - first));
            self.rig.accept(self.reader, fd);
            self.rig.send(self.reader, fd, &frame(argv).repeat(want.len() / reply.len()));
            let mut looks = 0;
            while self.rig.written(self.reader, fd).len() < want.len() {
                assert!(looks < LOOKS_MAX, "a reading client is unanswered");
                self.rig.rounds(16);
                looks += 1;
            }
            let answered = self.rig.written(self.reader, fd);
            let shown = String::from_utf8_lossy(&answered[..answered.len().min(96)]);
            assert!(answered == want, "another reply: {shown:?}");
        }
    }

    /// The counts of the owner's cell since `CONFIG RESETSTAT`, and the key's frequency.
    fn left(&mut self, key: &[u8]) -> Left {
        let info = String::from_utf8(self.ask(&[b"INFO", b"stats"])).expect("INFO text");
        let field = |name: &str| {
            let line = info.lines().find_map(|line| line.strip_prefix(name));
            line.expect("the counter").parse::<u64>().expect("a count")
        };
        let (hits, misses) = (field("keyspace_hits:"), field("keyspace_misses:"));
        let frequency = match &self.ask(&[b"OBJECT", b"FREQ", key])[..] {
            b"$-1\r\n" => -1,
            [b':', digits @ .., b'\r', b'\n'] => {
                String::from_utf8_lossy(digits).parse().expect("a frequency")
            }
            other => panic!("OBJECT FREQ: {:?}", String::from_utf8_lossy(other)),
        };
        Left { hits, misses, frequency }
    }
}

/// A document of `length` bytes of compact text.
fn document(length: usize) -> Vec<u8> {
    let around = br#"{"pad":""}"#.len();
    format!(r#"{{"pad":"{}"}}"#, "p".repeat(length - around)).into_bytes()
}

fn bulk(text: &[u8]) -> Vec<u8> {
    [format!("${}\r\n", text.len()).as_bytes(), text, b"\r\n"].concat()
}

/// The longest text whose bulk frame is one chunk: `$65526\r\n`, the text, `\r\n`.
const INLINE_TEXT_BYTES: usize = REPLY_CHUNK_BYTES_MAX - 10;

/// One leg's reads: what the key holds, what is asked of it, and what each read is.
struct Row {
    name: &'static str,
    stored: Stored,
    path: Option<&'static [u8]>,
    /// Hits and misses a read, a type error a hit as Redis counts it.
    counts: (u64, u64),
    /// Whether the read crosses the fabric as a stream.
    streams: bool,
}

enum Stored {
    Document(usize),
    Text,
    Nothing,
}

const ROWS: [Row; 8] = [
    Row {
        name: "a small document",
        stored: Stored::Document(64),
        path: None,
        counts: (1, 0),
        streams: false,
    },
    Row {
        name: "a small document by the root's path",
        stored: Stored::Document(64),
        path: Some(b"."),
        counts: (1, 0),
        streams: false,
    },
    Row {
        name: "a document of one chunk",
        stored: Stored::Document(INLINE_TEXT_BYTES),
        path: None,
        counts: (1, 0),
        streams: false,
    },
    Row {
        name: "a document of one byte more",
        stored: Stored::Document(INLINE_TEXT_BYTES + 1),
        path: None,
        counts: (1, 0),
        streams: true,
    },
    Row {
        name: "a path below the root",
        stored: Stored::Document(64),
        path: Some(b".pad"),
        counts: (1, 0),
        streams: false,
    },
    Row {
        name: "a path that matches nothing",
        stored: Stored::Document(64),
        path: Some(b".none"),
        counts: (1, 0),
        streams: false,
    },
    Row { name: "a string", stored: Stored::Text, path: None, counts: (1, 0), streams: false },
    Row {
        name: "a missing key",
        stored: Stored::Nothing,
        path: None,
        counts: (0, 1),
        streams: false,
    },
];

/// Stores the row's value under `key`, and each read's reply.
fn stored(node: &mut Node, key: &[u8], row: &Row) -> Vec<u8> {
    let doc = match row.stored {
        Stored::Document(length) => document(length),
        Stored::Text => {
            assert_eq!(node.ask(&[b"SET", key, b"text"]), b"+OK\r\n");
            return b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                .to_vec();
        }
        Stored::Nothing => return b"$-1\r\n".to_vec(),
    };
    assert_eq!(node.ask(&[b"JSON.SET", key, b"$", &doc]), b"+OK\r\n");
    match row.path {
        Some(b".none") => b"-ERR Path '.none' does not exist\r\n".to_vec(),
        Some(b".pad") => bulk(&doc[br#"{"pad":"#.len()..doc.len() - 1]),
        _ => bulk(&doc),
    }
}

/// `reads` of the row from `client`, and what they left at the owner.
fn leg(client: Client, row: &Row, reads: usize) -> Left {
    let mut node = Node::new(client);
    let key = node.key();
    let reply = stored(&mut node, &key, row);
    assert_eq!(node.ask(&[b"CONFIG", b"RESETSTAT"]), b"+OK\r\n");
    let mut argv: Vec<&[u8]> = vec![b"JSON.GET", &key];
    argv.extend(row.path);
    node.read(&argv, reads, &reply);
    let opened = node.rig.cells[usize::from(node.owner)].plane.reply_streams_for_sim().1;
    let streamed = if row.streams && client == Client::Remote { reads as u64 } else { 0 };
    assert_eq!(opened, streamed, "engagement: {}, {client:?}: the streams opened", row.name);
    node.left(&key)
}

/// A read is counted and marked once, whatever answers it: every row from the key's own cell, from
/// another cell, and on a node of one.
#[test]
fn a_document_read_is_counted_and_marked_once_wherever_its_client_is() {
    let mut failures = Vec::new();
    for row in &ROWS {
        let legs = [Client::Alone, Client::Local, Client::Remote]
            .map(|client| (client, leg(client, row, READS)));
        let counts = (row.counts.0 * READS as u64, row.counts.1 * READS as u64);
        let marked = legs[0].1.frequency;
        for (client, left) in legs {
            if (left.hits, left.misses) != counts || left.frequency != marked {
                failures.push(format!(
                    "{}, {client:?}: {left:?}, expected {counts:?} and frequency {marked}",
                    row.name
                ));
            }
        }
    }
    // The control: the frequency tells one mark a read from two.
    let [once, twice] = [READS, 2 * READS].map(|reads| leg(Client::Alone, &ROWS[0], reads));
    assert!(once.frequency < twice.frequency, "{once:?} and {twice:?}");
    assert!(failures.is_empty(), "miscounted reads:\n{}", failures.join("\n"));
}

/// The row whose reads from another cell are streams.
fn streamed() -> &'static Row {
    ROWS.iter().find(|row| row.streams).expect("a streamed row")
}

/// S, a cell's producer slots.
const S: usize = crate::limits::REPLY_STREAMS_PER_CELL_MAX as usize;

/// `count` streams of `key` opened by clients of the reader's cell, none of which reads a byte.
fn unread_streams(node: &mut Node, key: &[u8], first: RawFd, count: usize) -> Vec<RawFd> {
    let owner = usize::from(node.owner);
    let before = node.rig.cells[owner].plane.reply_streams_for_sim().1;
    let mut clients = Vec::new();
    for (fd, at) in (first..).zip((0..count).step_by(PIPELINE)) {
        node.rig.accept(node.reader, fd);
        node.rig.hold_sends(node.reader, fd, true);
        let asked = PIPELINE.min(count - at);
        node.rig.send(node.reader, fd, &frame(&[b"JSON.GET", key]).repeat(asked));
        node.rig.rounds(8);
        clients.push(fd);
    }
    node.rig.rounds(64);
    let opened = node.rig.cells[owner].plane.reply_streams_for_sim().1 - before;
    assert_eq!(opened, count as u64, "engagement: each stream asked for is open");
    clients
}

/// A read refused for want of a stream slot is no hit, no miss and no mark: its key's frequency is
/// the one it has with no read at all, and the owner's hits are the slots' holders'.
#[test]
fn a_read_refused_at_a_full_cell_is_neither_counted_nor_marked() {
    let refused = inf_wire::Refusal::CapacityBusy(inf_wire::Domain::Reply).render();
    let [none, many] = [0, READS].map(|reads| {
        let mut node = Node::new(Client::Remote);
        let (key, other) = (node.key(), node.rig.key_on(OWNER_CELL, "other"));
        stored(&mut node, &key, streamed());
        stored(&mut node, &other, streamed());
        assert_eq!(node.ask(&[b"CONFIG", b"RESETSTAT"]), b"+OK\r\n");
        unread_streams(&mut node, &other, 1_000, S);
        node.read(&[b"JSON.GET", &key], reads, format!("-{refused}\r\n").as_bytes());
        node.left(&key)
    });
    assert_eq!(many, none, "{READS} refused reads left a trace");
    assert_eq!((none.hits, none.misses), (S as u64, 0), "each slot's holder is a read served");
}

/// A stream is one read however little of it its client takes: clients gone with their streams
/// open leave what as many reads on the key's own cell leave.
#[test]
fn a_stream_its_client_leaves_was_counted_once() {
    let whole = leg(Client::Alone, streamed(), READS);
    let mut node = Node::new(Client::Remote);
    let key = node.key();
    stored(&mut node, &key, streamed());
    assert_eq!(node.ask(&[b"CONFIG", b"RESETSTAT"]), b"+OK\r\n");
    for fd in unread_streams(&mut node, &key, READER, READS) {
        node.rig.hold_sends(node.reader, fd, false);
        node.rig.reset(node.reader, fd);
    }
    let owner = usize::from(node.owner);
    let mut looks = 0;
    while node.rig.cells[owner].plane.reply_streams_for_sim().0 > 0 {
        assert!(looks < LOOKS_MAX, "stream-leaked: a stream outlives its client");
        node.rig.rounds(16);
        looks += 1;
    }
    assert_eq!(node.left(&key), whole);
}
