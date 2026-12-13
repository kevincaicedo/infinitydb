//! JSONPath filters at the binary, four cells: one predicate engine behind
//! both surfaces (ADR-0246 D3), and a write through a filter that survives a
//! restart (ADR-0246 D1).
//!
//! The corpus is a model of filters, printed three ways: as a JSONPath filter
//! (`JSON.GET arr '$[?(f)]'` over an array of documents), as an `INF.QL`
//! statement's `WHERE` (`SELECT * FROM ns.SCAN WHERE f'` over each document
//! stored as its own key), and evaluated by this file's reference over
//! `serde_json` values. The reference shares no code with the engine: it walks
//! the model's own segments over `serde_json::Value` and compares numbers,
//! strings and booleans with its own code, so a verdict the engine gets wrong
//! cannot vanish into it; the wire legs share the predicate VM, which is the
//! claim under test. Each case's verdict set (the documents selected) is one
//! on all three, and each case selects one document and rejects another.
//! Before the verdicts, each filter and its statement twin compile to equal
//! program bytes. A filter testing `@` alone has no statement twin (a
//! statement path needs a first segment) and runs two ways.
//!
//! Every clock here ends a hang and decides nothing (ADR-0200 D7).
#![cfg(target_os = "linux")]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines, a data directory and entry meters, not cell code"
)]
#![allow(
    clippy::disallowed_types,
    reason = "test target: the node's stderr file, not cell code (ADR-0144 D5)"
)]

#[path = "support/node.rs"]
mod node;

use node::{Node, NodeBinary};
use serde_json::Value;
use std::cmp::Ordering;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

const CELLS: usize = 4;
const BOUND: Duration = Duration::from_secs(60);
const FUEL_REFUSED: &[u8] = b"-ERR predicate fuel exhausted\r\n";

/// `INFO stats`' count of commands a filter test's spent fuel refused, and
/// of those a spent meter refused, each a cell's own.
const FUEL_REFUSED_COUNTER: &str = "json_path_filter_fuel_refused_cell:";
const WALKS_REFUSED_COUNTER: &str = "json_path_walks_refused_cell:";

// ---------------------------------------------------------------------
// The filter model and its three readers.

#[derive(Clone, Copy, Debug)]
enum Seg {
    Name(&'static str),
    Index(u32),
    /// `[*]` on both surfaces.
    Star,
    /// `.*` in JSONPath, `[*]` in a statement.
    DotStar,
}

#[derive(Clone, Copy, Debug)]
enum Lit {
    Int(i64),
    Float(f64),
    Str(&'static str),
    Bool(bool),
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Debug)]
enum Expr {
    Has(Vec<Seg>),
    Cmp(Vec<Seg>, Op, Lit),
    /// The literal first: `10 < @.p`, read as `@.p > 10`.
    Mirror(Lit, Op, Vec<Seg>),
    Not(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
}

fn path(segs: &[Seg]) -> Vec<Seg> {
    segs.to_vec()
}

fn cmp(segs: &[Seg], op: Op, lit: Lit) -> Expr {
    Expr::Cmp(path(segs), op, lit)
}

fn not(expr: Expr) -> Expr {
    Expr::Not(Box::new(expr))
}

impl Op {
    fn jsonpath(self) -> &'static str {
        match self {
            Op::Eq => "==",
            Op::Ne => "!=",
            Op::Lt => "<",
            Op::Le => "<=",
            Op::Gt => ">",
            Op::Ge => ">=",
        }
    }

    fn statement(self) -> &'static str {
        match self {
            Op::Eq => "=",
            other => other.jsonpath(),
        }
    }

    /// `lit op path` as `path op' lit`.
    fn mirrored(self) -> Op {
        match self {
            Op::Lt => Op::Gt,
            Op::Le => Op::Ge,
            Op::Gt => Op::Lt,
            Op::Ge => Op::Le,
            same @ (Op::Eq | Op::Ne) => same,
        }
    }

    fn holds(self, ordering: Ordering) -> bool {
        match self {
            Op::Eq => ordering == Ordering::Equal,
            Op::Ne => ordering != Ordering::Equal,
            Op::Lt => ordering == Ordering::Less,
            Op::Le => ordering != Ordering::Greater,
            Op::Gt => ordering == Ordering::Greater,
            Op::Ge => ordering != Ordering::Less,
        }
    }
}

fn lit_text(lit: Lit) -> String {
    match lit {
        Lit::Int(value) => value.to_string(),
        Lit::Float(value) => format!("{value:?}"),
        Lit::Str(text) => format!("'{text}'"),
        Lit::Bool(value) => value.to_string(),
    }
}

fn jsonpath_path(segs: &[Seg]) -> String {
    let mut out = String::from("@");
    for seg in segs {
        match seg {
            Seg::Name(name) => out.push_str(&format!(".{name}")),
            Seg::Index(i) => out.push_str(&format!("[{i}]")),
            Seg::Star => out.push_str("[*]"),
            Seg::DotStar => out.push_str(".*"),
        }
    }
    out
}

fn statement_path(segs: &[Seg]) -> Option<String> {
    let mut out = String::new();
    for (at, seg) in segs.iter().enumerate() {
        match seg {
            Seg::Name(name) if at == 0 => out.push_str(name),
            Seg::Name(name) => out.push_str(&format!(".{name}")),
            Seg::Index(i) => out.push_str(&format!("[{i}]")),
            Seg::Star | Seg::DotStar => out.push_str("[*]"),
        }
    }
    (!out.is_empty()).then_some(out)
}

