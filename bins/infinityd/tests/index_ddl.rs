#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and stamps, not cell code"
)]
//! `INF.IDX` at the binary, four cells (ADR-0216 D3; the declare
//! half of E4's steel thread): `CREATE` from a client answers `+OK` after
//! the catalog holds the declaration, every cell's `LIST` row reaches
//! `ready` by the cells' own walks and flips, `REBUILD` walks again at a new
//! generation, `DROP` returns the trees' bytes to the baseline, and the
//! command's refusals answer their exact lines. Every clock here ends a hang and decides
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
        if let Some(port) = port
            && Conn::open(port).is_some_and(|mut c| matches!(c.call(&["DBSIZE"]), Reply::Int(_)))
        {
            return Server { child, port };
        }
        deadline.check(|| format!("infinityd never came up: {text}"));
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
    /// RESP3's map, its names and values in turn.
    Map(Vec<Reply>),
}

struct Conn(BufReader<TcpStream>);

impl Conn {
    fn open(port: u16) -> Option<Conn> {
        let s = TcpStream::connect(("127.0.0.1", port)).ok()?;
        s.set_read_timeout(Some(hang::HANG)).ok()?;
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

    #[track_caller]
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
                hang::read_reply(&mut self.0, &mut payload);
                payload.truncate(payload.len() - 2);
                Reply::Bulk(Some(payload))
            }
            "*" => {
                let n: usize = rest.parse().expect("count");
                Reply::Array((0..n).map(|_| self.read()).collect())
            }
            "%" => {
                let pairs: usize = rest.parse().expect("count");
                Reply::Map((0..2 * pairs).map(|_| self.read()).collect())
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

/// One row of `LIST`: `(name, state, cell_state, generation)`.
type Row = (String, String, String, i64);

/// Each cell's element of `LIST`: `(cell, rows, (reclaim entries, chunks))`.
fn cells(reply: &Reply) -> Vec<(i64, Vec<Row>, (i64, i64))> {
    let Reply::Array(cells) = reply else { panic!("LIST is an array: {reply:?}") };
    cells
        .iter()
        .map(|cell| {
            let Reply::Array(parts) = cell else { panic!("a cell's element: {cell:?}") };
            let [Reply::Int(id), Reply::Array(rows), Reply::Array(reclaim)] = parts.as_slice()
            else {
                panic!("a cell is [id, rows, reclaim]: {parts:?}")
            };
            let rows = rows
                .iter()
                .map(|row| {
                    let Reply::Array(fields) = row else { panic!("a row: {row:?}") };
                    let text = |name: &str| match field(fields, name) {
                        Reply::Bulk(Some(v)) => String::from_utf8_lossy(v).into_owned(),
                        other => format!("{other:?}"),
                    };
                    let Reply::Int(generation) = field(fields, "generation") else {
                        panic!("a generation is an integer: {fields:?}")
                    };
                    (text("name"), text("state"), text("cell_state"), *generation)
                })
                .collect();
            let count = |name: &str| match field(reclaim, name) {
                Reply::Int(n) => *n,
                other => panic!("reclaim {name} is an integer: {other:?}"),
            };
            (*id, rows, (count("entries"), count("chunks")))
        })
        .collect()
}

/// The value after the bulk `name` in a flat field array.
fn field<'r>(fields: &'r [Reply], name: &str) -> &'r Reply {
    let at = fields
        .iter()
        .position(|f| f == &Reply::Bulk(Some(name.as_bytes().to_vec())))
        .unwrap_or_else(|| panic!("no {name} in {fields:?}"));
    &fields[at + 1]
}

/// The stop-mark cells of each cell's first row of `LIST`: `served`,
/// `kept`, `parked`, `parked_by`, `mark` and `waiting_log`, as text.
fn first_row_facts(reply: &Reply) -> Vec<String> {
    let Reply::Array(cells) = reply else { panic!("LIST is an array: {reply:?}") };
    cells
        .iter()
        .map(|cell| {
            let Reply::Array(parts) = cell else { panic!("a cell's element: {cell:?}") };
            let Some(Reply::Array(rows)) = parts.get(1) else { panic!("rows: {parts:?}") };
            let Some(Reply::Array(fields)) = rows.first() else { panic!("a row: {rows:?}") };
            let names = ["served", "kept", "parked", "parked_by", "mark", "waiting_log"];
            let text = |name: &str| match field(fields, name) {
                Reply::Bulk(Some(v)) => String::from_utf8_lossy(v).into_owned(),
                Reply::Int(n) => n.to_string(),
                other => format!("{other:?}"),
            };
            names.iter().map(|name| format!("{name}={}", text(name))).collect::<Vec<_>>().join(" ")
        })
        .collect()
}

