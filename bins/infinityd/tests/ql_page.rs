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
//! server's default 100 items. Every clock here ends a hang and decides
//! nothing (ADR-0200 D7).
#![cfg(target_os = "linux")]

#[path = "support/node.rs"]
mod node;

use node::{Node, NodeBinary};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const CELLS: usize = 2;
const DOCS: usize = 250;
const PAGE_ITEMS: usize = 100;
const RANGE: &str = "SELECT * FROM docs WHERE price >= 0";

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

fn start(tag: &str) -> Server {
    let dir: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-ql-page")
        .join(format!("{tag}-{}-{}", std::process::id(), unique()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("data dir");
    let stderr = dir.join("stderr");
    let mut child = NodeBinary::built()
        .command()
        .args(["--port", "0", "--cells", &CELLS.to_string(), "--data-dir"])
        .arg(&dir)
        .args(["--device-probe", "off"])
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")))
        .spawn()
        .expect("spawn infinityd");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let text = std::fs::read_to_string(&stderr).unwrap_or_default();
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("infinityd exited {status} before serving: {text}");
        }
        let port = text
            .lines()
            .find_map(|line| line.strip_prefix("infinityd: listening on "))
            .and_then(|port| port.trim().parse().ok());
        if let Some(port) = port
            && Conn::open(port).is_some_and(|mut c| c.call(&["DBSIZE"]).starts_with(b":"))
        {
            return Server { child, port };
        }
        assert!(Instant::now() < deadline, "infinityd never came up: {text}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A connection that reads each reply's bytes whole, as they came.
struct Conn(BufReader<TcpStream>);

impl Conn {
    fn open(port: u16) -> Option<Conn> {
        let s = TcpStream::connect(("127.0.0.1", port)).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(60))).ok()?;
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
    fn read(&mut self, out: &mut Vec<u8>) {
        let mut line = Vec::new();
        self.0.read_until(b'\n', &mut line).expect("read");
        out.extend_from_slice(&line);
        let text = String::from_utf8_lossy(&line[1..line.len() - 2]).into_owned();
        match line[0] {
            b'+' | b'-' | b':' | b'_' | b'#' | b',' => {}
            b'$' => {
                let len: i64 = text.parse().expect("len");
                if len >= 0 {
                    let mut payload = vec![0u8; usize::try_from(len).expect("len") + 2];
                    self.0.read_exact(&mut payload).expect("bulk");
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
    let server = start(tag);
    let mut c = Conn::open(server.port).expect("connect");
    assert_eq!(c.call(&["INF.NS", "CREATE", "docs"]), b"+OK\r\n");
    assert_eq!(c.call(&["INF.NS", "USE", "docs"]), b"+OK\r\n");
    for i in 0..DOCS {
        let doc = format!("{{\"price\":{i},\"name\":\"d{i}\",\"tags\":[1,\"x\",null]}}");
        c.send(&[b"JSON.SET", format!("doc:{i}").as_bytes(), b"$", doc.as_bytes()]);
    }
    for _ in 0..DOCS {
        let mut reply = Vec::new();
        c.read(&mut reply);
        assert_eq!(reply, b"+OK\r\n");
    }
    let create = ["INF.IDX", "CREATE", "by_price", "ON", "docs", "PATH", "$.price", "TYPE", "f64"];
    assert_eq!(c.call(&create), b"+OK\r\n");
    let pairs = (0..DOCS)
        .map(|i| {
            let key = format!("doc:{i}");
            let mut pair = bulk(key.as_bytes());
            pair.extend_from_slice(&c.call(&["JSON.GET", &key]));
            pair
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let reply = c.call(&["INF.QL", RANGE]);
        if reply.starts_with(b"*2\r\n") {
            return (server, pairs);
        }
        assert!(Instant::now() < deadline, "the index never served: {reply:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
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

/// §1.5's error lines a client reaches here, byte for byte, each before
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
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let stale = c.call_bytes(&[b"INF.QL", RANGE.as_bytes(), &token]);
        if stale == b"-ERR stale query, re-issue the statement\r\n" {
            break;
        }
        assert!(Instant::now() < deadline, "never stale: {:?}", String::from_utf8_lossy(&stale));
        std::thread::sleep(Duration::from_millis(20));
    }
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