fn jsonpath(expr: &Expr) -> String {
    match expr {
        Expr::Has(segs) => jsonpath_path(segs),
        Expr::Cmp(segs, op, lit) => {
            format!("{} {} {}", jsonpath_path(segs), op.jsonpath(), lit_text(*lit))
        }
        Expr::Mirror(lit, op, segs) => {
            format!("{} {} {}", lit_text(*lit), op.jsonpath(), jsonpath_path(segs))
        }
        Expr::Not(inner) => format!("!({})", jsonpath(inner)),
        Expr::And(all) => {
            format!("({})", all.iter().map(jsonpath).collect::<Vec<_>>().join(" && "))
        }
        Expr::Or(any) => format!("({})", any.iter().map(jsonpath).collect::<Vec<_>>().join(" || ")),
    }
}

/// The statement twin's `WHERE`, or `None` when a path tests `@` alone.
fn statement(expr: &Expr) -> Option<String> {
    let joined = |parts: &[Expr], word: &str| -> Option<String> {
        let texts: Option<Vec<String>> = parts.iter().map(statement).collect();
        Some(format!("({})", texts?.join(word)))
    };
    Some(match expr {
        Expr::Has(segs) => format!("exists({})", statement_path(segs)?),
        Expr::Cmp(segs, op, lit) => {
            format!("{} {} {}", statement_path(segs)?, op.statement(), lit_text(*lit))
        }
        Expr::Mirror(lit, op, segs) => {
            format!("{} {} {}", statement_path(segs)?, op.mirrored().statement(), lit_text(*lit))
        }
        Expr::Not(inner) => format!("NOT ({})", statement(inner)?),
        Expr::And(all) => joined(all, " AND ")?,
        Expr::Or(any) => joined(any, " OR ")?,
    })
}

/// The values `segs` selects under `value`: the model's own walk.
fn resolve<'v>(value: &'v Value, segs: &[Seg]) -> Vec<&'v Value> {
    let mut current = vec![value];
    for seg in segs {
        let mut next = Vec::new();
        for node in current {
            match (seg, node) {
                (Seg::Name(name), Value::Object(map)) => next.extend(map.get(*name)),
                (Seg::Index(i), Value::Array(items)) => {
                    next.extend(usize::try_from(*i).ok().and_then(|i| items.get(i)));
                }
                (Seg::Star | Seg::DotStar, Value::Object(map)) => next.extend(map.values()),
                (Seg::Star | Seg::DotStar, Value::Array(items)) => next.extend(items.iter()),
                _ => {}
            }
        }
        current = next;
    }
    current
}

/// An i64 against a finite f64, exactly: the integer parts compared as
/// i128, then the fraction.
fn int_versus_float(a: i64, b: f64) -> Ordering {
    if b >= 9_223_372_036_854_775_808.0 {
        return Ordering::Less;
    }
    if b < -9_223_372_036_854_775_808.0 {
        return Ordering::Greater;
    }
    let whole = b.trunc();
    let whole_int = whole as i64;
    match i128::from(a).cmp(&i128::from(whole_int)) {
        Ordering::Equal => 0.0f64.partial_cmp(&(b - whole)).expect("finite"),
        unequal => unequal,
    }
}

/// How a value orders against a literal, `None` across types.
fn relation(value: &Value, lit: Lit) -> Option<Ordering> {
    match (value, lit) {
        (Value::Number(n), Lit::Int(c)) => Some(match n.as_i64() {
            Some(v) => v.cmp(&c),
            None => int_versus_float(c, n.as_f64().expect("a finite number")).reverse(),
        }),
        (Value::Number(n), Lit::Float(c)) => Some(match n.as_i64() {
            Some(v) => int_versus_float(v, c),
            None => n.as_f64().expect("a finite number").partial_cmp(&c).expect("finite"),
        }),
        (Value::String(v), Lit::Str(c)) => Some(v.as_bytes().cmp(c.as_bytes())),
        (Value::Bool(v), Lit::Bool(c)) => Some(v.cmp(&c)),
        _ => None,
    }
}

/// The reference verdict: a comparison holds when any selected value
/// compares true; nothing selected, or another type, compares false.
fn holds(expr: &Expr, doc: &Value) -> bool {
    match expr {
        Expr::Has(segs) => !resolve(doc, segs).is_empty(),
        Expr::Cmp(segs, op, lit) => resolve(doc, segs)
            .into_iter()
            .any(|value| relation(value, *lit).is_some_and(|ordering| op.holds(ordering))),
        Expr::Mirror(lit, op, segs) => holds(&Expr::Cmp(segs.clone(), op.mirrored(), *lit), doc),
        Expr::Not(inner) => !holds(inner, doc),
        Expr::And(all) => all.iter().all(|e| holds(e, doc)),
        Expr::Or(any) => any.iter().any(|e| holds(e, doc)),
    }
}

// ---------------------------------------------------------------------
// The corpus.