/// Each cell's rows of `LIST`: `(cell, rows)`.
fn rows(reply: &Reply) -> Vec<(i64, Vec<Row>)> {
    cells(reply).into_iter().map(|(id, rows, _)| (id, rows)).collect()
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
    let deadline = hang::Deadline::hang("the index on every cell");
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
        deadline.check(|| format!("not ready on every cell: {folded:?}"));
        std::thread::sleep(Duration::from_millis(20));
    }
    // A served copy on every cell: its bit set, kept, parked by nothing, no
    // stop mark of its own, its word over a durable log.
    let facts = first_row_facts(&c.call(&["INF.IDX", "LIST"]));
    let served = "served=1 kept=1 parked=- parked_by=-1 mark=0 waiting_log=0";
    assert_eq!(facts, vec![served.to_string(); CELLS], "LIST's stop-mark cells");
}

/// The shapes `docs/compat-matrix.md` declares for `INF.IDX`: `LIST`'s row is
/// its 14 names in their order, each before a bulk string or an integer, and
/// every form's reply is the same in RESP3, where no array becomes a map.
#[test]
fn every_forms_reply_has_its_declared_shape_in_resp2_and_resp3() {
    const BULKS: [&str; 4] = ["name", "state", "cell_state", "parked"];
    const NAMES: [&str; 14] = [
        "name",
        "ns",
        "id",
        "generation",
        "state",
        "cell_state",
        "entries",
        "bytes",
        "served",
        "kept",
        "parked",
        "parked_by",
        "mark",
        "waiting_log",
    ];
    let create = ["INF.IDX", "CREATE", "by_price", "ON", "docs", "PATH", "$.price", "TYPE", "f64"];
    let dir = data_root("shapes");
    let server = start(&dir);
    let mut c = Conn::open(server.port).expect("connect");
    ok(&c.call(&["INF.NS", "CREATE", "docs"]));
    ok(&c.call(&create));
    until(server.port, "the index on every cell", |cells| {
        cells.iter().all(|(_, rows, _)| rows[0].1 == "ready" && rows[0].2 == "ready")
    });
    let resp2 = c.call(&["INF.IDX", "LIST"]);
    assert_eq!(cells(&resp2).len(), CELLS, "an element a cell");
    let Reply::Array(folded) = &resp2 else { panic!("LIST is an array: {resp2:?}") };
    for cell in folded {
        let Reply::Array(parts) = cell else { panic!("a cell's element: {cell:?}") };
        let Reply::Array(rows) = &parts[1] else { panic!("rows: {parts:?}") };
        let Reply::Array(fields) = &rows[0] else { panic!("a row: {rows:?}") };
        let bulk = |name: &str| Reply::Bulk(Some(name.as_bytes().to_vec()));
        let names: Vec<_> = fields.iter().step_by(2).cloned().collect();
        assert_eq!(names, NAMES.map(bulk), "a row's names, in their order");
        for (name, value) in NAMES.iter().zip(fields.iter().skip(1).step_by(2)) {
            let text = matches!(value, Reply::Bulk(Some(_)));
            let integer = matches!(value, Reply::Int(_));
            assert_eq!((text, integer), (BULKS.contains(name), !BULKS.contains(name)), "{name}");
        }
    }
    let hello = c.call(&["HELLO", "3"]);
    assert!(matches!(hello, Reply::Map(_)), "engagement: RESP3 is on: {hello:?}");
    assert_eq!(c.call(&["INF.IDX", "LIST"]), resp2, "LIST in RESP3");
    ok(&c.call(&["INF.IDX", "REBUILD", "by_price", "ON", "docs"]));
    ok(&c.call(&["INF.IDX", "DROP", "by_price", "ON", "docs"]));
    err(&c.call(&["INF.IDX", "DROP", "by_price", "ON", "docs"]), "ERR unknown index");
    ok(&c.call(&create));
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

/// Polls `LIST` on fresh connections until `done` holds of its fold.
fn until(port: u16, what: &str, done: impl Fn(&[(i64, Vec<Row>, (i64, i64))]) -> bool) {
    let deadline = hang::Deadline::hang("the index's state on every cell");
    loop {
        let mut poll = Conn::open(port).expect("connect");
        let folded = cells(&poll.call(&["INF.IDX", "LIST"]));
        assert_eq!(folded.len(), CELLS, "one element a cell: {folded:?}");
        if done(&folded) {
            return;
        }
        deadline.check(|| format!("{what}: {folded:?}"));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `INFO memory`'s node fold of the index trees' bytes.
fn idx_tree_bytes(c: &mut Conn) -> u64 {
    let Reply::Bulk(Some(text)) = c.call(&["INFO", "memory"]) else { panic!("INFO is a bulk") };
    String::from_utf8_lossy(&text)
        .lines()
        .find_map(|line| line.strip_prefix("used_memory_idx_tree:"))
        .and_then(|n| n.trim().parse().ok())
        .expect("used_memory_idx_tree")
}

/// Each cell's `bytes` for its one row of `LIST`, by cell: what that cell's
/// copy of the index holds, attributed where it lives.
fn row_bytes(reply: &Reply) -> Vec<(i64, i64)> {
    let Reply::Array(cells) = reply else { panic!("LIST is an array: {reply:?}") };
    cells
        .iter()
        .map(|cell| {
            let Reply::Array(parts) = cell else { panic!("a cell's element: {cell:?}") };
            let [Reply::Int(id), Reply::Array(rows), _] = parts.as_slice() else {
                panic!("a cell is [id, rows, reclaim]: {parts:?}")
            };
            let Some(Reply::Array(fields)) = rows.first() else { panic!("one row: {rows:?}") };
            let Reply::Int(bytes) = field(fields, "bytes") else { panic!("bytes: {fields:?}") };
            (*id, *bytes)
        })
        .collect()
}

fn ready_everywhere(folded: &[(i64, Vec<Row>, (i64, i64))]) -> bool {
    folded.iter().all(|(_, r, _)| r.len() == 1 && r[0].1 == "ready" && r[0].2 == "ready")
}

fn docs(c: &mut Conn, n: usize) {
    ok(&c.call(&["INF.NS", "CREATE", "docs"]));
    ok(&c.call(&["INF.NS", "USE", "docs"]));
    for i in 0..n {
        let key = format!("doc:{i}");
        ok(&c.call(&["JSON.SET", &key, "$", &format!("{{\"price\":{i}}}")]));
    }
}

/// The lifecycle on the wire: `CREATE` walks to `ready` on every cell, its
/// trees attributed in `INFO` and each cell's copy on that cell's `LIST` row;
/// `REBUILD` moves the generation and walks to `ready` again; `DROP` answers
/// `+OK` once no cell holds the declaration. While a retired tree reclaims
/// its bytes stay attributed, and they go back to the baseline as MAINTAIN
/// frees them, every reclaim queue empty. The name is free at the retirement.
#[test]
fn the_lifecycle_returns_memory_to_its_baseline() {
    let dir = data_root("lifecycle");
    let server = start(&dir);
    let mut c = Conn::open(server.port).expect("connect");
    docs(&mut c, 512);
    let baseline = idx_tree_bytes(&mut c);
    ok(&c.call(&["INF.IDX", "CREATE", "by_price", "ON", "docs", "PATH", "$.price", "TYPE", "f64"]));
    until(server.port, "not ready on every cell", ready_everywhere);
    assert!(idx_tree_bytes(&mut c) > baseline, "the trees are attributed");
    let held = row_bytes(&c.call(&["INF.IDX", "LIST"]));
    assert_eq!(held.len(), 4, "one element a cell: {held:?}");
    assert!(held.iter().all(|&(_, b)| b > 0), "each cell attributes its own copy: {held:?}");
    let generation = |port: u16| {
        let mut c = Conn::open(port).expect("connect");
        let folded = cells(&c.call(&["INF.IDX", "LIST"]));
        folded.iter().map(|(_, r, _)| r[0].3).collect::<Vec<_>>()
    };
    let before = generation(server.port);
    ok(&c.call(&["INF.IDX", "REBUILD", "by_price", "ON", "docs"]));
    let after = generation(server.port);
    assert!(after.iter().zip(&before).all(|(a, b)| a > b), "{before:?} → {after:?}");
    assert!(after.windows(2).all(|w| w[0] == w[1]), "one generation on every cell: {after:?}");
    until(server.port, "not ready again after the rebuild", ready_everywhere);
    ok(&c.call(&["INF.IDX", "DROP", "by_price", "ON", "docs"]));
    let mut poll = Conn::open(server.port).expect("connect");
    let folded = cells(&poll.call(&["INF.IDX", "LIST"]));
    assert!(folded.iter().all(|(_, r, _)| r.is_empty()), "no cell holds it: {folded:?}");
    // `INFO` first, then the fold: the queues only drain after the `DROP`, so
    // chunks still queued at the fold were queued at the `INFO` read too.
    let deadline = hang::Deadline::hang("a reclaim queue");
    loop {
        let bytes = idx_tree_bytes(&mut c);
        let folded = cells(&poll.call(&["INF.IDX", "LIST"]));
        if folded.iter().all(|(_, _, reclaim)| *reclaim == (0, 0)) {
            break;
        }
        assert!(bytes > baseline, "a reclaiming tree's bytes left the attribution: {folded:?}");
        deadline.check(|| "a reclaim queue never emptied".to_owned());
        std::thread::sleep(Duration::from_millis(5));
    }
    let deadline = hang::Deadline::hang("the trees' reclaim");
    while idx_tree_bytes(&mut c) != baseline {
        deadline.check(|| "the trees' bytes never came back to the baseline".to_owned());
        std::thread::sleep(Duration::from_millis(20));
    }
    err(&c.call(&["INF.IDX", "DROP", "by_price", "ON", "docs"]), "ERR unknown index");
    err(&c.call(&["INF.IDX", "REBUILD", "by_price", "ON", "docs"]), "ERR unknown index");
    ok(&c.call(&["INF.IDX", "CREATE", "by_price", "ON", "docs", "PATH", "$.price", "TYPE", "i64"]));
    until(server.port, "the name's new index not ready", ready_everywhere);
}

/// `DROP` and `REBUILD`'s refusals, and a numbered database's, by their
/// exact lines, each before any effect.
#[test]
fn drop_rebuild_and_numbered_database_refusals_answer_their_lines() {
    let dir = data_root("drop-refusals");
    let server = start(&dir);
    let mut c = Conn::open(server.port).expect("connect");
    docs(&mut c, 4);
    let numbered = "ERR indexes on numbered databases are not supported";
    for db in ["db0", "db15"] {
        let create = ["INF.IDX", "CREATE", "a", "ON", db, "PATH", "$.price", "TYPE", "f64"];
        err(&c.call(&create), numbered);
        err(&c.call(&["INF.IDX", "DROP", "a", "ON", db]), numbered);
        err(&c.call(&["INF.IDX", "REBUILD", "a", "ON", db]), numbered);
    }
    err(
        &c.call(&["INF.IDX", "DROP", "a"]),
        "ERR wrong number of arguments for 'inf.idx|drop' command",
    );
    err(
        &c.call(&["INF.IDX", "REBUILD", "a", "ON"]),
        "ERR wrong number of arguments for 'inf.idx|rebuild' command",
    );
    err(&c.call(&["INF.IDX", "DROP", "a", "IN", "docs"]), "ERR syntax error");
    err(&c.call(&["INF.IDX", "DROP", "a", "ON", "nope"]), "ERR unknown namespace");
    err(&c.call(&["INF.IDX", "DROP", "a", "ON", "docs"]), "ERR unknown index");
    err(&c.call(&["INF.IDX", "REBUILD", "a", "ON", "docs"]), "ERR unknown index");
    err(&c.call(&["INF.IDX", "DROP", "a b", "ON", "docs"]), "ERR invalid index name");
    let folded = cells(&c.call(&["INF.IDX", "LIST"]));
    assert!(folded.iter().all(|(_, r, _)| r.is_empty()), "nothing declared: {folded:?}");
}
