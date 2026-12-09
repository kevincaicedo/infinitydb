#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and stamps, not cell code"
)]
//! `INF.IDX` at the binary, four cells (DRR M4.5-S10-ddl §6; the declare
//! half of E4's steel thread): `CREATE` from a client answers `+OK` after
//! the catalog holds the declaration, every cell's `LIST` row reaches
//! `ready` by the cells' own walks and flips, and the command's refusals
//! answer their exact lines. Every clock here ends a hang and decides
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

const CELLS: usize = 4;

fn unique() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn data_root(tag: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-index-ddl")
        .join(format!("{tag}-{}-{}", std::process::id(), unique()));
    let _ = std::fs::remove_dir_all(&root);
    root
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

fn start(dir: &Path) -> Server {
    std::fs::create_dir_all(dir).expect("data dir");
    let stderr = dir.join(format!("stderr-{}", unique()));
    let mut child = NodeBinary::built()
        .command()
        .args(["--port", "0", "--cells", &CELLS.to_string(), "--data-dir"])
        .arg(dir)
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
            && Conn::open(port).is_some_and(|mut c| matches!(c.call(&["DBSIZE"]), Reply::Int(_)))
        {
            return Server { child, port };
        }
        assert!(Instant::now() < deadline, "infinityd never came up: {text}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A reply, read whole.
#[derive(Debug, Clone, PartialEq)]
enum Reply {
    Simple(String),
    Error(String),
    Int(i64),
    Bulk(Option<Vec<u8>>),
    Array(Vec<Reply>),
}

struct Conn(BufReader<TcpStream>);

impl Conn {
    fn open(port: u16) -> Option<Conn> {
        let s = TcpStream::connect(("127.0.0.1", port)).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(60))).ok()?;
        Some(Conn(BufReader::new(s)))
    }

    fn call(&mut self, parts: &[&str]) -> Reply {
        let mut wire = format!("*{}\r\n", parts.len()).into_bytes();
        for p in parts {
            wire.extend_from_slice(format!("${}\r\n{p}\r\n", p.len()).as_bytes());
        }
        self.0.get_mut().write_all(&wire).expect("write");
        self.read()
    }

    fn read(&mut self) -> Reply {
        let mut line = String::new();
        self.0.read_line(&mut line).expect("read");
        let line = line.trim_end_matches("\r\n");
        let (tag, rest) = line.split_at(1);
        match tag {
            "+" => Reply::Simple(rest.to_owned()),
            "-" => Reply::Error(rest.to_owned()),
            ":" => Reply::Int(rest.parse().expect("int")),
            "$" => {
                let len: i64 = rest.parse().expect("len");
                if len < 0 {
                    return Reply::Bulk(None);
                }
                let mut payload = vec![0u8; usize::try_from(len).expect("len") + 2];
                self.0.read_exact(&mut payload).expect("bulk");
                payload.truncate(payload.len() - 2);
                Reply::Bulk(Some(payload))
            }
            "*" => {
                let n: usize = rest.parse().expect("count");
                Reply::Array((0..n).map(|_| self.read()).collect())
            }
            other => panic!("unexpected reply tag {other}: {line}"),
        }
    }
}

fn ok(reply: &Reply) {
    assert_eq!(reply, &Reply::Simple("OK".into()));
}

fn err(reply: &Reply, want: &str) {
    assert_eq!(reply, &Reply::Error(want.into()), "the exact refusal line");
}

/// One row of `LIST`: `(name, state, cell_state)`.
type Row = (String, String, String);

/// Each cell's rows of `LIST`: `(cell, rows)`.
fn rows(reply: &Reply) -> Vec<(i64, Vec<Row>)> {
    let Reply::Array(cells) = reply else { panic!("LIST is an array: {reply:?}") };
    cells
        .iter()
        .map(|cell| {
            let Reply::Array(pair) = cell else { panic!("a cell's element: {cell:?}") };
            let [Reply::Int(id), Reply::Array(rows)] = pair.as_slice() else {
                panic!("a cell is [id, rows]: {pair:?}")
            };
            let rows = rows
                .iter()
                .map(|row| {
                    let Reply::Array(fields) = row else { panic!("a row: {row:?}") };
                    let field = |name: &str| {
                        let at = fields
                            .iter()
                            .position(|f| f == &Reply::Bulk(Some(name.as_bytes().to_vec())))
                            .unwrap_or_else(|| panic!("no {name} in {fields:?}"));
                        match &fields[at + 1] {
                            Reply::Bulk(Some(v)) => String::from_utf8_lossy(v).into_owned(),
                            other => format!("{other:?}"),
                        }
                    };
                    (field("name"), field("state"), field("cell_state"))
                })
                .collect();
            (*id, rows)
        })
        .collect()
}

/// `CREATE` from a client reaches `ready` on every cell: the declaration is
/// the catalog's before `+OK`, each cell walks its documents, flips, and
/// `LIST` folds every cell's row, from any cell the connection lands on.
#[test]
fn create_reaches_ready_on_every_cell_and_list_folds_them() {
    let dir = data_root("ready");
    let server = start(&dir);
    let mut c = Conn::open(server.port).expect("connect");
    ok(&c.call(&["INF.NS", "CREATE", "docs"]));
    ok(&c.call(&["INF.NS", "USE", "docs"]));
    for i in 0..64 {
        let key = format!("doc:{i}");
        ok(&c.call(&["JSON.SET", &key, "$", &format!("{{\"price\":{i}}}")]));
    }
    ok(&c.call(&["INF.IDX", "CREATE", "by_price", "ON", "docs", "PATH", "$.price", "TYPE", "f64"]));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        // A fresh connection each poll: the listener spreads them across
        // the cells, and each answers the node's fold.
        let mut poll = Conn::open(server.port).expect("connect");
        let folded = rows(&poll.call(&["INF.IDX", "LIST"]));
        assert_eq!(folded.len(), CELLS, "one element a cell: {folded:?}");
        let ids: Vec<i64> = folded.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, (0..CELLS as i64).collect::<Vec<_>>(), "in cell order");
        for (_, cell_rows) in &folded {
            assert_eq!(cell_rows.len(), 1, "every cell holds the declaration: {folded:?}");
            assert_eq!(cell_rows[0].0, "by_price");
        }
        if folded.iter().all(|(_, r)| r[0].1 == "ready" && r[0].2 == "ready") {
            break;
        }
        assert!(Instant::now() < deadline, "not ready on every cell: {folded:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The refusals of `CREATE`, each before any effect: its exact line, and
/// `LIST` unchanged after them.
#[test]
fn create_refusals_answer_their_lines_and_change_nothing() {
    let dir = data_root("refusals");
    let server = start(&dir);
    let mut c = Conn::open(server.port).expect("connect");
    ok(&c.call(&["INF.NS", "CREATE", "docs"]));
    let create = |c: &mut Conn, name: &str, ns: &str, path: &str, ty: &str| {
        c.call(&["INF.IDX", "CREATE", name, "ON", ns, "PATH", path, "TYPE", ty])
    };
    err(&c.call(&["INF.IDX"]), "ERR wrong number of arguments for 'inf.idx' command");
    err(
        &c.call(&["INF.IDX", "CREATE", "a"]),
        "ERR wrong number of arguments for 'inf.idx|create' command",
    );
    err(&create(&mut c, "a", "nope", "$.p", "f64"), "ERR unknown namespace");
    err(&create(&mut c, "a", "docs", "$..p", "f64"), "ERR invalid index path");
    err(
        &create(&mut c, "a", "docs", "$.p", "u64"),
        "ERR unknown index type (expected string, i64, f64 or bool)",
    );
    err(&create(&mut c, "scan", "docs", "$.p", "f64"), "ERR invalid index name");
    err(&create(&mut c, "a b", "docs", "$.p", "f64"), "ERR invalid index name");
    let rows_before = rows(&c.call(&["INF.IDX", "LIST"]));
    assert!(rows_before.iter().all(|(_, r)| r.is_empty()), "nothing declared: {rows_before:?}");
    ok(&create(&mut c, "a", "docs", "$.p", "i64"));
    err(&create(&mut c, "a", "docs", "$.q", "i64"), "ERR index name exists");
    let folded = rows(&c.call(&["INF.IDX", "LIST"]));
    assert!(folded.iter().all(|(_, r)| r.len() == 1), "one declaration a cell: {folded:?}");
}