const DOCS: &[&str] = &[
    r#"{"price":5,"n":"a","t":["x","y"],"q":{"r":1}}"#,
    r#"{"price":12,"n":"b","t":["z"],"q":{"r":"1"}}"#,
    r#"{"price":10,"n":"c","t":[],"q":null}"#,
    r#"{"price":10.5,"n":"d","t":[1,2],"q":{"r":true}}"#,
    r#"{"price":"10","n":"e","flag":true}"#,
    r#"{"price":null,"n":"f","t":["x"]}"#,
    r#"{"n":"g","q":{"r":[1,2,3]}}"#,
    r#"{"price":-0.0,"n":"h","flag":false}"#,
    r#"{"price":9007199254740993,"n":"i"}"#,
    r#"{"price":9007199254740992.0,"n":"j"}"#,
    r#"[1,2,3]"#,
    r#"7"#,
    r#""s""#,
    r#"{"price":12,"n":"k","t":["x","z"]}"#,
];

fn corpus() -> Vec<Expr> {
    use Seg::{DotStar, Index, Name, Star};
    let price = [Name("price")];
    let t_any = [Name("t"), Star];
    vec![
        // A child at equality under `<` (`c`, 10): the least case at which a
        // second evaluator judging `<` as `<=` reads apart.
        cmp(&price, Op::Lt, Lit::Int(10)),
        cmp(&price, Op::Le, Lit::Int(10)),
        cmp(&price, Op::Gt, Lit::Int(10)),
        cmp(&price, Op::Ge, Lit::Float(10.5)),
        cmp(&price, Op::Eq, Lit::Int(10)),
        cmp(&price, Op::Eq, Lit::Float(10.0)),
        cmp(&price, Op::Ne, Lit::Int(10)),
        cmp(&price, Op::Eq, Lit::Str("10")),
        cmp(&price, Op::Eq, Lit::Float(-0.0)),
        cmp(&price, Op::Eq, Lit::Int(9_007_199_254_740_993)),
        cmp(&price, Op::Gt, Lit::Int(9_007_199_254_740_992)),
        cmp(&price, Op::Ge, Lit::Float(9_007_199_254_740_992.0)),
        // Literal first, every comparison, each at equality (10), so a
        // mirrored arm that swaps strictness reads apart.
        Expr::Mirror(Lit::Int(10), Op::Lt, path(&price)),
        Expr::Mirror(Lit::Float(10.0), Op::Ge, path(&price)),
        Expr::Mirror(Lit::Int(10), Op::Gt, path(&price)),
        Expr::Mirror(Lit::Int(10), Op::Le, path(&price)),
        Expr::Mirror(Lit::Int(10), Op::Eq, path(&price)),
        Expr::Mirror(Lit::Int(10), Op::Ne, path(&price)),
        cmp(&[Name("n")], Op::Ge, Lit::Str("f")),
        cmp(&t_any, Op::Eq, Lit::Str("x")),
        cmp(&t_any, Op::Ne, Lit::Str("x")),
        cmp(&[Name("t"), Index(0)], Op::Eq, Lit::Str("x")),
        cmp(&[Name("t"), Index(1)], Op::Lt, Lit::Int(3)),
        Expr::Has(path(&[Name("t")])),
        Expr::Has(path(&[Name("q"), DotStar])),
        cmp(&[Name("q"), Name("r")], Op::Eq, Lit::Int(1)),
        cmp(&[Name("q"), Name("r"), Star], Op::Ge, Lit::Int(3)),
        cmp(&[Name("q"), DotStar], Op::Eq, Lit::Bool(true)),
        cmp(&[Name("flag")], Op::Eq, Lit::Bool(false)),
        cmp(&[Name("flag")], Op::Lt, Lit::Bool(true)),
        cmp(&[Index(1)], Op::Eq, Lit::Int(2)),
        cmp(&[Star], Op::Gt, Lit::Int(2)),
        not(cmp(&price, Op::Gt, Lit::Int(10))),
        not(Expr::Has(path(&price))),
        not(not(cmp(&price, Op::Lt, Lit::Int(10)))),
        Expr::And(vec![cmp(&price, Op::Gt, Lit::Int(1)), cmp(&t_any, Op::Eq, Lit::Str("x"))]),
        Expr::Or(vec![
            cmp(&[Name("n")], Op::Eq, Lit::Str("a")),
            cmp(&[Name("n")], Op::Eq, Lit::Str("g")),
            cmp(&price, Op::Eq, Lit::Int(12)),
        ]),
        Expr::And(vec![
            Expr::Or(vec![cmp(&price, Op::Lt, Lit::Int(6)), Expr::Has(path(&[Name("flag")]))]),
            not(cmp(&[Name("flag")], Op::Eq, Lit::Bool(true))),
        ]),
        // `@` alone: no statement twin, two ways.
        cmp(&[], Op::Eq, Lit::Int(7)),
        cmp(&[], Op::Ge, Lit::Str("s")),
        Expr::Or(vec![cmp(&[], Op::Gt, Lit::Int(1)), cmp(&[Index(0)], Op::Eq, Lit::Int(1))]),
    ]
}

fn documents() -> Vec<Value> {
    let docs: Vec<Value> =
        DOCS.iter().map(|text| serde_json::from_str(text).expect("a corpus document")).collect();
    for (at, doc) in docs.iter().enumerate() {
        assert!(!docs[..at].iter().any(|seen| same(seen, doc)), "document {at} is not distinct");
    }
    docs
}

