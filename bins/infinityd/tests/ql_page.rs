#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and stamps, not cell code"
)]
//! `INF.QL` at the binary, two cells (the query half of E4's steel thread):
//! a client's statement answers `[cursor or null, [key, document, …]]`, the
//! cursor sent back unchanged drains the range, and each reply is compared
//! byte for byte with a literal this test builds from its own documents and
//! from `JSON.GET`'s reply, never from the page writer. The page holds the
//! server's default 100 items. A refill's pages run on one cell and on two
//! with documents of about 1 and 2 KiB, and the coordinator's held bytes are
//! read from its cell's tripwires. Every clock here ends a hang and decides
//! nothing (ADR-0200 D7).
#![cfg(target_os = "linux")]

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;

use node::{Node, NodeBinary};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

const CELLS: usize = 2;
const DOCS: usize = 250;
const PAGE_ITEMS: usize = 100;
const RANGE: &str = "SELECT * FROM docs WHERE price >= 0";
/// A leg reply's inline bound, `REPLY_CHUNK_BYTES_MAX`, the capacity a
/// statement's receiver is billed at most (ADR-0241 D2.4).
const CHUNK: u64 = 65_536;
/// A position's key and pk in these tests: an `f64` index key of 9 bytes
/// and a primary key of at most 16.
const POSITION_BYTES_MAX: u64 = 32;

fn unique() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