/// Two values alike, numbers by their value: a reply's `10.0` may print as
/// `10`, and reads back as the document it is.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter().zip(y).all(|((xk, xv), (yk, yv))| xk == yk && same(xv, yv))
        }
        (x, y) => x == y,
    }
}

/// The reference's verdict set for `expr`, engaged: one selected, one not.
fn reference(expr: &Expr, docs: &[Value]) -> Vec<usize> {
    let selected: Vec<usize> = (0..docs.len()).filter(|&i| holds(expr, &docs[i])).collect();
    let text = jsonpath(expr);
    assert!(!selected.is_empty(), "{text}: the case selects nothing");
    assert!(selected.len() < docs.len(), "{text}: the case rejects nothing");
    selected
}

// ---------------------------------------------------------------------
// Each filter and its statement twin compile to one program.

struct OneNamespace;

impl inf_query::partiql::CatalogView for OneNamespace {
    fn resolve_ns(&self, name: &[u8]) -> Option<inf_store::NsId> {
        (name == b"docs").then_some(inf_store::NsId(16))
    }

    fn index_by_name(&self, _: inf_store::NsId, _: &[u8]) -> Option<&inf_store::IndexSpec> {
        None
    }

    fn indexes(&self, _: inf_store::NsId) -> impl Iterator<Item = &inf_store::IndexSpec> {
        std::iter::empty()
    }

    fn catalog_epoch(&self) -> u64 {
        1
    }
}

/// The filter's program, as `JSON.*` builds it.
fn filter_program(filter: &str) -> Vec<u8> {
    let text = format!("$[?({filter})]");
    let compiled = inf_doc::path::compile_filtered(text.as_bytes(), text.len())
        .unwrap_or_else(|e| panic!("{text}: {e}"));
    let inf_doc::path::CompiledPath::Filtered(path) = compiled else {
        panic!("{text}: no filter read");
    };
    let vms = inf_query::filter::VmFilters::compile(&path).unwrap_or_else(|e| panic!("{e:?}"));
    vms.program(0).expect("one filter").as_bytes().to_vec()
}

/// The statement's residual program, as `INF.QL` builds it.
fn statement_program(condition: &str) -> Vec<u8> {
    let text = format!("SELECT * FROM docs.SCAN WHERE {condition}");
    let compiled = inf_query::partiql::compile(text.as_bytes(), &OneNamespace)
        .unwrap_or_else(|e| panic!("{text}: {e}"));
    compiled.vm.expect("a .SCAN WHERE is a residual").program().as_bytes().to_vec()
}

#[test]
fn each_filter_and_its_statement_twin_encode_alike() {
    let mut twins = 0;
    for expr in corpus() {
        let Some(condition) = statement(&expr) else { continue };
        let filter = jsonpath(&expr);
        assert_eq!(filter_program(&filter), statement_program(&condition), "{filter}");
        twins += 1;
    }
    assert!(twins >= 30, "{twins} twins compared");
}

// ---------------------------------------------------------------------
// The node and its connections.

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

fn dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("e2e-json-filter")
        .join(format!("{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("data dir");
    dir
}

impl Server {
    fn start(dir: &Path) -> Server {
        let stderr = dir.join("stderr");
        let child = NodeBinary::built()
            .command()
            .args(["--port", "0", "--cells", &CELLS.to_string()])
            .args(["--accept-handoff", "on", "--device-probe", "off", "--data-dir"])
            .arg(dir.join("data"))
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")))
            .spawn()
            .expect("spawn infinityd");
        let mut server = Server { child, port: 0 };
        let deadline = Instant::now() + BOUND;
        loop {
            let text = std::fs::read_to_string(&stderr).unwrap_or_default();
            if let Some(status) = server.child.try_wait().expect("try_wait") {
                panic!("infinityd exited during boot: {status} — {text}");
            }
            if let Some(port) = text
                .lines()
                .find_map(|line| line.strip_prefix("infinityd: listening on "))
                .and_then(|port| port.trim().parse().ok())
                && text.contains("control: recovery complete")
            {
                server.port = port;
                return server;
            }
            assert!(Instant::now() < deadline, "infinityd never came up: {text}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The counter `name` of each cell's `INFO`, summed. The counter is the
    /// cell's own, so one connection is read on each cell; 64 tries a cell
    /// reach it.
    fn cells_summed(&self, name: &str) -> u64 {
        let mut counts = [None; CELLS];
        for _ in 0..64 * CELLS {
            let (bytes, reply) = self.connect().parsed(&[b"INFO"]);
            let Resp::Bulk(Some(text)) = reply else { panic!("INFO: {}", shown(&bytes)) };
            let text = String::from_utf8(text).expect("INFO is text");
            let field = |name: &str| {
                text.lines().find_map(|line| line.strip_prefix(name)?.trim().parse::<u64>().ok())
            };
            let cell = usize::try_from(field("cell:").expect("INFO names its cell")).expect("cell");
            counts[cell] = Some(field(name).unwrap_or_else(|| panic!("INFO has no {name}")));
            if counts.iter().all(Option::is_some) {
                return counts.into_iter().flatten().sum();
            }
        }
        panic!("{} connections left a cell unreached: {counts:?}", 64 * CELLS);
    }

    fn connect(&self) -> Client {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        stream.set_nodelay(true).expect("nodelay");
        Client { stream, buffered: Vec::new() }
    }
}

struct Client {
    stream: TcpStream,
    buffered: Vec<u8>,
}

/// One RESP2 reply, parsed.
#[derive(Debug, PartialEq)]
enum Resp {
    Line(Vec<u8>),
    Bulk(Option<Vec<u8>>),
    Array(Vec<Resp>),
}

impl Client {
    fn fill(&mut self, count: usize, deadline: Instant) {
        let mut chunk = vec![0u8; 1 << 16];
        while self.buffered.len() < count {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the hang bound passed with no reply");
            self.stream.set_read_timeout(Some(left)).expect("timeout");
            match self.stream.read(&mut chunk) {
                Ok(0) => panic!("the node closed the connection"),
                Ok(n) => self.buffered.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => panic!("read: {e}"),
            }
        }
    }

    fn line(&mut self, deadline: Instant) -> Vec<u8> {
        let mut seen = 0;
        loop {
            if let Some(at) = self.buffered[seen..].windows(2).position(|pair| pair == b"\r\n") {
                return self.buffered.drain(..seen + at + 2).collect();
            }
            seen = self.buffered.len().saturating_sub(1);
            self.fill(self.buffered.len() + 1, deadline);
        }
    }

    /// One reply: its bytes whole, and the reply parsed.
    fn reply(&mut self, deadline: Instant) -> (Vec<u8>, Resp) {
        let line = self.line(deadline);
        let count = || {
            let digits = std::str::from_utf8(&line[1..line.len() - 2]).expect("text");
            digits.parse::<i64>().expect("a count")
        };
        match line[0] {
            b'$' if count() < 0 => (line, Resp::Bulk(None)),
            b'$' => {
                let payload = usize::try_from(count()).expect("a length") + 2;
                self.fill(payload, deadline);
                let body: Vec<u8> = self.buffered.drain(..payload).collect();
                let mut bytes = line;
                bytes.extend_from_slice(&body);
                (bytes, Resp::Bulk(Some(body[..body.len() - 2].to_vec())))
            }
            b'*' => {
                let mut bytes = line.clone();
                let mut items = Vec::new();
                for _ in 0..count().max(0) {
                    let (item_bytes, item) = self.reply(deadline);
                    bytes.extend_from_slice(&item_bytes);
                    items.push(item);
                }
                (bytes, Resp::Array(items))
            }
            b'+' | b'-' | b':' => (line.clone(), Resp::Line(line)),
            other => panic!("a reply opens with {other:#x}"),
        }
    }

    fn call(&mut self, parts: &[&[u8]]) -> Vec<u8> {
        self.parsed(parts).0
    }

    fn parsed(&mut self, parts: &[&[u8]]) -> (Vec<u8>, Resp) {
        let mut wire = format!("*{}\r\n", parts.len()).into_bytes();
        for part in parts {
            wire.extend_from_slice(format!("${}\r\n", part.len()).as_bytes());
            wire.extend_from_slice(part);
            wire.extend_from_slice(b"\r\n");
        }
        self.stream.write_all(&wire).expect("write");
        self.reply(Instant::now() + BOUND)
    }

    fn ok(&mut self, parts: &[&[u8]]) {
        let reply = self.call(parts);
        assert_eq!(reply, b"+OK\r\n", "{}", shown(&reply));
    }
}

fn shown(reply: &[u8]) -> String {
    String::from_utf8_lossy(&reply[..reply.len().min(96)]).into_owned()
}

/// Stores the corpus: each document as its own key of `ns`, and all of them
/// as one array under `arr` in `arrays`, which the caller created.
fn store(client: &mut Client, ns: &str, docs: &[&str]) {
    client.ok(&[b"INF.NS", b"CREATE", ns.as_bytes()]);
    client.ok(&[b"INF.NS", b"USE", ns.as_bytes()]);
    for (i, doc) in docs.iter().enumerate() {
        client.ok(&[b"JSON.SET", format!("d{i}").as_bytes(), b"$", doc.as_bytes()]);
    }
    client.ok(&[b"INF.NS", b"USE", b"arrays"]);
    let array = format!("[{}]", docs.join(","));
    client.ok(&[b"JSON.SET", b"arr", b"$", array.as_bytes()]);
}

/// The path surface's verdict set: `JSON.GET arr '$[?(f)]'`, each value
/// read back to the document it is, in document order.
fn path_surface(client: &mut Client, filter: &str, docs: &[Value]) -> Result<Vec<usize>, Vec<u8>> {
    client.ok(&[b"INF.NS", b"USE", b"arrays"]);
    let path = format!("$[?({filter})]");
    let (bytes, reply) = client.parsed(&[b"JSON.GET", b"arr", path.as_bytes()]);
    let Resp::Bulk(Some(text)) = reply else { return Err(bytes) };
    let values: Vec<Value> = serde_json::from_slice(&text).expect("a JSON array");
    let selected: Vec<usize> = values
        .iter()
        .map(|value| docs.iter().position(|doc| same(doc, value)).expect("a corpus document"))
        .collect();
    assert!(selected.windows(2).all(|pair| pair[0] < pair[1]), "{filter}: not in order");
    Ok(selected)
}

/// The statement surface's verdict set: a `.SCAN` drain's keys.
fn statement_surface(
    client: &mut Client,
    ns: &str,
    condition: &str,
) -> Result<Vec<usize>, Vec<u8>> {
    client.ok(&[b"INF.NS", b"USE", ns.as_bytes()]);
    served(client, &format!("SELECT * FROM {ns}.SCAN WHERE {condition}"))
}

/// A statement's drained keys, `d{i}` read as `i`, in order.
fn served(client: &mut Client, text: &str) -> Result<Vec<usize>, Vec<u8>> {
    let mut selected = Vec::new();
    let mut token: Option<Vec<u8>> = None;
    for _page in 0..64 {
        let mut argv: Vec<&[u8]> = vec![b"INF.QL", text.as_bytes()];
        argv.extend(token.as_deref());
        let (bytes, reply) = client.parsed(&argv);
        let Resp::Array(mut page) = reply else { return Err(bytes) };
        assert_eq!(page.len(), 2, "{text}: a page is [cursor, items]");
        let Resp::Array(items) = page.pop().expect("items") else { panic!("{text}: items") };
        for pair in items.chunks(2) {
            let Resp::Bulk(Some(key)) = &pair[0] else { panic!("{text}: a key") };
            let key = std::str::from_utf8(key).expect("a key");
            selected.push(key[1..].parse::<usize>().expect("d{i}"));
        }
        match page.pop().expect("cursor") {
            Resp::Bulk(None) => {
                selected.sort_unstable();
                return Ok(selected);
            }
            Resp::Bulk(Some(next)) => token = Some(next),
            other => panic!("{text}: a cursor {other:?}"),
        }
    }
    panic!("{text}: 64 pages and no end");
}

/// ADR-0246 F1 at the binary: every corpus case's verdict set is one across
/// the path surface, the statement surface and the reference. The
/// `inf_canary_filter_second_evaluator` plant judges a filter's `<` as `<=`
/// and reads the first case apart.
#[test]
fn filter_verdicts_agree_on_three_surfaces() {
    let dir = dir("verdicts");
    let server = Server::start(&dir);
    let mut client = server.connect();
    client.ok(&[b"INF.NS", b"CREATE", b"arrays"]);
    store(&mut client, "docs", DOCS);
    let docs = documents();
    let (mut three, mut two) = (0, 0);
    for expr in corpus() {
        let filter = jsonpath(&expr);
        let want = reference(&expr, &docs);
        let path = path_surface(&mut client, &filter, &docs);
        assert_eq!(path, Ok(want.clone()), "{filter}: the path surface against the reference");
        match statement(&expr) {
            Some(condition) => {
                let served = statement_surface(&mut client, "docs", &condition);
                assert_eq!(served, Ok(want), "{condition}: INF.QL against the reference");
                three += 1;
            }
            None => two += 1,
        }
    }
    assert!(three >= 30 && two >= 3, "{three} three-way cases, {two} two-way");
}

// ---------------------------------------------------------------------
// The fuel cap, one on both surfaces.

/// The fuel `@.t[*] == 1` spends over `{"t":[0, …, 0, 1]}` of `count`
/// elements, read off the VM the filter builds.
fn fuel_of(count: usize) -> u64 {
    let program = filter_program("@.t[*] == 1");
    let vm = inf_query::predicate::PredicateVm::new(
        &inf_query::predicate::PredicateProgram::from_bytes(&program).expect("a program"),
    );
    let text = tags(count);
    let bytes = inf_doc::JsonParser::new().parse(text.as_bytes()).expect("a document");
    let tape = inf_doc::TapeDoc::from_bytes(&bytes).expect("a tape");
    let mut meter = inf_doc::path::EntryMeter::new();
    vm.eval(tape.root(), u64::MAX, &mut meter).expect("unbounded fuel").fuel_used
}

fn tags(count: usize) -> String {
    let mut values = vec!["0"; count - 1];
    values.push("1");
    format!("{{\"t\":[{}]}}", values.join(","))
}

/// ADR-0246 D5 and F1's cap rows: a test needing the cap's last unit answers
/// on both surfaces, and one needing one more answers `predicate fuel
/// exhausted` on both, the cap read off `QL_PREDICATE_FUEL`. The
/// `inf_canary_filter_fuel_uncapped` plant hands the filter no cap: the path
/// surface answers the second row, red. The refusal is counted once, on its
/// own `INFO stats` line (`json_path_filter_fuel_refused_cell`), the meter's
/// line unmoved (ADR-0246 D4).
#[test]
fn the_fuel_cap_answers_alike_on_both_surfaces() {
    let cap = inf_query::limits::QL_PREDICATE_FUEL;
    let (one, two) = (fuel_of(1), fuel_of(2));
    assert_eq!(two - one, 1, "one fuel an element");
    let at = usize::try_from(cap - one).expect("a count") + 1;
    assert_eq!(fuel_of(at), cap, "the row at the cap spends it all");
    let rows = [tags(at), tags(at + 1)];
    let dir = dir("fuel");
    let server = Server::start(&dir);
    let mut client = server.connect();
    client.ok(&[b"INF.NS", b"CREATE", b"arrays"]);
    let docs: Vec<&str> = rows.iter().map(String::as_str).collect();
    let docs_ns = ["at", "over"];
    let counters = || {
        let fuel = server.cells_summed(FUEL_REFUSED_COUNTER);
        (fuel, server.cells_summed(WALKS_REFUSED_COUNTER))
    };
    for (doc, ns) in docs.iter().zip(docs_ns) {
        store(&mut client, ns, &[doc]);
        let values = vec![serde_json::from_str::<Value>(doc).expect("a document")];
        let before = counters();
        let path = path_surface(&mut client, "@.t[*] == 1", &values);
        let served = statement_surface(&mut client, ns, "t[*] = 1");
        let (fuel, walks) = counters();
        let refused = u64::from(ns == "over");
        assert_eq!(fuel, before.0 + refused, "{ns}: the fuel refusals counted");
        assert_eq!(walks, before.1, "{ns}: the meter's refusals unmoved");
        match ns {
            "at" => {
                assert_eq!(path, Ok(vec![0]), "at the cap, the path surface answers");
                assert_eq!(served, Ok(vec![0]), "at the cap, INF.QL answers");
            }
            _ => {
                assert_eq!(path, Err(FUEL_REFUSED.to_vec()), "past the cap, the path surface");
                assert_eq!(served, Err(FUEL_REFUSED.to_vec()), "past the cap, INF.QL");
            }
        }
    }
}

/// `count` with a thousands separator, as the published text writes it.
fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The published figures read against the constants that own them: a test's
/// fuel cap (`QL_PREDICATE_FUEL`), a path's filters (`PATH_FILTERS_MAX`, as a
/// figure, in words and as the ordinal refused) and a filter's nesting
/// (`FILTER_NESTING_MAX`). Every published text stating one is a row, so a
/// change to a constant reds each text that states it, the generated matrix
/// and the generator's strings it is rendered from alike.
#[test]
    let nesting = inf_doc::limits::FILTER_NESTING_MAX;
fn the_published_filter_figures_are_the_constants() {
    let fuel = grouped(inf_query::limits::QL_PREDICATE_FUEL);
    let most = inf_doc::limits::PATH_FILTERS_MAX;
    // The count in words, and the ordinal of the first filter refused.
    let (filters, refused) = match most {
        4 => ("four", "fifth"),
        other => panic!("{other}: name the count and its successor in words, then every row"),
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        ("docs/interfaces-m4.5.md", format!("most `PATH_FILTERS_MAX` ({most}) a path")),
        ("docs/jsonpath-subset.md", format!("A path holds at most {most} filters")),
        ("docs/jsonpath-subset.md", format!("| a {refused} filter in one path |")),
        ("docs/compat-matrix.md", format!("a {refused} filter in a path")),
        ("tests/compat/src/matrixgen.rs", format!("a {refused} filter in a path")),
        ("docs/jsonpath-subset.md", format!("one filter nests at most {nesting} levels")),
        ("docs/jsonpath-subset.md", format!("| a filter nesting past {nesting} levels |")),
        ("docs/compat-matrix.md", format!("a filter nesting past {nesting} levels")),
        ("tests/compat/src/matrixgen.rs", format!("a filter nesting past {nesting} levels")),
    let rows: [(&str, String); 16] = [
        ("docs/jsonpath-subset.md", format!("most {fuel} steps")),
        ("docs/compat-matrix.md", format!("runs at most {fuel} steps")),
        ("docs/compat-matrix.md", format!("a filter test past {fuel} steps")),
        ("tests/compat/src/matrixgen.rs", format!("runs at most {fuel} steps")),
        ("tests/compat/src/json_oracle.rs", format!("the {fuel} steps one test may run")),
        ("tests/compat/src/json_oracle.rs", format!("a filter test past {fuel} steps")),
        ("website/src/docs/json.html", format!("filter expressions, up to {filters} of them")),
    ];
    for (file, phrase) in &rows {
        let text = std::fs::read_to_string(root.join(file)).expect("a published file");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(text.contains(phrase.as_str()), "{file} does not say \"{phrase}\"");
    }
    // The RedisJSON diff's cap row needs a test past the cap, one fuel a
    // value: the document it builds, and the count its deviation states.
    let oracle =
        std::fs::read_to_string(root.join("tests/compat/src/json_oracle.rs")).expect("the oracle");
    let count_after = |marker: &str, end: char| {
        let rest = oracle.split(marker).nth(1).unwrap_or_else(|| panic!("no {marker}"));
        let count = rest.split(end).next().expect("a count").replace([',', '_'], "");
        count.parse::<u64>().unwrap_or_else(|_| panic!("{marker}: {count}"))
    };
    let built = count_after("zeros(", ')');
    assert!(built > inf_query::limits::QL_PREDICATE_FUEL, "{built} values stay under the cap");
    assert_eq!(count_after("== 1` over ", ' '), built, "the deviation states the document");
}

// ---------------------------------------------------------------------
// An index beside a filter.

/// ADR-0246 at the binary: a filter path is no index path, and a write
/// through a filter maintains an index over every site it changed. The index
/// on `$.a[*].b` serves `= 0` only once the filter write's new value is in
/// it; a bracket that pruned the write by a program of its path that misses
/// the site leaves it out, red.
#[test]
fn an_index_follows_a_write_through_a_filter() {
    let dir = dir("index");
    let server = Server::start(&dir);
    let mut client = server.connect();
    client.ok(&[b"INF.NS", b"CREATE", b"idx"]);
    client.ok(&[b"INF.NS", b"USE", b"idx"]);
    let create = |name: &str, path: &str| {
        let words = ["INF.IDX", "CREATE", name, "ON", "idx", "PATH", path, "TYPE", "i64"];
        words.map(|word| word.as_bytes().to_vec())
    };
    let argv = create("by_f", "$.a[?(@.b > 1)]");
    let refused = client.call(&argv.each_ref().map(Vec::as_slice));
    assert_eq!(refused, b"-ERR invalid index path\r\n", "{}", shown(&refused));
    client.ok(&[b"JSON.SET", b"d0", b"$", br#"{"a":[{"b":1},{"b":5}]}"#]);
    client.ok(&create("by_b", "$.a[*].b").each_ref().map(Vec::as_slice));
    let deadline = Instant::now() + BOUND;
    while served(&mut client, "SELECT * FROM idx WHERE a[*].b = 5") != Ok(vec![0]) {
        assert!(Instant::now() < deadline, "the index never served");
        std::thread::sleep(Duration::from_millis(20));
    }
    client.ok(&[b"JSON.SET", b"d0", b"$.a[?(@.b > 1)].b", b"0"]);
    let zero = served(&mut client, "SELECT * FROM idx WHERE a[*].b = 0");
    assert_eq!(zero, Ok(vec![0]), "the index holds the filter write's new value");
    let five = served(&mut client, "SELECT * FROM idx WHERE a[*].b = 5");
    assert_eq!(five, Ok(vec![]), "and not the value it replaced");
}

// ---------------------------------------------------------------------
// A write through a filter survives a restart.

/// The document as `JSON.GET key $` answers it, parsed.
fn document(client: &mut Client, key: &str) -> Value {
    let (bytes, reply) = client.parsed(&[b"JSON.GET", key.as_bytes(), b"$"]);
    let Resp::Bulk(Some(text)) = reply else { panic!("{key}: {}", shown(&bytes)) };
    let mut values: Vec<Value> = serde_json::from_slice(&text).expect("a JSON array");
    assert_eq!(values.len(), 1, "{key}: one root");
    values.pop().expect("one root")
}

/// ADR-0246 F3 at the binary: on a durable namespace, a write through a
/// filter whose plain twin logs a delta (a 4 KiB document, its edit far
/// smaller), and a creation through a filter by `JSON.SET` and `JSON.MERGE`,
/// read back as written after the node is killed and restarted; a creation
/// whose filter is the last segment answers the missing-path reply, and the
/// node serves on. The `inf_canary_filter_delta` plant logs the filter
/// write as a delta of its path with each filter read as `*`: its replay
/// meets every element, and the boot fail-stops on the replayed delta
/// (`replay apply failed`), or the restarted node reads another document,
/// red.
#[test]
fn filter_writes_read_back_as_written_after_a_restart() {
    let dir = dir("restart");
    let pad = "p".repeat(4_000);
    let doc = format!(r#"{{"a":[{{"b":1,"c":0}},{{"b":5,"c":0}}],"pad":"{pad}"}}"#);
    let keys = ["filtered", "twin", "set", "merge", "legacy"];
    let server = Server::start(&dir);
    let mut client = server.connect();
    client.ok(&[b"INF.NS", b"CREATE", b"dur", b"MODE", b"durable", b"FSYNC", b"always"]);
    client.ok(&[b"INF.NS", b"USE", b"dur"]);
    for key in keys {
        client.ok(&[b"JSON.SET", key.as_bytes(), b"$", doc.as_bytes()]);
    }
    client.ok(&[b"JSON.SET", b"filtered", b"$.a[?(@.b>1)].c", b"1"]);
    client.ok(&[b"JSON.SET", b"twin", b"$.a[1].c", b"1"]);
    client.ok(&[b"JSON.SET", b"set", b"$.a[?(@.b>1)].n", b"1"]);
    client.ok(&[b"JSON.MERGE", b"merge", b"$.a[?(@.b>1)].n", br#"{"x":1}"#]);
    client.ok(&[b"JSON.SET", b"legacy", b".a[?(@.b>1)].c", b"2"]);
    client.ok(&[b"JSON.SET", b"one", b"$", b"[1]"]);
    let missing = client.call(&[b"JSON.SET", b"one", b"$[?(@>9)]", b"1"]);
    assert_eq!(missing, b"-ERR Path '$[?(@>9)]' does not exist\r\n", "{}", shown(&missing));
    let written: Vec<Value> = keys.iter().map(|key| document(&mut client, key)).collect();
    let element = |key: usize, at: usize, member: &str| written[key]["a"][at].get(member).cloned();
    assert!(same(&written[0], &written[1]), "the filter write and its twin agree");
    assert_eq!(element(0, 0, "c"), Some(Value::from(0)), "the rejected element is unchanged");
    assert_eq!(element(2, 1, "n"), Some(Value::from(1)), "JSON.SET creates in the match");
    assert_eq!(element(2, 0, "n"), None, "and nowhere else");
    assert_eq!(element(3, 1, "n"), Some(serde_json::json!({"x": 1})), "JSON.MERGE creates");
    assert_eq!(element(4, 1, "c"), Some(Value::from(2)), "a legacy write through a filter");
    drop(client);
    drop(server);
    let server = Server::start(&dir);
    let mut client = server.connect();
    client.ok(&[b"INF.NS", b"USE", b"dur"]);
    for (key, written) in keys.iter().zip(&written) {
        let replayed = document(&mut client, key);
        assert!(same(&replayed, written), "{key}: the restart reads {replayed}, not {written}");
    }
}