struct Server {
    child: Node,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How a test's node boots: on its own data directory, or memory-only with
/// `--conn-default-ns` naming a namespace, so a connection starts bound to it.
enum Boot<'a> {
    DataDir,
    DefaultNs(&'a str),
}

/// A connection's line while its configured default namespace does not exist.
const UNAVAILABLE: &[u8] =
    b"-ERR configured default namespace is unavailable; use SELECT or INF.NS USE\r\n";

fn start(tag: &str, cells: usize) -> Server {
    start_as(tag, cells, Boot::DataDir)
}

fn start_as(tag: &str, cells: usize, boot: Boot<'_>) -> Server {
    let dir: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-ql-page")
        .join(format!("{tag}-{}-{}", std::process::id(), unique()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("data dir");
    let stderr = dir.join("stderr");
    let command = NodeBinary::built().command().args([
        "--port",
        "0",
        "--cells",
        &cells.to_string(),
        "--device-probe",
        "off",
    ]);
    let command = match boot {
        Boot::DataDir => command.arg("--data-dir").arg(&dir),
        Boot::DefaultNs(name) => command.args(["--conn-default-ns", name]),
    };
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")))
        .spawn()
        .expect("spawn infinityd");
    let deadline = hang::Deadline::hang("the node's boot");
    loop {
        let text = std::fs::read_to_string(&stderr).unwrap_or_default();
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("infinityd exited {status} before serving: {text}");
        }
        let port = text
            .lines()
            .find_map(|line| line.strip_prefix("infinityd: listening on "))
            .and_then(|port| port.trim().parse().ok());
        // Serving: `DBSIZE` answers its integer, or the guard's line on a
        // connection whose default namespace does not exist.
        let serving = |mut c: Conn| {
            let reply = c.call(&["DBSIZE"]);
            reply.starts_with(b":") || reply == UNAVAILABLE
        };
        if let Some(port) = port
            && Conn::open(port).is_some_and(serving)
        {
            return Server { child, port };
        }
        deadline.check(|| format!("infinityd never came up: {text}"));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A connection that reads each reply's bytes whole, as they came.
struct Conn(BufReader<TcpStream>);

impl Conn {
    fn open(port: u16) -> Option<Conn> {
        let s = TcpStream::connect(("127.0.0.1", port)).ok()?;
        s.set_read_timeout(Some(hang::HANG)).ok()?;
        Some(Conn(BufReader::new(s)))
    }

    fn send(&mut self, parts: &[&[u8]]) {
        let mut wire = format!("*{}\r\n", parts.len()).into_bytes();
        for p in parts {
            wire.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
            wire.extend_from_slice(p);
            wire.extend_from_slice(b"\r\n");
        }
        self.0.get_mut().write_all(&wire).expect("write");
    }

    fn call(&mut self, parts: &[&str]) -> Vec<u8> {
        let parts: Vec<&[u8]> = parts.iter().map(|p| p.as_bytes()).collect();
        self.call_bytes(&parts)
    }

    fn call_bytes(&mut self, parts: &[&[u8]]) -> Vec<u8> {
        self.send(parts);
        let mut out = Vec::new();
        self.read(&mut out);
        out
    }

    /// One RESP value's bytes, appended to `out`.
    #[track_caller]
    fn read(&mut self, out: &mut Vec<u8>) {
        let mut line = Vec::new();
        hang::reply(None, || self.0.read_until(b'\n', &mut line));
        out.extend_from_slice(&line);
        let text = String::from_utf8_lossy(&line[1..line.len() - 2]).into_owned();
        match line[0] {
            b'+' | b'-' | b':' | b'_' | b'#' | b',' => {}
            b'$' => {
                let len: i64 = text.parse().expect("len");
                if len >= 0 {
                    let mut payload = vec![0u8; usize::try_from(len).expect("len") + 2];
                    hang::read_reply(&mut self.0, &mut payload);
                    out.extend_from_slice(&payload);
                }
            }
            b'*' | b'%' => {
                let n: usize = text.parse().expect("count");
                let n = if line[0] == b'%' { 2 * n } else { n };
                for _ in 0..n {
                    self.read(out);
                }
            }
            other => panic!("unexpected reply tag {other}: {text}"),
        }
    }
}

fn bulk(bytes: &[u8]) -> Vec<u8> {
    let mut out = format!("${}\r\n", bytes.len()).into_bytes();
    out.extend_from_slice(bytes);
    out.extend_from_slice(b"\r\n");
    out
}

/// A node with `docs`, `DOCS` documents `{"price":i,…}` and `by_price`
/// ready on every cell; each document's pair, `[key, JSON.GET key]`, in
/// price order, which is T for unique prices.
fn seeded(tag: &str) -> (Server, Vec<Vec<u8>>) {
    let server = start(tag, CELLS);
    let docs: Vec<(String, String)> = (0..DOCS)
        .map(|i| {
            let doc = format!("{{\"price\":{i},\"name\":\"d{i}\",\"tags\":[1,\"x\",null]}}");
            (format!("doc:{i}"), doc)
        })
        .collect();
    let pairs = seed(&server, &docs);
    (server, pairs)
}

/// Writes `docs` on `c`'s namespace, pipelined.
fn write(c: &mut Conn, docs: &[(String, String)]) {
    for (key, doc) in docs {
        c.send(&[b"JSON.SET", key.as_bytes(), b"$", doc.as_bytes()]);
    }
    for _ in docs {
        let mut reply = Vec::new();
        c.read(&mut reply);
        assert_eq!(reply, b"+OK\r\n");
    }
}

/// `docs` and `by_price` ready on every cell, holding `docs`, `(key,
/// document)` by ascending unique price; each document's pair, `[key,
/// JSON.GET key]`, in that order, which is T.
fn seed(server: &Server, docs: &[(String, String)]) -> Vec<Vec<u8>> {
    let mut c = Conn::open(server.port).expect("connect");
    assert_eq!(c.call(&["INF.NS", "CREATE", "docs"]), b"+OK\r\n");
    assert_eq!(c.call(&["INF.NS", "USE", "docs"]), b"+OK\r\n");
    write(&mut c, docs);
    let create = ["INF.IDX", "CREATE", "by_price", "ON", "docs", "PATH", "$.price", "TYPE", "f64"];
    assert_eq!(c.call(&create), b"+OK\r\n");
    let pairs = docs
        .iter()
        .map(|(key, _)| {
            let mut pair = bulk(key.as_bytes());
            pair.extend_from_slice(&c.call(&["JSON.GET", key]));
            pair
        })
        .collect();
    let deadline = hang::Deadline::hang("the index's first serving");
    loop {
        let reply = c.call(&["INF.QL", RANGE]);
        if reply.starts_with(b"*2\r\n") {
            return pairs;
        }
        deadline.check(|| format!("the index never served: {reply:?}"));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A `# Tripwires` field of the connection's own cell (`tripwire_scope:cell`).
fn tripwire(c: &mut Conn, name: &str) -> u64 {
    let info = c.call(&["INFO", "tripwires"]);
    let text = String::from_utf8_lossy(&info);
    let value = text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
    value.and_then(|v| v.trim().parse().ok()).unwrap_or_else(|| panic!("no {name}: {text}"))
}

/// The coordinator's held bytes after its statements, read on the cell
/// they ran on: none held now, and the most one statement held is above 0
/// (the instrument is live) and at most its receivers, D2.3's count of a
/// leg a cell and one a refill round (ADR-0241 D2.3), of one chunk's
/// capacity each, and the merge's copies of the positions it received: each
/// document once and a frontier a reply, a key and a pk of at most
/// `POSITION_BYTES_MAX`.
fn held_within_receivers(c: &mut Conn, cells: u64) {
    assert_eq!(tripwire(c, "query_gather_held_bytes"), 0, "a statement's bytes leave with it");
    let held_max = tripwire(c, "query_gather_held_bytes_max");
    assert!(held_max > 0, "the statements ran here and held their legs' replies");
    let cells_u16 = u16::try_from(cells).expect("a node's cells");
    let receivers = u64::from(inf_server::limits::ql_page_receivers(cells_u16).receivers());
    let positions = (DOCS as u64 + receivers) * POSITION_BYTES_MAX;
    let bound = receivers * CHUNK + positions;
    assert!(held_max <= bound, "one statement held {held_max} B, past its receivers' {bound} B");
}

/// A page's literal: the frame, the cursor's bulk or the null, the body.
fn page(cursor: Option<&[u8]>, resp3: bool, pairs: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"*2\r\n".to_vec();
    match cursor {
        Some(token) => out.extend_from_slice(&bulk(token)),
        None if resp3 => out.extend_from_slice(b"_\r\n"),
        None => out.extend_from_slice(b"$-1\r\n"),
    }
    out.extend_from_slice(format!("*{}\r\n", 2 * pairs.len()).as_bytes());
    pairs.iter().for_each(|pair| out.extend_from_slice(pair));
    out
}

/// The cursor a page carries, read from its second element.
fn cursor_of(reply: &[u8]) -> Option<Vec<u8>> {
    let rest = reply.strip_prefix(b"*2\r\n").expect("a page is a two-element array");
    let line_end = rest.iter().position(|&b| b == b'\n').expect("a line");
    let line = &rest[..line_end - 1];
    if line == b"$-1" || line == b"_" {
        return None;
    }
    let len: usize = std::str::from_utf8(&line[1..]).expect("utf8").parse().expect("len");
    Some(rest[line_end + 1..line_end + 1 + len].to_vec())
}

/// Drains `statement`, each page checked whole against its literal: the
/// pairs it holds are the next of `want`, in T, and the last page's cursor
/// is null. Answers the pages' sizes.
fn drain(c: &mut Conn, statement: &str, resp3: bool, want: &[Vec<u8>]) -> Vec<usize> {
    let mut sizes = Vec::new();
    let mut at = 0;
    let mut token: Option<Vec<u8>> = None;
    loop {
        let mut argv: Vec<&[u8]> = vec![b"INF.QL", statement.as_bytes()];
        argv.extend(token.as_deref());
        let reply = c.call_bytes(&argv);
        let next = cursor_of(&reply);
        let n = (0..=PAGE_ITEMS.min(want.len() - at))
            .find(|&n| reply == page(next.as_deref(), resp3, &want[at..at + n]))
            .unwrap_or_else(|| {
                panic!("page at {at} is no literal: {:?}", String::from_utf8_lossy(&reply))
            });
        at += n;
        sizes.push(n);
        assert!(sizes.len() <= want.len() + 1, "pages at most matches + 1");
        match next {
            Some(next) => token = Some(next),
            None => break,
        }
    }
    assert_eq!(at, want.len(), "the pages concatenated are the documents in T");
    sizes
}

/// Every matching document once, in T, over pages of at most 100 with a
/// cursor each, then the null; in RESP2 and RESP3, the same bytes but for
/// the null.
#[test]
fn ql_page_rows() {
    let (server, pairs) = seeded("rows");
    for resp3 in [false, true] {
        let mut c = Conn::open(server.port).expect("connect");
        if resp3 {
            assert!(c.call(&["HELLO", "3"]).starts_with(b"%"));
        }
        let sizes = drain(&mut c, RANGE, resp3, &pairs);
        assert!(sizes.iter().all(|&n| n <= PAGE_ITEMS), "{sizes:?}");
        assert!(sizes.len() >= DOCS.div_ceil(PAGE_ITEMS), "{sizes:?}");
        let upper = "SELECT * FROM docs WHERE price >= 100 AND price < 150";
        assert_eq!(drain(&mut c, upper, resp3, &pairs[100..150]), vec![50]);
        if !resp3 {
            held_within_receivers(&mut c, CELLS as u64);
        }
    }
}

/// Redis Cluster's key slot (CRC16/XMODEM of the key or its hash tag, mod
/// 16,384), and the cell a node of `cells` contiguous ranges gives it: the
/// test places its documents by the wire's rule, not the server's code.
fn cell_of(key: &[u8], cells: usize) -> usize {
    let tag = key.iter().position(|&b| b == b'{').and_then(|open| {
        let close = key[open + 1..].iter().position(|&b| b == b'}')?;
        (close > 0).then(|| &key[open + 1..open + 1 + close])
    });
    let mut crc: u16 = 0;
    for &byte in tag.unwrap_or(key) {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    usize::from(crc % 16_384) * cells / 16_384
}

/// `n` documents of ascending price, each padded to about `pad` bytes, and
/// document `i`'s key on cell `i % cells` by its hash tag.
fn padded(n: usize, pad: usize, cells: usize) -> Vec<(String, String)> {
    let tags: Vec<String> = (0..cells)
        .map(|cell| {
            let tag = (0u32..).map(|t| format!("t{t}"));
            let mut on = tag.filter(|t| cell_of(t.as_bytes(), cells) == cell);
            on.next().expect("a tag on every cell")
        })
        .collect();
    let body = "x".repeat(pad);
    let doc = |i: usize| format!("{{\"price\":{i},\"pad\":\"{body}\"}}");
    (0..n).map(|i| (format!("{{{}}}:{i}", tags[i % cells]), doc(i))).collect()
}

/// A page that refills: one cell with documents of about 1 KiB, whose leg
/// reply (at most 64,241 stored bytes) holds about 61 of them, so a page of
/// 100 is a leg and one refill; two cells with documents of about 2 KiB on
/// alternating cells, whose replies hold at most 32, so a first page of
/// prices 0 to 99, 50 a cell, refilled both legs, a peer's among them.
/// Each page is its literal; the coordinator held at most its receivers.
#[test]
fn ql_page_refill() {
    assert_eq!(cell_of(b"somekey", 16_384), 11_058, "Redis's documented slot");
    assert_eq!(cell_of(b"foo{hash_tag}", 16_384), 2_515, "a hash tag's slot");
    for (cells, pad) in [(1, 1_000), (2, 2_000)] {
        let server = start(&format!("refill-{cells}"), cells);
        let mut c = Conn::open(server.port).expect("connect");
        // The control: a node that ran no statement holds and held nothing.
        assert_eq!(tripwire(&mut c, "query_gather_held_bytes_max"), 0);
        let docs = padded(DOCS, pad, cells);
        assert!(
            docs.iter()
                .enumerate()
                .all(|(i, (key, _))| cell_of(key.as_bytes(), cells) == i % cells)
        );
        let pairs = seed(&server, &docs);
        let sizes = drain(&mut c, RANGE, false, &pairs);
        assert_eq!(
            sizes[0], PAGE_ITEMS,
            "{cells} cells: the first page refilled to 100: {sizes:?}"
        );
        held_within_receivers(&mut c, cells as u64);
    }
}

/// A range that holds nothing answers one page, its cursor null and no pair.
#[test]
fn ql_page_none() {
    let (server, _) = seeded("none");
    let mut c = Conn::open(server.port).expect("connect");
    let none = "SELECT * FROM docs WHERE price > 1000";
    assert_eq!(c.call(&["INF.QL", none]), b"*2\r\n$-1\r\n*0\r\n");
    assert!(c.call(&["HELLO", "3"]).starts_with(b"%"));
    assert_eq!(c.call(&["INF.QL", none]), b"*2\r\n_\r\n*0\r\n");
}

/// `LIMIT` is the statement's total: 3 of 250 in one page with a null
/// cursor; 150 over two pages, the second holding what is left.
#[test]
fn ql_page_limit() {
    let (server, pairs) = seeded("limit");
    let mut c = Conn::open(server.port).expect("connect");
    let three = format!("{RANGE} LIMIT 3");
    assert_eq!(c.call(&["INF.QL", &three]), page(None, false, &pairs[..3]));
    let sizes = drain(&mut c, &format!("{RANGE} LIMIT 150"), false, &pairs[..150]);
    assert_eq!(sizes.iter().sum::<usize>(), 150, "{sizes:?}");
}

/// The error lines a client reaches here, byte for byte, each before
/// any frame; a cursor of a rebuilt index is stale.
#[test]
fn ql_page_errors() {
    let (server, _) = seeded("errors");
    let mut c = Conn::open(server.port).expect("connect");
    let arity = b"-ERR wrong number of arguments for 'inf.ql' command\r\n";
    assert_eq!(c.call(&["INF.QL"]), arity);
    assert_eq!(c.call(&["INF.QL", RANGE, "AAAA", "FOO"]), b"-ERR syntax error\r\n");
    assert_eq!(c.call(&["INF.QL", RANGE, "AAAA"]), b"-ERR invalid cursor\r\n");
    let long = "x".repeat(8193);
    assert_eq!(c.call(&["INF.QL", &long]), b"-ERR statement exceeds the size limit\r\n");
    let unknown = "SELECT * FROM nope WHERE price >= 0";
    assert_eq!(c.call(&["INF.QL", unknown]), b"-ERR unknown namespace 'nope'\r\n");
    let first = c.call(&["INF.QL", RANGE]);
    let token = cursor_of(&first).expect("a first page of 250 carries a cursor");
    let other = "SELECT * FROM docs WHERE price >= 1";
    let foreign = c.call_bytes(&[b"INF.QL", other.as_bytes(), &token]);
    assert_eq!(foreign, b"-ERR invalid cursor\r\n", "another statement's cursor");
    assert_eq!(c.call(&["INF.IDX", "REBUILD", "by_price", "ON", "docs"]), b"+OK\r\n");
    let deadline = hang::Deadline::hang("a stale token");
    loop {
        let stale = c.call_bytes(&[b"INF.QL", RANGE.as_bytes(), &token]);
        if stale == b"-ERR stale query, re-issue the statement\r\n" {
            break;
        }
        deadline.check(|| format!("never stale: {:?}", String::from_utf8_lossy(&stale)));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A flush between two pages, at one cell and at three (FLUSHALL reaches
/// every cell's tables before its `+OK`). An index cursor names a position
/// in key order and the index's generation, neither of which a flush moves:
/// the next page is the empty last one, and it continues with what is
/// written past the position after the flush, never what was before it. A
/// `.SCAN` cursor names a place in the table that the flush replaced: the
/// restart's line. A `FLUSHDB` cannot name the statement's namespace, and
/// one of a numbered database leaves the cursor where it was.
#[test]
fn ql_page_flush_between_pages() {
    for cells in [1, 3] {
        flush_between_pages(cells);
    }
}

fn flush_between_pages(cells: usize) {
    const SCAN: &str = "SELECT * FROM docs.SCAN";
    const COUNT: &str = "SELECT COUNT(*) FROM docs WHERE price >= 0";
    // Past one `COUNT(*)` page's 2,048 entries, so each statement has a
    // second page.
    let docs = padded(2_200, 0, cells);
    let server = start(&format!("flush-{cells}"), cells);
    let pairs = seed(&server, &docs);
    let mut c = Conn::open(server.port).expect("connect");
    let token = |c: &mut Conn, statement: &str| {
        cursor_of(&c.call(&["INF.QL", statement])).expect("a first page carries a cursor")
    };
    let next = |c: &mut Conn, statement: &str, token: &[u8]| {
        c.call_bytes(&[b"INF.QL", statement.as_bytes(), token])
    };
    let restarted = b"-ERR scan restarted, re-issue the statement\r\n";

    // A flush of another database, and one this namespace refuses, move no
    // cursor: the second page is the next hundred documents.
    let (range, scan) = (token(&mut c, RANGE), token(&mut c, SCAN));
    let second = next(&mut c, RANGE, &range);
    let after = cursor_of(&second).expect("a second page that is not the last");
    assert_eq!(second, page(Some(&after), false, &pairs[PAGE_ITEMS..2 * PAGE_ITEMS]));
    let scanned = next(&mut c, SCAN, &scan);
    assert_eq!(c.call(&["FLUSHDB"]), b"+OK\r\n", "db0's");
    let refused = b"-ERR FLUSHDB on a named namespace is not supported\r\n";
    assert_eq!(c.call(&["INF.NS", "USE", "docs"]), b"+OK\r\n");
    assert_eq!(c.call(&["FLUSHDB"]), refused);
    assert_eq!(next(&mut c, RANGE, &range), second, "{cells} cells, after FLUSHDB");
    assert_eq!(next(&mut c, SCAN, &scan), scanned, "{cells} cells, after FLUSHDB");

    // FLUSHALL: the index statement ends, the scan's cursor is void.
    let count = token(&mut c, COUNT);
    assert_eq!(c.call(&["FLUSHALL"]), b"+OK\r\n");
    assert_eq!(next(&mut c, RANGE, &range), page(None, false, &[]), "{cells} cells");
    assert_eq!(next(&mut c, COUNT, &count), count_page(None, false, 0, 0), "{cells} cells");
    assert_eq!(next(&mut c, SCAN, &scan), restarted, "{cells} cells");
    // Re-issued, it walks the emptied tables: pages of nothing, to the null.
    scan_drain(&mut c, SCAN, false, &[]);

    // The same documents again: the index cursor goes on past its position
    // with the new ones, and the old scan cursor stays void.
    write(&mut c, &docs);
    assert_eq!(next(&mut c, RANGE, &range), second, "{cells} cells, written again");
    assert_eq!(next(&mut c, SCAN, &scan), restarted, "{cells} cells, written again");
    drain(&mut c, RANGE, false, &pairs);
}

/// A connection bound to another namespace answers an unbound one's bytes;
/// `MULTI` is no command yet, and the statement after it answers at once.
#[test]
fn ql_page_connection() {
    let (server, pairs) = seeded("connection");
    let statement = format!("{RANGE} LIMIT 3");
    let mut plain = Conn::open(server.port).expect("connect");
    let want = plain.call(&["INF.QL", &statement]);
    assert_eq!(want, page(None, false, &pairs[..3]));
    let mut bound = Conn::open(server.port).expect("connect");
    assert_eq!(bound.call(&["INF.NS", "CREATE", "other"]), b"+OK\r\n");
    assert_eq!(bound.call(&["INF.NS", "USE", "other"]), b"+OK\r\n");
    assert_eq!(bound.call(&["INF.QL", &statement]), want);
    assert!(bound.call(&["MULTI"]).starts_with(b"-ERR unknown command"));
    assert_eq!(bound.call(&["INF.QL", &statement]), want);
}

/// A count page's literal: the frame, the cursor's bulk or the null, then
/// `[count, scanned]`.
fn count_page(cursor: Option<&[u8]>, resp3: bool, count: usize, scanned: usize) -> Vec<u8> {
    let mut out = b"*2\r\n".to_vec();
    match (cursor, resp3) {
        (Some(token), _) => out.extend_from_slice(&bulk(token)),
        (None, false) => out.extend_from_slice(b"$-1\r\n"),
        (None, true) => out.extend_from_slice(b"_\r\n"),
    }
    out.extend_from_slice(format!("*2\r\n:{count}\r\n:{scanned}\r\n").as_bytes());
    out
}

/// Drains a `COUNT(*)` statement, each page against its literal from
/// `want`, the test's own `(count, scanned)` a page, and each cursor sent
/// back unchanged; the last page's cursor is null.
fn drain_count(c: &mut Conn, statement: &str, resp3: bool, want: &[(usize, usize)]) {
    let mut token: Option<Vec<u8>> = None;
    for (at, &(count, scanned)) in want.iter().enumerate() {
        let mut parts: Vec<&[u8]> = vec![b"INF.QL", statement.as_bytes()];
        if let Some(token) = &token {
            parts.push(token);
        }
        let reply = c.call_bytes(&parts);
        let next = cursor_of(&reply);
        let last = at + 1 == want.len();
        assert_eq!(next.is_none(), last, "page {at}: {:?}", String::from_utf8_lossy(&reply));
        assert_eq!(reply, count_page(next.as_deref(), resp3, count, scanned), "page {at}");
        token = next;
    }
}

/// `COUNT(*)` drains cell by cell on one `QL_SCAN_QUOTA` (2,048 entries) a
/// page (ADR-0237 D7): cell 0's 100 prices end inside the first page's
/// quota, so it goes on to cell 1 on the 1,948 left and ends there with a
/// cursor on cell 1; the next page resumes after that entry and ends the
/// drain. `count` is the odd prices the residual keeps, `scanned` every
/// entry in range, each once. Then a range cell 0 holds nothing of: its leg
/// costs the page nothing but a leg. The oracle is the test's own list.
#[test]
fn ql_page_count() {
    let cells = 2;
    let server = start("count", cells);
    let tags: Vec<String> = (0..cells)
        .map(|cell| {
            let mut on = (0u32..).map(|t| format!("t{t}"));
            on.find(|t| cell_of(t.as_bytes(), cells) == cell).expect("a tag on every cell")
        })
        .collect();
    let (on_zero, total) = (100, 2_200);
    let docs: Vec<(String, String)> = (0..total)
        .map(|i| {
            let tag = &tags[usize::from(i >= on_zero)];
            (format!("{{{tag}}}:{i}"), format!("{{\"price\":{i},\"odd\":{}}}", i % 2))
        })
        .collect();
    seed(&server, &docs);
    let mut c = Conn::open(server.port).expect("connect");
    let odd = |prices: core::ops::Range<usize>| prices.filter(|i| i % 2 == 1).count();
    let quota = 2_048;
    // Page 1: cell 0's 100, then cell 1's first 1,948 by price; page 2 the rest.
    let first = on_zero + (quota - on_zero);
    let want = [(odd(0..first), quota), (odd(first..total), total - first)];
    drain_count(&mut c, "SELECT COUNT(*) FROM docs WHERE price >= 0 AND odd = 1", false, &want);
    // Cell 0 holds nothing at or over 100: an empty leg, then cell 1's.
    assert!(c.call(&["HELLO", "3"]).starts_with(b"%"));
    let rest = total - on_zero;
    let want = [(quota, quota), (rest - quota, rest - quota)];
    drain_count(&mut c, "SELECT COUNT(*) FROM docs WHERE price >= 100", true, &want);
    let none = "SELECT COUNT(*) FROM docs WHERE price > 100000";
    assert_eq!(c.call(&["INF.QL", none]), count_page(None, true, 0, 0), "an empty drain");
}

/// A count page at its longest cursor (ADR-0237 D7.3; ADR-0142 D4): its
/// position is an index key of 1,024 bytes (`ORDERED_KEY_MAX`: a string of
/// 1,023 bytes and its terminator) and a pk of 255 (`MAX_KEY_LEN`), the
/// longest token, 1,324 bytes, so its bulk opens `$1768` and the page is at
/// most 1,811 B. Every document sits on the last cell, the long entry
/// 2,048th by name, so one `QL_SCAN_QUOTA` ends the first page there; the
/// token sent back is read, and the entry after it ends the drain.
#[test]
fn ql_page_cursor_bound() {
    let server = start("cursor-bound", CELLS);
    let tag = (0u32..)
        .map(|t| format!("t{t}"))
        .find(|t| cell_of(t.as_bytes(), CELLS) == CELLS - 1)
        .expect("a tag on the last cell");
    let quota = 2_048;
    let doc = |price: usize, name: &str| format!("{{\"price\":{price},\"name\":\"{name}\"}}");
    let mut docs: Vec<(String, String)> =
        (0..quota - 1).map(|i| (format!("{{{tag}}}:{i}"), doc(i, &format!("a{i:04}")))).collect();
    let stem = format!("{{{tag}}}:");
    let long_pk = format!("{stem}{}", "k".repeat(255 - stem.len()));
    assert_eq!(long_pk.len(), 255, "a pk of `MAX_KEY_LEN`");
    docs.push((long_pk, doc(quota - 1, &format!("b{}", "x".repeat(1_022)))));
    docs.push((format!("{stem}c"), doc(quota, "c")));
    seed(&server, &docs);
    let mut c = Conn::open(server.port).expect("connect");
    let create = ["INF.IDX", "CREATE", "by_name", "ON", "docs", "PATH", "$.name", "TYPE", "string"];
    assert_eq!(c.call(&create), b"+OK\r\n");
    let statement = "SELECT COUNT(*) FROM docs WHERE name >= 'a'";
    let deadline = hang::Deadline::hang("the index's first serving");
    let first = loop {
        let reply = c.call(&["INF.QL", statement]);
        if reply.starts_with(b"*2\r\n") {
            break reply;
        }
        deadline.check(|| format!("the index never served: {reply:?}"));
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(first.starts_with(b"*2\r\n$1768\r\n"), "the longest token's bulk");
    let token = cursor_of(&first).expect("the quota ends the first page at the long entry");
    assert_eq!(first, count_page(Some(&token), false, quota, quota), "the first page");
    assert!(first.len() <= 1_811, "a count page of {} B, past its bound", first.len());
    let rest = c.call_bytes(&[b"INF.QL", statement.as_bytes(), &token]);
    assert_eq!(rest, count_page(None, false, 1, 1), "the entry after the token ends the drain");
}

/// A `.SCAN` statement drains its namespace's record tables at the binary
/// (ADR-0237 A2): its pages, cells in order, hold each document once as
/// `[key, JSON.GET key]`, in RESP2 and RESP3; its `COUNT(*)` pages sum to
/// the documents, counted and scanned; and each cell's counters read its
/// pages and its legs, none parked when the statements are done. A token of
/// another statement is the stale line.
#[test]
fn ql_page_scan() {
    let (server, pairs) = seeded("scan");
    let mut want = pairs.clone();
    want.sort();
    for resp3 in [false, true] {
        let mut c = Conn::open(server.port).expect("connect");
        if resp3 {
            assert!(c.call(&["HELLO", "3"]).starts_with(b"%"));
        }
        let (mut seen, mut token, mut pages) = (Vec::new(), None::<Vec<u8>>, 0);
        loop {
            pages += 1;
            let mut argv: Vec<&[u8]> = vec![b"INF.QL", b"SELECT * FROM docs.SCAN"];
            argv.extend(token.as_deref());
            let reply = c.call_bytes(&argv);
            let next = cursor_of(&reply);
            let body = page_pairs(&reply, &want);
            assert_eq!(reply, page(next.as_deref(), resp3, &body), "page {pages} is its literal");
            seen.extend(body);
            let Some(next) = next else { break };
            token = Some(next);
            assert!(pages <= DOCS, "every page moves");
        }
        seen.sort();
        assert_eq!(seen, want, "resp3 {resp3}: each document once");
        let (mut counted, mut token) = ((0, 0), None::<Vec<u8>>);
        loop {
            let mut argv: Vec<&[u8]> = vec![b"INF.QL", b"SELECT COUNT(*) FROM docs.SCAN"];
            argv.extend(token.as_deref());
            let reply = c.call_bytes(&argv);
            let next = cursor_of(&reply);
            let (count, scanned) = counts_of(&reply);
            assert_eq!(reply, count_page(next.as_deref(), resp3, count, scanned), "a count page");
            counted = (counted.0 + count, counted.1 + scanned);
            let Some(next) = next else { break };
            token = Some(next);
        }
        assert_eq!(counted, (DOCS, DOCS), "resp3 {resp3}: the counts sum to the documents");
    }
    let mut c = Conn::open(server.port).expect("connect");
    let first = c.call_bytes(&[b"INF.QL", b"SELECT * FROM docs.SCAN"]);
    if let Some(token) = cursor_of(&first) {
        let other = c.call_bytes(&[b"INF.QL", b"SELECT * FROM docs.SCAN LIMIT 7", &token]);
        assert_eq!(other, b"-ERR invalid cursor\r\n", "a token of another statement");
    }
    assert_eq!(tripwire(&mut c, "scan_parked_bytes"), 0, "no leg parked once answered");
    assert!(tripwire(&mut c, "scan_consent_uses") > 0, "this cell's pages are counted");
}

/// A `.SCAN` page's stub (ADR-0237 A2.3, D8.2's `Scan` row): on a node of
/// two cells, a document past one leg's bytes on each cell is its leg's one
/// item, fetched at `(b"", pk)` from its owner, so one of the two is a
/// peer's, streamed, and the other the connection's own cell's, written
/// whole, whichever cell the connection is on. Each is a page alone, that
/// one pair, the bytes `JSON.GET` answers, and its cursor goes on: the drain
/// reaches the null with every document once. RESP2 and RESP3.
#[test]
fn ql_page_scan_stub() {
    const STUB_CELLS: usize = 2;
    let server = start("scan-stub", STUB_CELLS);
    let mut docs = Vec::new();
    for cell in 0..STUB_CELLS {
        let small = key_on(&format!("small{cell}"), cell, STUB_CELLS);
        docs.push((small, format!("{{\"price\":{cell}}}")));
        let pad = "x".repeat(100_000 + cell);
        let big = format!("{{\"price\":{},\"pad\":\"{pad}\"}}", 10 + cell);
        docs.push((key_on(&format!("big{cell}"), cell, STUB_CELLS), big));
    }
    let mut want = seed(&server, &docs);
    want.sort();
    let mut c = Conn::open(server.port).expect("connect");
    for resp3 in [false, true] {
        if resp3 {
            assert!(c.call(&["HELLO", "3"]).starts_with(b"%"));
        }
        let (mut seen, mut token, mut alone, mut pages) = (Vec::new(), None::<Vec<u8>>, 0, 0);
        loop {
            pages += 1;
            let mut argv: Vec<&[u8]> = vec![b"INF.QL", b"SELECT * FROM docs.SCAN"];
            argv.extend(token.as_deref());
            let reply = c.call_bytes(&argv);
            let next = cursor_of(&reply);
            let body = page_pairs(&reply, &want);
            assert_eq!(reply, page(next.as_deref(), resp3, &body), "resp3 {resp3}: its literal");
            alone += usize::from(matches!(body.as_slice(), [pair] if pair.len() > 100_000));
            seen.extend(body);
            let Some(next) = next else { break };
            token = Some(next);
            assert!(pages <= want.len() + STUB_CELLS, "every page moves");
        }
        seen.sort();
        assert_eq!(seen, want, "resp3 {resp3}: each document once");
        assert_eq!(alone, STUB_CELLS, "resp3 {resp3}: each stub's document a page alone");
    }
}

/// Consent is syntax (ADR-0238 D1): a filter on a path no ready index
/// serves, with no target suffix, and `FROM docs.by_price` with no
/// condition on its path, each answer its documented rejection byte for
/// byte, the literal written here from `docs/partiql-subset.md` §7; the
/// same filters under `.SCAN` and `.scan` drain to exactly the documents
/// they admit. RESP2 and RESP3. A missing key condition compiled to a scan
/// answers a page where the first line is expected.
#[test]
fn ql_page_scan_consent() {
    const NO_PATH: &[u8] = b"-ERR no key condition names the primary key or a ready index; \
        declare one (INF.IDX CREATE) or scan with explicit consent (FROM ns.SCAN)\r\n";
    const UNCONSTRAINED: &[u8] = b"-ERR no key condition constrains index 'by_price'; \
        walking a whole index needs FROM ns.SCAN consent\r\n";
    let (server, pairs) = seeded("scan-consent");
    let admitted = |names: &[usize]| -> Vec<Vec<u8>> {
        let mut want: Vec<Vec<u8>> = names.iter().map(|&i| pairs[i].clone()).collect();
        want.sort();
        want
    };
    let filters = [
        ("docs", "name IN ('d3', 'd7', 'd11')", NO_PATH, admitted(&[3, 7, 11])),
        ("docs.by_price", "name = 'd42'", UNCONSTRAINED, admitted(&[42])),
    ];
    for resp3 in [false, true] {
        let mut c = Conn::open(server.port).expect("connect");
        if resp3 {
            assert!(c.call(&["HELLO", "3"]).starts_with(b"%"));
        }
        for (target, filter, refusal, want) in &filters {
            let refused = format!("SELECT * FROM {target} WHERE {filter}");
            let reply = c.call(&["INF.QL", &refused]);
            assert_eq!(
                reply,
                *refusal,
                "resp3 {resp3}: `{refused}` is refused without consent: {:?}",
                String::from_utf8_lossy(&reply)
            );
            // The consent is the statement's target, not a command's name.
            for consent in ["docs.SCAN", "docs.scan"] {
                let statement = format!("SELECT * FROM {consent} WHERE {filter}");
                let seen = scan_drain(&mut c, &statement, resp3, want);
                assert_eq!(&seen, want, "resp3 {resp3}: `{statement}` admits its documents once");
            }
        }
    }
}

/// Drains a `.SCAN` statement, each page its literal over pairs of `want`:
/// the pairs the drain saw, sorted.
fn scan_drain(c: &mut Conn, statement: &str, resp3: bool, want: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let (mut seen, mut token, mut pages) = (Vec::new(), None::<Vec<u8>>, 0);
    loop {
        pages += 1;
        let mut argv: Vec<&[u8]> = vec![b"INF.QL", statement.as_bytes()];
        argv.extend(token.as_deref());
        let reply = c.call_bytes(&argv);
        let next = cursor_of(&reply);
        let body = page_pairs(&reply, want);
        assert_eq!(reply, page(next.as_deref(), resp3, &body), "page {pages} is its literal");
        seen.extend(body);
        let Some(next) = next else { break };
        token = Some(next);
        assert!(pages <= DOCS, "every page moves");
    }
    seen.sort();
    seen
}

/// The pairs of `want` a page's body holds, in its order; red on any other.
fn page_pairs(reply: &[u8], want: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let shown = String::from_utf8_lossy(reply).into_owned();
    let rest = reply.strip_prefix(b"*2\r\n").unwrap_or_else(|| panic!("a page: {shown}"));
    let at = rest.iter().position(|&b| b == b'\n').expect("the cursor's line") + 1;
    let header_len = match &rest[..at] {
        b"$-1\r\n" | b"_\r\n" => 0,
        line => {
            std::str::from_utf8(&line[1..line.len() - 2])
                .expect("utf8")
                .parse::<usize>()
                .expect("len")
                + 2
        }
    };
    let mut body = &rest[at + header_len..];
    let line = body.iter().position(|&b| b == b'\n').expect("the body's header") + 1;
    body = &body[line..];
    let mut pairs = Vec::new();
    while !body.is_empty() {
        let pair = want.iter().find(|pair| body.starts_with(pair)).unwrap_or_else(|| {
            panic!("a pair no document is: {shown}");
        });
        pairs.push(pair.clone());
        body = &body[pair.len()..];
    }
    pairs
}

/// A count page's `[count, scanned]`.
fn counts_of(reply: &[u8]) -> (usize, usize) {
    let text = String::from_utf8_lossy(reply).into_owned();
    let ints: Vec<usize> =
        text.split("\r\n").filter_map(|l| l.strip_prefix(':')?.parse().ok()).collect();
    match ints.as_slice() {
        [count, scanned] => (*count, *scanned),
        other => panic!("a count page's two integers: {other:?} in {text}"),
    }
}

/// The arity and syntax lines, byte for byte, before any frame, in RESP2
/// and RESP3; a RESP2 subscriber's guard line; and the unavailable guard's
/// line in both protocols, on a memory-only node whose `--conn-default-ns`
/// names no namespace, until `SELECT` binds the connection and the
/// statement reaches its own refusal.
#[test]
fn ql_page_arity_syntax_and_guards() {
    let (server, _) = seeded("guards");
    let mut c = Conn::open(server.port).expect("connect");
    let arity = b"-ERR wrong number of arguments for 'inf.ql' command\r\n".to_vec();
    let syntax = b"-ERR syntax error\r\n".to_vec();
    for resp3 in [false, true] {
        if resp3 {
            assert!(c.call(&["HELLO", "3"]).starts_with(b"%"));
        }
        assert_eq!(c.call(&["INF.QL"]), arity, "resp3 {resp3}");
        assert_eq!(c.call(&["INF.QL", RANGE, "AAAA", "FOO"]), syntax, "resp3 {resp3}");
        assert_eq!(c.call(&["INF.QL", RANGE, "AAAA"]), b"-ERR invalid cursor\r\n");
    }
    let mut sub = Conn::open(server.port).expect("connect");
    assert!(sub.call(&["SUBSCRIBE", "ch"]).starts_with(b"*3\r\n"));
    let guard = "-ERR Can't execute 'inf.ql': only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE / PING / \
                 QUIT / RESET are allowed in this context\r\n";
    assert_eq!(sub.call(&["INF.QL", RANGE]), guard.as_bytes(), "the subscriber guard");
    let closed = start_as("unavailable", CELLS, Boot::DefaultNs("ledger"));
    let mut c = Conn::open(closed.port).expect("connect");
    assert_eq!(c.call(&["INF.QL", RANGE]), UNAVAILABLE, "the unavailable guard, RESP2");
    assert!(c.call(&["HELLO", "3"]).starts_with(b"%"));
    assert_eq!(c.call(&["INF.QL", RANGE]), UNAVAILABLE, "the unavailable guard, RESP3");
    assert_eq!(c.call(&["SELECT", "0"]), b"+OK\r\n");
    let unknown = b"-ERR unknown namespace 'docs'\r\n";
    assert_eq!(c.call(&["INF.QL", RANGE]), unknown, "bound, the statement's own refusal");
}

/// Nothing matches for 10 × `QL_SCAN_QUOTA` entries, then one match: pages
/// with a cursor and no pair (legs that spent their quota matching nothing),
/// each its literal and never the end, then the match's page, its cursor
/// null. Only a null cursor ends a statement.
/// A document over one leg's bytes (64,241 stored bytes) is a stub its leg
/// ships alone: the page before it stands, its last pair the document
/// before the stub and its cursor there, and the page that meets the stub
/// first answers the stub fetch's not-served line, in both protocols.
/// The first key `prefix:i` that lands on `cell` of `cells`.
fn key_on(prefix: &str, cell: usize, cells: usize) -> String {
    (0..)
        .map(|i| format!("{prefix}:{i}"))
        .find(|key| cell_of(key.as_bytes(), cells) == cell)
        .expect("a key")
}

/// A `$key` point (ADR-0237 D8): from one connection, a key on each of four
/// cells answers by its owner, never by the connection's cell. A live
/// document the residual accepts is its one pair, the bytes `JSON.GET`
/// answers; rejected, absent, or a value that is not a document is no
/// pair; the cursor is null. Its `COUNT(*)` is `[1, 1]` for a match,
/// `[0, 1]` for a live record rejected or not a document, `[0, 0]` absent.
/// No row here reads an expired record: the node's expiry may reap one
/// before its read, so such a row reads absent whether or not the read
/// judges the deadline, and could not go red. The peer's tests read
/// expired points on the rig's clock instead. A token sent with a point is
/// the invalid cursor's line; a
/// document past one leg's bytes is its pair too, its document streamed
/// from its owner or written whole on the connection's cell, the bytes
/// `JSON.GET` answers either way. RESP2 and RESP3, the same bytes but the
/// null.
#[test]
fn ql_page_point() {
    const POINT_CELLS: usize = 4;
    let server = start("point", POINT_CELLS);
    let big = format!("{{\"price\":-1,\"pad\":\"{}\"}}", "x".repeat(70_000));
    let mut docs = Vec::new();
    for cell in 0..POINT_CELLS {
        docs.push((key_on("doc", cell, POINT_CELLS), format!("{{\"price\":{cell}}}")));
    }
    let pairs = seed(&server, &docs);
    let mut c = Conn::open(server.port).expect("connect");
    assert_eq!(c.call(&["INF.NS", "USE", "docs"]), b"+OK\r\n");
    for cell in 0..POINT_CELLS {
        let text = key_on("str", cell, POINT_CELLS);
        assert_eq!(c.call(&["SET", &text, "hello"]), b"+OK\r\n");
        let over = key_on("big", cell, POINT_CELLS);
        assert_eq!(c.call(&["JSON.SET", &over, "$", &big]), b"+OK\r\n");
    }
    let point = |key: &str, rest: &str| format!("SELECT * FROM docs WHERE $key = '{key}'{rest}");
    let count =
        |key: &str, rest: &str| format!("SELECT COUNT(*) FROM docs WHERE $key = '{key}'{rest}");
    for resp3 in [false, true] {
        if resp3 {
            assert!(c.call(&["HELLO", "3"]).starts_with(b"%"));
        }
        let none = page(None, resp3, &[]);
        for cell in 0..POINT_CELLS {
            let at = format!("cell {cell}, resp3 {resp3}");
            let (key, pair) = (&docs[cell].0, &pairs[cell]);
            let found = c.call(&["INF.QL", &point(key, "")]);
            assert_eq!(
                found,
                page(None, resp3, std::slice::from_ref(pair)),
                "the point's pair, {at}"
            );
            let rejected = c.call(&["INF.QL", &point(key, " AND price < 0")]);
            assert_eq!(rejected, none, "rejected, {at}");
            let absent = format!("nope:{cell}");
            assert_eq!(c.call(&["INF.QL", &point(&absent, "")]), none, "absent, {at}");
            let text = key_on("str", cell, POINT_CELLS);
            assert_eq!(c.call(&["INF.QL", &point(&text, "")]), none, "not a document, {at}");
            let mut counted = |statement: String| c.call(&["INF.QL", &statement]);
            let pages = [
                (counted(count(key, "")), (1, 1), "a match"),
                (counted(count(key, " AND price < 0")), (0, 1), "rejected"),
                (counted(count(&text, "")), (0, 1), "not a document"),
                (counted(count(&absent, "")), (0, 0), "absent"),
            ];
            for (reply, (matched, scanned), what) in pages {
                assert_eq!(reply, count_page(None, resp3, matched, scanned), "{what}, {at}");
            }
            let token = c.call(&["INF.QL", &point(key, ""), "AAAA"]);
            assert_eq!(token, b"-ERR invalid cursor\r\n", "a token with a point, {at}");
            let over = key_on("big", cell, POINT_CELLS);
            let mut streamed = bulk(over.as_bytes());
            streamed.extend_from_slice(&c.call(&["JSON.GET", &over]));
            assert_eq!(
                c.call(&["INF.QL", &point(&over, "")]),
                page(None, resp3, &[streamed]),
                "past one leg's bytes, {at}"
            );
        }
    }
}

/// A stub's fetch (ADR-0237 D8.4): at four cells, a document past one
/// leg's bytes on each cell is the first match of its page, fetched by one
/// directed leg to its owner, the connection's own cell among them, and
/// the page is that one pair, `[cursor, [key, document]]`: its document
/// streamed from a peer or written whole here, the bytes `JSON.GET`
/// answers either way. The drain holds every match once, in T, the last
/// page's cursor null. A stream page and a pipelined command after it
/// answer in order. RESP2 and RESP3, the same bytes but the null.
#[test]
fn ql_page_stream() {
    const STREAM_CELLS: usize = 4;
    let server = start("stream", STREAM_CELLS);
    let mut docs = Vec::new();
    for cell in 0..STREAM_CELLS {
        let small = key_on(&format!("doc{cell}"), (cell + 1) % STREAM_CELLS, STREAM_CELLS);
        docs.push((small, format!("{{\"price\":{}}}", 10 * cell)));
        let pad = "x".repeat(70_000 + cell);
        let big = format!("{{\"price\":{},\"pad\":\"{pad}\"}}", 10 * cell + 5);
        docs.push((key_on("big", cell, STREAM_CELLS), big));
    }
    let pairs = seed(&server, &docs);
    let mut c = Conn::open(server.port).expect("connect");
    for resp3 in [false, true] {
        if resp3 {
            assert!(c.call(&["HELLO", "3"]).starts_with(b"%"));
        }
        let sizes = drain(&mut c, RANGE, resp3, &pairs);
        // Each document past one leg's bytes is a page alone.
        assert!(sizes.iter().filter(|&&n| n == 1).count() >= STREAM_CELLS, "{sizes:?}");
        let point = format!("SELECT * FROM docs WHERE $key = '{}'", docs[1].0);
        c.send(&[b"INF.QL", point.as_bytes()]);
        c.send(&[b"PING"]);
        let mut reply = Vec::new();
        c.read(&mut reply);
        assert_eq!(reply, page(None, resp3, std::slice::from_ref(&pairs[1])), "resp3 {resp3}");
        let mut pong = Vec::new();
        c.read(&mut pong);
        assert_eq!(pong, b"+PONG\r\n", "the next reply after the page, in order");
    }
}

#[test]
fn ql_page_empty() {
    let server = start("empty", CELLS);
    let misses = 10 * 2_048;
    let docs: Vec<(String, String)> = (0..=misses)
        .map(|i| {
            (format!("doc:{i}"), format!("{{\"price\":{i},\"hit\":{}}}", u8::from(i == misses)))
        })
        .collect();
    let pairs = seed(&server, &docs);
    let mut c = Conn::open(server.port).expect("connect");
    let statement = "SELECT * FROM docs WHERE price >= 0 AND hit = 1";
    let mut token: Option<Vec<u8>> = None;
    let mut empty = 0;
    loop {
        let mut parts: Vec<&[u8]> = vec![b"INF.QL", statement.as_bytes()];
        if let Some(token) = &token {
            parts.push(token);
        }
        let reply = c.call_bytes(&parts);
        let next = cursor_of(&reply);
        let Some(next) = next else {
            assert_eq!(reply, page(None, false, &pairs[misses..]), "the match's page ends it");
            break;
        };
        assert_eq!(reply, page(Some(&next), false, &[]), "an empty page carries a cursor");
        empty += 1;
        assert!(empty <= misses, "an empty page moves its cursor");
        token = Some(next);
    }
    // A page examines at most a quota a leg and a refill round: (cells +
    // rounds) × 2,048 entries, its rounds the page's one count (ADR-0241
    // D2.3), so 20,480 misses on 2 cells take at least two empty pages.
    let cells = u16::try_from(CELLS).expect("a node's cells");
    let rounds = inf_server::limits::ql_page_receivers(cells).rounds() as usize;
    let bound = misses / ((CELLS + rounds) * 2_048);
    assert!(empty >= bound, "the quota bounds a page's work: {empty} empty pages");
}

/// Each `INF.QL` leg start's own charge over one document, pinned where the
/// crate tier reads it.
#[path = "../../../crates/inf-server/tests/support/path_limit_charges.rs"]
mod path_limit_charges;

use path_limit_charges::{self as charges, Leg};

/// A statement's line when a leg over its namespace spent its meter.
const SPENT: &[u8] = b"-ERR path examined too many entries\r\n";

/// Namespace `ns`, created at `limit` where it is set, holding one
/// [`charges::ql_document`] under a key of each of `cells` cells and
/// `by_price` serving over them: the keys, in cell order.
fn limited_ns(server: &Server, ns: &str, limit: Option<u64>, cells: usize) -> Vec<String> {
    let mut c = Conn::open(server.port).expect("connect");
    let limit = limit.map(|v| v.to_string());
    let mut create = vec!["INF.NS", "CREATE", ns];
    if let Some(v) = &limit {
        create.extend(["PATH-ENTRIES-MAX", v.as_str()]);
    }
    assert_eq!(c.call(&create), b"+OK\r\n");
    assert_eq!(c.call(&["INF.NS", "USE", ns]), b"+OK\r\n");
    let keys: Vec<String> = (0..cells).map(|cell| key_on("q", cell, cells)).collect();
    let document = charges::ql_document(1);
    for key in &keys {
        assert_eq!(c.call(&["JSON.SET", key, "$", &document]), b"+OK\r\n");
    }
    let index = ["INF.IDX", "CREATE", "by_price", "ON", ns, "PATH", charges::QL_INDEX_PATH];
    assert_eq!(c.call(&[index.as_slice(), &["TYPE", "f64"]].concat()), b"+OK\r\n");
    let ready = format!("SELECT COUNT(*) FROM {ns} WHERE price >= 0");
    let deadline = hang::Deadline::hang("the index's first serving");
    loop {
        let reply = c.call(&["INF.QL", &ready]);
        if reply.starts_with(b"*2\r\n") {
            return keys;
        }
        deadline.check(|| format!("{ns}'s index never served: {reply:?}"));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A page with its cursor read only as present or absent: a token names
/// its statement over its namespace, so its bytes differ between two
/// namespaces that answer alike.
fn without_cursor(reply: &[u8]) -> Vec<u8> {
    let rest = reply.strip_prefix(b"*2\r\n").expect("a page is a two-element array");
    let at = rest.iter().position(|&b| b == b'\n').expect("the cursor's line") + 1;
    let (marker, token_len) = match &rest[..at] {
        b"$-1\r\n" | b"_\r\n" => (b"null".as_slice(), 0),
        line => {
            let digits = std::str::from_utf8(&line[1..line.len() - 2]).expect("utf8");
            (b"cursor".as_slice(), digits.parse::<usize>().expect("len") + 2)
        }
    };
    [b"*2\r\n".as_slice(), marker, b"\r\n", &rest[at + token_len..]].concat()
}

/// `statement` drained page by page, each page [`without_cursor`], or the
/// first error line, last.
fn drained_pages(c: &mut Conn, statement: &str) -> Vec<Vec<u8>> {
    let mut pages = Vec::new();
    let mut token: Option<Vec<u8>> = None;
    for _ in 0..64 {
        let mut argv: Vec<&[u8]> = vec![b"INF.QL", statement.as_bytes()];
        argv.extend(token.as_deref());
        let reply = c.call_bytes(&argv);
        if reply.starts_with(b"-") {
            pages.push(reply);
            return pages;
        }
        token = cursor_of(&reply);
        pages.push(without_cursor(&reply));
        if token.is_none() {
            return pages;
        }
    }
    panic!("{statement}: 64 pages and no null cursor");
}

/// ADR-0244 D1, OD-3 (a), at the binary of four cells: each `INF.QL` leg
/// start meters at its namespace's path entry limit on its cell. Every row
/// of the table drains its statement over a namespace with no key, one at
/// the leg's own charge V and one at V − 1, on keys of every cell (a
/// point on each cell's key; any other leg reads each cell's document):
/// at V its pages are the ones with no key, byte for byte but the
/// cursor's token, and at V − 1 it ends at the leg's spent line, which no
/// other leg refusal answers.
#[test]
fn ql_page_namespace_limit() {
    const LIMIT_CELLS: usize = 4;
    let server = start("ns-limit", LIMIT_CELLS);
    let keys = limited_ns(&server, "open", None, LIMIT_CELLS);
    let mut c = Conn::open(server.port).expect("connect");
    for (at, row) in charges::QL_CHARGES.iter().enumerate() {
        let v = row.entries;
        let (at_v, below) = (format!("at{at}"), format!("below{at}"));
        limited_ns(&server, &at_v, Some(v), LIMIT_CELLS);
        limited_ns(&server, &below, Some(v - 1), LIMIT_CELLS);
        let points = match row.leg {
            Leg::PointPage | Leg::PointCount => keys.clone(),
            Leg::RangePage | Leg::RangeCount | Leg::ScanPage | Leg::ScanCount => {
                vec![String::new()]
            }
        };
        for key in &points {
            let what = format!("{:?} on '{key}'", row.leg);
            let open = drained_pages(&mut c, &row.leg.statement("open", key));
            let last = open.last().expect("a page");
            assert!(last.starts_with(b"*2\r\n"), "VACUOUS: {what} answers its pages: {last:?}");
            let answered = drained_pages(&mut c, &row.leg.statement(&at_v, key));
            assert_eq!(answered, open, "{what} at V answers as with no key");
            let spent = drained_pages(&mut c, &row.leg.statement(&below, key));
            let last = spent.last().expect("a reply");
            let shown = String::from_utf8_lossy(last).into_owned();
            assert_eq!(last, SPENT, "{what} at V - 1 answers the leg's spent line: {shown}");
        }
    }
}

/// Drains `statement` from its first page, each page's pairs read off
/// `want`: the pairs served, or the error line a page answered instead.
fn served_or_refused(
    c: &mut Conn,
    statement: &str,
    want: &[Vec<u8>],
) -> Result<Vec<Vec<u8>>, Vec<u8>> {
    let (mut served, mut token, mut pages) = (Vec::new(), None::<Vec<u8>>, 0);
    loop {
        pages += 1;
        let mut argv: Vec<&[u8]> = vec![b"INF.QL", statement.as_bytes()];
        argv.extend(token.as_deref());
        let reply = c.call_bytes(&argv);
        if reply.starts_with(b"-") {
            return Err(reply);
        }
        served.extend(page_pairs(&reply, want));
        let Some(next) = cursor_of(&reply) else { return Ok(served) };
        token = Some(next);
        assert!(pages <= 64, "every page moves");
    }
}

/// The residual's cap as built (ADR-0245 D7.4): (`QL_SCAN_QUOTA` − 2) ×
/// `QL_RESIDUAL_STEPS_PER_WORK`, the test's own reading of its inputs, not
/// of `QL_PREDICATE_FUEL`, the const it guards. An `IN` of four members
/// over `a[*]` costs about five fuel a number it passes, so a document
/// whose array holds ⌊cap ÷ 6⌋ numbers before its match is served on a
/// `.SCAN` drain, an index drain and its `$key` point, and one of ⌈cap ÷
/// 4⌉ answers `-ERR predicate fuel exhausted` on all three; a drain may
/// first answer pages without it, a `.SCAN` page with no item and a cursor
/// (its leg stopped before the record it could not pay). RESP2 and RESP3.
/// Planted (`ql_fuel_cap_built`), the cap reads its old 2^20 and the long
/// array is served.
#[test]
fn ql_page_fuel() {
    use inf_query::limits::{QL_RESIDUAL_STEPS_PER_WORK, QL_SCAN_QUOTA};
    let quota = u64::from(QL_SCAN_QUOTA.get());
    let cap = (quota - 2) * QL_RESIDUAL_STEPS_PER_WORK.get();
    let doc = |price: u32, numbers: u64| {
        let mut members: Vec<String> = (0..numbers).map(|n| n.to_string()).collect();
        members.push("1001".to_string());
        format!("{{\"price\":{price},\"a\":[{}]}}", members.join(","))
    };
    let server = start("fuel", CELLS);
    let mut want = seed(&server, &[("fuel:ok".to_string(), doc(0, cap / 6))]);
    let filter = "a[*] IN (1001, 1002, 1003, 1004)";
    let statements = |key: &str| {
        [
            format!("SELECT * FROM docs.SCAN WHERE {filter}"),
            format!("SELECT * FROM docs WHERE price >= 0 AND {filter}"),
            format!("SELECT * FROM docs WHERE $key = '{key}' AND {filter}"),
        ]
    };
    let connect = |resp3: bool| {
        let mut c = Conn::open(server.port).expect("connect");
        if resp3 {
            assert!(c.call(&["HELLO", "3"]).starts_with(b"%"));
        }
        assert_eq!(c.call(&["INF.NS", "USE", "docs"]), b"+OK\r\n");
        c
    };
    for resp3 in [false, true] {
        let mut c = connect(resp3);
        for statement in statements("fuel:ok") {
            let served = served_or_refused(&mut c, &statement, &want);
            assert_eq!(
                served,
                Ok(want.clone()),
                "under the cap, served: {statement}, resp3 {resp3}"
            );
        }
    }
    let big = doc(1, cap.div_ceil(4));
    let mut c = connect(false);
    assert_eq!(c.call(&["JSON.SET", "fuel:big", "$", &big]), b"+OK\r\n");
    let mut pair = bulk(b"fuel:big");
    pair.extend_from_slice(&c.call(&["JSON.GET", "fuel:big"]));
    want.push(pair);
    for resp3 in [false, true] {
        let mut c = connect(resp3);
        for statement in statements("fuel:big") {
            let at = format!("{statement}, resp3 {resp3}");
            match served_or_refused(&mut c, &statement, &want) {
                Err(line) => assert_eq!(line, b"-ERR predicate fuel exhausted\r\n", "{at}"),
                Ok(served) => {
                    panic!("a residual past the cap is served: {} pairs, {at}", served.len())
                }
            }
        }
    }
}

/// The lines of an `INF.QL EXPLAIN` bulk, as the test writes them for its own
/// catalog: each line ends `\n`.
fn explained(lines: &[&str]) -> Vec<u8> {
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    bulk(text.as_bytes())
}

/// The sub-row's arity line.
const EXPLAIN_ARITY: &[u8] = b"-ERR wrong number of arguments for 'inf.ql|explain' command\r\n";

/// `INF.QL EXPLAIN '<statement>'` at the binary, two cells: one bulk of the
/// compiled program's lines, the same bytes in RESP2 and RESP3 and with
/// `explain` in lower case, each the literal this test writes for its own
/// catalog (`docs`, `by_price` over `$.price` as `f64`, `by_name` over
/// `$.name` as `string`): a point, its `COUNT(*)`, a range with a residual,
/// a range's `COUNT(*)`, a `LIMIT`, a `begins_with` whose edges no canonical
/// key holds (hex), and `.SCAN`. A refused statement answers its line; argc
/// 2 and 4 the sub-row's arity line; a RESP2 subscriber the guard's line,
/// naming the sub-row. A statement of 8,192 bytes is its text, one of 8,193
/// the size line; an index dropped is the compiler's line; after `MULTI`,
/// no command yet, it answers at once.
#[test]
fn ql_explain() {
    let (server, _) = seeded("explain");
    let mut c = Conn::open(server.port).expect("connect");
    let by_name =
        ["INF.IDX", "CREATE", "by_name", "ON", "docs", "PATH", "$.name", "TYPE", "string"];
    assert_eq!(c.call(&by_name), b"+OK\r\n");
    let begins = "SELECT * FROM docs.by_name WHERE begins_with(name, 'd1')";
    let begins_text = explained(&[
        "ns=16",
        "project=documents",
        "access=index-range index=2 gen=2 type=utf8",
        "lo=incl hex:6431",
        "hi=excl hex:6432",
        "residual=none",
    ]);
    // The index serves on this cell once its backfill ends; until then its
    // state is the compiler's line.
    let deadline = hang::Deadline::hang("the index's first serving");
    loop {
        let reply = c.call(&["INF.QL", "EXPLAIN", begins]);
        if reply == begins_text {
            break;
        }
        let shown = String::from_utf8_lossy(&reply).into_owned();
        assert!(shown.starts_with("-ERR index 'by_name' is "), "not ready, or its text: {shown}");
        assert!(shown.ends_with("; only ready indexes serve queries\r\n"), "{shown}");
        deadline.check(|| format!("by_name never served: {shown}"));
        std::thread::sleep(Duration::from_millis(20));
    }
    let range = |rest: &[&'static str]| {
        let mut lines = vec!["ns=16", "project=documents"];
        lines.extend_from_slice(rest);
        explained(&lines)
    };
    let edges = ["access=index-range index=1 gen=1 type=f64", "lo=incl f64:0.0", "hi=unbounded"];
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "SELECT * FROM docs WHERE $key = 'doc:1'",
            range(&["access=pk-get key=\"doc:1\"", "residual=none"]),
        ),
        (
            "SELECT COUNT(*) FROM docs WHERE $key = 'doc:1'",
            explained(&["ns=16", "project=count", "access=pk-get key=\"doc:1\"", "residual=none"]),
        ),
        (
            "SELECT * FROM docs WHERE price >= 0 AND tags[*] = 'x'",
            range(&[
                edges[0],
                edges[1],
                edges[2],
                "residual:",
                "  cmp op=eq path=$.tags.* const=utf8:\"x\"",
            ]),
        ),
        (
            "SELECT COUNT(*) FROM docs WHERE price >= 0",
            explained(&["ns=16", "project=count", edges[0], edges[1], edges[2], "residual=none"]),
        ),
        (
            "SELECT * FROM docs WHERE price >= 0 LIMIT 3",
            explained(&[
                "ns=16",
                "project=documents",
                "limit=3",
                edges[0],
                edges[1],
                edges[2],
                "residual=none",
            ]),
        ),
        (begins, begins_text.clone()),
        ("SELECT * FROM docs.SCAN", range(&["access=scan", "residual=none"])),
        (
            "SELECT * FROM docs ORDER BY price",
            b"-ERR unsupported: ORDER BY (results follow index-key order)\r\n".to_vec(),
        ),
    ];
    let mut resp3 = Conn::open(server.port).expect("connect");
    assert!(resp3.call(&["HELLO", "3"]).starts_with(b"%"));
    for (statement, want) in &cases {
        let shown = String::from_utf8_lossy(want).into_owned();
        assert_eq!(c.call(&["INF.QL", "EXPLAIN", statement]), *want, "RESP2: {shown}");
        assert_eq!(resp3.call(&["INF.QL", "explain", statement]), *want, "RESP3: {shown}");
    }
    let range_text = range(&[edges[0], edges[1], edges[2], "residual=none"]);
    assert_eq!(c.call(&["INF.QL", "EXPLAIN"]), EXPLAIN_ARITY, "argc 2");
    assert_eq!(c.call(&["INF.QL", "EXPLAIN", RANGE, "AAAA"]), EXPLAIN_ARITY, "argc 4");
    let padded = format!("{RANGE}{}", " ".repeat(8_192 - RANGE.len()));
    assert_eq!(c.call(&["INF.QL", "EXPLAIN", &padded]), range_text, "8,192 bytes");
    let over = format!("{padded} ");
    let size = b"-ERR statement exceeds the size limit\r\n";
    assert_eq!(c.call(&["INF.QL", "EXPLAIN", &over]), size, "8,193 bytes");
    let mut sub = Conn::open(server.port).expect("connect");
    assert!(sub.call(&["SUBSCRIBE", "ch"]).starts_with(b"*3\r\n"));
    let guard = "-ERR Can't execute 'inf.ql|explain': only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE / \
                 PING / QUIT / RESET are allowed in this context\r\n";
    assert_eq!(sub.call(&["INF.QL", "EXPLAIN", RANGE]), guard.as_bytes(), "the guard");
    assert!(c.call(&["MULTI"]).starts_with(b"-ERR unknown command"), "no MULTI yet");
    assert_eq!(c.call(&["INF.QL", "EXPLAIN", RANGE]), range_text, "after MULTI, at once");
    assert_eq!(c.call(&["INF.IDX", "DROP", "by_name", "ON", "docs"]), b"+OK\r\n");
    let dropped = b"-ERR unknown index 'by_name'\r\n";
    assert_eq!(c.call(&["INF.QL", "EXPLAIN", begins]), dropped, "an index dropped");
}

/// The `query_*` lines of `# Tripwires`, in the order `INFO` renders them.
const QUERY_LINES: [&str; 15] = [
    "query_statements",
    "query_pages",
    "query_rejections_text",
    "query_rejections_no_access_path",
    "query_rejections_resolution",
    "query_rejections_cursor",
    "query_rejections_capacity",
    "query_rejections_leg",
    "query_rejections_internal",
    "query_cache_hits",
    "query_cache_misses",
    "query_cache_evictions",
    "query_cache_invalidations",
    "query_fuel_exhaustions",
    "query_legs",
];

/// Every line of [`QUERY_LINES`] on the connection's cell, each present once
/// and in that order, and the cell's statement-cache gauge.
fn query_lines(c: &mut Conn) -> (Vec<u64>, u64) {
    let info = c.call(&["INFO", "tripwires"]);
    let text = String::from_utf8_lossy(&info).into_owned();
    let mut names = Vec::new();
    let mut values = Vec::new();
    for line in text.lines() {
        let Some((name, value)) = line.split_once(':') else { continue };
        if QUERY_LINES.contains(&name) {
            names.push(name);
            values.push(value.trim().parse().expect("a count"));
        }
    }
    assert_eq!(names, QUERY_LINES, "each query_* line once, in its order: {text}");
    (values, tripwire(c, "query_statement_cache_bytes"))
}

/// A fence after a step's calls: a point whose text no call sent, which the
/// cache admits, then `INFO` until the cache's gauge grows past `gauge`, so
/// the lines read were published by a MAINTAIN after every call. The fence is
/// a statement, a page and a miss of its own.
/// Premise: MAINTAIN's stats flush runs every reactor iteration, after that
/// iteration's commands, so `INFO`, sent after the fence's reply, reads a
/// flush that follows every call. The gauge alone does not prove it for a
/// step that admits an entry itself (a new statement, the fuel): a flush
/// before the fence may already read past `gauge`. A flush that runs less
/// often than once an iteration breaks this fence.
fn fenced(c: &mut Conn, fence: usize, gauge: u64) -> (Vec<u64>, u64) {
    let point = format!("SELECT * FROM docs WHERE $key = 'fence:{fence}'");
    assert_eq!(c.call(&["INF.QL", &point]), b"*2\r\n$-1\r\n*0\r\n", "the fence's page");
    let deadline = hang::Deadline::hang("a published fence");
    loop {
        let (lines, now) = query_lines(c);
        if now > gauge {
            return (lines, now);
        }
        deadline.check(|| format!("no MAINTAIN published fence {fence}"));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The `query_*` counters at the binary, one cell, read on the statements'
/// connection, each read after a fence a MAINTAIN published: every line by
/// the literal list, in its order; none goes down; a new statement's page,
/// its repeat a cache hit, `EXPLAIN` of it a hit that moves no statement,
/// page or class line, a refused statement its class, and a `.SCAN` whose
/// residual runs out of fuel over 16,384 zeros (`IN` of 100 members, none
/// equal) its line, the leg's class and `query_fuel_exhaustions`. The
/// plants `inf_canary_ql_cache_counts_unpublished` (the repeat's hit) and
/// `inf_canary_ql_fuel_uncounted` (the fuel line) each leave a line still.
#[test]
fn ql_counters() {
    let server = start("counters", 1);
    let docs: Vec<(String, String)> =
        (0..4).map(|i| (format!("doc:{i}"), format!("{{\"price\":{i}}}"))).collect();
    seed(&server, &docs);
    let mut c = Conn::open(server.port).expect("connect");
    assert_eq!(c.call(&["INF.NS", "CREATE", "fuel"]), b"+OK\r\n");
    assert_eq!(c.call(&["INF.NS", "USE", "fuel"]), b"+OK\r\n");
    let zeros = vec!["0"; 16_384].join(",");
    let doc = format!("{{\"a\":[{zeros}]}}");
    assert_eq!(c.call(&["JSON.SET", "fuel:1", "$", &doc]), b"+OK\r\n");
    let (_, gauge) = query_lines(&mut c);
    let (_, gauge) = fenced(&mut c, 0, gauge);
    let (mut before, mut gauge) = fenced(&mut c, 1, gauge);
    let statement = "SELECT * FROM docs WHERE price >= 0 LIMIT 2";
    let members: Vec<String> = (1001..=1100).map(|n| n.to_string()).collect();
    let fuel = format!("SELECT * FROM fuel.SCAN WHERE a[*] IN ({})", members.join(", "));
    let unknown = "SELECT * FROM nope WHERE price >= 0";
    // Each step's calls, its line, and each line's move with its fence's
    // (a statement, a page, a miss): statements, pages, the seven classes,
    // hits, misses, evictions, invalidations, fuel, legs.
    type Step<'s> = (&'s str, Vec<&'s str>, &'s [u8], [u64; 15]);
    let steps: [Step<'_>; 5] = [
        (
            "a new statement",
            vec!["INF.QL", statement],
            b"*2\r\n",
            moves(2, 2, None, 0, 2, false, 2),
        ),
        ("its repeat", vec!["INF.QL", statement], b"*2\r\n", moves(2, 2, None, 1, 1, false, 2)),
        (
            "EXPLAIN of it",
            vec!["INF.QL", "EXPLAIN", statement],
            b"$",
            moves(1, 1, None, 1, 1, false, 1),
        ),
        (
            "a refusal",
            vec!["INF.QL", unknown],
            b"-ERR unknown namespace",
            moves(2, 1, Some(4), 0, 2, false, 1),
        ),
        (
            "the fuel",
            vec!["INF.QL", &fuel],
            b"-ERR predicate fuel exhausted\r\n",
            moves(2, 1, Some(7), 0, 2, true, 1),
        ),
    ];
    for (fence, (what, argv, starts, mut want)) in (2..).zip(steps) {
        let argv: Vec<&[u8]> = argv.iter().map(|word| word.as_bytes()).collect();
        let (reply, resumed) = drained(&mut c, &argv);
        let shown = String::from_utf8_lossy(&reply).into_owned();
        assert!(reply.starts_with(starts), "{what}: {shown}");
        // A `.SCAN` leg may stop before the record it cannot pay: each page
        // it answers before the line is a page and a cache hit, no statement.
        want[1] += resumed;
        want[9] += resumed;
        let (after, now) = fenced(&mut c, fence, gauge);
        for (index, name) in QUERY_LINES.iter().enumerate() {
            assert!(after[index] >= before[index], "{what}: {name} went down");
            let moved = after[index] - before[index];
            assert_eq!(moved, want[index], "{what}: {name} moves by its own count");
        }
        (before, gauge) = (after, now);
    }
}

/// `argv` sent, and while it answers an empty page with a cursor, sent again
/// with that cursor: the last reply, and the pages before it.
fn drained(c: &mut Conn, argv: &[&[u8]]) -> (Vec<u8>, u64) {
    let mut reply = c.call_bytes(argv);
    let mut resumed = 0;
    let empty = |reply: &[u8]| reply.starts_with(b"*2\r\n$") && reply.ends_with(b"*0\r\n");
    while let Some(token) = Some(&reply).filter(|reply| empty(reply)).and_then(|r| cursor_of(r)) {
        resumed += 1;
        assert!(resumed <= 64, "every page moves");
        let mut again = argv.to_vec();
        again.push(&token);
        reply = c.call_bytes(&again);
    }
    (reply, resumed)
}

/// A step's moves with its fence's, in [`QUERY_LINES`]' order: `statements`,
/// `pages`, one class line at its index, `hits`, `misses`, the fuel and the
/// index and point `legs`: the fence's own, and a `.SCAN`'s none.
fn moves(
    statements: u64,
    pages: u64,
    class: Option<usize>,
    hits: u64,
    misses: u64,
    fuel: bool,
    legs: u64,
) -> [u64; 15] {
    let mut want = [0u64; 15];
    want[0] = statements;
    want[1] = pages;
    if let Some(index) = class {
        want[index] = 1;
    }
    want[9] = hits;
    want[10] = misses;
    want[13] = u64::from(fuel);
    want[14] = legs;
    want
}
