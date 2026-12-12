//! The JSON path budget at the binary, four cells (ADR-0217 D6): every loop
//! over document data that a command runs is charged, by the entries it
//! passes, to one meter a command on each cell it runs on. A command that
//! passes more than 2²² is refused `path examined too many entries` with
//! nothing written, and one at or under it answers.
//!
//! Each row starts its own node. A refused row holds its walk's cell with one
//! command, reads a key of that cell on a second connection meanwhile, and
//! counts the refusal. Every clock here ends a hang and decides nothing: a
//! row's verdict is its reply's text, the document it left and the counter
//! (ADR-0200 D7).
//!
//! The entries a row passes are counted by hand from ADR-0217 D6's charges:
//! 1 for `..`'s own item, for each of its children, for each child `*`
//! selects and for each union member; a key search, the entries up to the key
//! or all of them; an index, its ordinal + 1; a slice, the elements up to its
//! stop.
#![cfg(target_os = "linux")]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and a data directory, not cell code"
)]
#![allow(
    clippy::disallowed_types,
    reason = "test target: the node's stderr file, not cell code (ADR-0144 D5)"
)]

#[path = "support/node.rs"]
mod node;

use node::{Node, NodeBinary};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

const CELLS: usize = 4;

/// `PATH_WALK_ENTRIES_MAX` (ADR-0217 D6), spelled here: a row's shape is
/// sized against the published limit, not against the engine's constant.
const ENTRIES_MAX: usize = 1 << 22;

/// A row whose command the meter must end, or whose work must be linear:
/// its reply's hang bound. A refused walk is seconds on an unoptimized node
/// beside other tests; without the meter the widest such rows hold their
/// cell for minutes there.
const HANG_BOUND: Duration = Duration::from_secs(30);

/// The hang bound of every other exchange: a setup, a control's reply. A
/// control runs up to 4.2 million entries on an unoptimized node beside other
/// tests, so its bound is slack.
const SETUP_BOUND: Duration = Duration::from_secs(60);

const REFUSED: &[u8] = b"-ERR path examined too many entries\r\n";

/// `INFO stats`' count of commands a spent meter refused, cell scope.
const REFUSED_COUNTER: &str = "json_path_walks_refused_cell:";

/// `INFO stats`' count of the cell's path cache hits.
const PATH_CACHE_HITS: &str = "path_cache_hits:";

/// `$`-mode `JSON.GET` of no match.
const EMPTY: &[u8] = b"$2\r\n[]\r\n";

struct Server {
    child: Node,
    port: u16,
    stderr: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A row's directory, removed with the row.
struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn dir(name: &str) -> Dir {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("e2e-json-path-budget")
        .join(format!("{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("data dir");
    Dir(dir)
}

impl Server {
    /// A node of four cells on `dir`, every cell reachable through the accept
    /// hand-off.
    fn start(dir: &Dir) -> Server {
        let stderr = dir.0.join("stderr");
        let child = NodeBinary::built()
            .command()
            .args(["--port", "0", "--cells", &CELLS.to_string()])
            .args(["--accept-handoff", "on", "--device-probe", "off", "--data-dir"])
            .arg(dir.0.join("data"))
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")))
            .spawn()
            .expect("spawn infinityd");
        let mut server = Server { child, port: 0, stderr };
        let deadline = Instant::now() + SETUP_BOUND;
        loop {
            let text = std::fs::read_to_string(&server.stderr).unwrap_or_default();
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

    fn connect(&self) -> Client {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        stream.set_nodelay(true).expect("nodelay");
        Client { stream, buffered: Vec::new() }
    }

    /// The refusals each cell counts, summed; `None` when a cell's `INFO`
    /// has no such line.
    fn walks_refused(&self) -> Option<u64> {
        self.cells_summed(REFUSED_COUNTER)
    }

    /// The counter `name` of each cell, summed; `None` when a cell's `INFO`
    /// has no such line. The counter is the cell's own, so one connection is
    /// read on each cell; 64 tries a cell reach it.
    fn cells_summed(&self, name: &str) -> Option<u64> {
        let mut counts = [None; CELLS];
        for _ in 0..64 * CELLS {
            let stats = self.connect().text(&[b"INFO"]);
            let field = |name: &str| {
                stats.lines().find_map(|line| line.strip_prefix(name)?.trim().parse::<u64>().ok())
            };
            let cell = usize::try_from(field("cell:").expect("INFO names its cell")).expect("cell");
            counts[cell] = Some(field(name));
            if counts.iter().all(Option::is_some) {
                return counts.into_iter().map(|count| count.expect("read above")).sum();
            }
        }
        panic!("256 connections left a cell unreached: {counts:?}");
    }
}

struct Client {
    stream: TcpStream,
    buffered: Vec<u8>,
}

/// One command's bytes.
fn wire(parts: &[&[u8]]) -> Vec<u8> {
    let mut wire = format!("*{}\r\n", parts.len()).into_bytes();
    for part in parts {
        wire.extend_from_slice(format!("${}\r\n", part.len()).as_bytes());
        wire.extend_from_slice(part);
        wire.extend_from_slice(b"\r\n");
    }
    wire
}

impl Client {
    fn send(&mut self, parts: &[&[u8]]) {
        self.stream.write_all(&wire(parts)).expect("write");
    }

    /// At least `count` buffered bytes, or a panic at the hang bound.
    fn fill(&mut self, count: usize, deadline: Instant, what: &str) {
        let mut chunk = vec![0u8; 1 << 16];
        while self.buffered.len() < count {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "{what}: the hang bound passed with no reply");
            self.stream.set_read_timeout(Some(left)).expect("timeout");
            match self.stream.read(&mut chunk) {
                Ok(0) => panic!("{what}: the node closed the connection"),
                Ok(n) => self.buffered.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => panic!("{what}: {e}"),
            }
        }
    }

    /// The bytes of one line and its terminator.
    fn line(&mut self, deadline: Instant, what: &str) -> Vec<u8> {
        let mut seen = 0;
        loop {
            if let Some(at) = self.buffered[seen..].windows(2).position(|pair| pair == b"\r\n") {
                return self.buffered.drain(..seen + at + 2).collect();
            }
            seen = self.buffered.len().saturating_sub(1);
            self.fill(self.buffered.len() + 1, deadline, what);
        }
    }

    /// One RESP2 reply, whole, as its bytes: a bulk's payload and an array's
    /// elements included.
    fn reply(&mut self, bound: Duration, what: &str) -> Vec<u8> {
        let deadline = Instant::now() + bound;
        let mut reply = Vec::new();
        let mut owed: u64 = 1;
        while owed > 0 {
            owed -= 1;
            let line = self.line(deadline, what);
            let count = || {
                let digits = std::str::from_utf8(&line[1..line.len() - 2]).expect("text");
                digits.parse::<i64>().expect("a count")
            };
            match line[0] {
                b'$' if count() >= 0 => {
                    let payload = usize::try_from(count()).expect("a length") + 2;
                    self.fill(payload, deadline, what);
                    reply.extend_from_slice(&line);
                    reply.extend(self.buffered.drain(..payload));
                    continue;
                }
                b'*' => owed += u64::try_from(count().max(0)).expect("a count"),
                b'$' | b'+' | b'-' | b':' => {}
                other => panic!("{what}: a reply opens with {other:#x}"),
            }
            reply.extend_from_slice(&line);
        }
        reply
    }

    fn call(&mut self, parts: &[&[u8]], bound: Duration, what: &str) -> Vec<u8> {
        self.send(parts);
        self.reply(bound, what)
    }

    fn setup(&mut self, parts: &[&[u8]]) -> Vec<u8> {
        self.call(parts, SETUP_BOUND, "setup")
    }

    /// A setup command that must answer `+OK`.
    fn ok(&mut self, parts: &[&[u8]]) {
        let reply = self.setup(parts);
        assert_eq!(reply, b"+OK\r\n", "setup: {}", shown(&reply));
    }

    /// A bulk reply's payload, as text.
    fn text(&mut self, parts: &[&[u8]]) -> String {
        let reply = self.setup(parts);
        let body = reply.windows(2).position(|pair| pair == b"\r\n").expect("a bulk") + 2;
        String::from_utf8(reply[body..].to_vec()).expect("text")
    }
}

/// A reply's head, for a message.
fn shown(reply: &[u8]) -> String {
    String::from_utf8_lossy(&reply[..reply.len().min(64)]).into_owned()
}

fn set_doc(client: &mut Client, json: &str) {
    client.ok(&[b"JSON.SET", b"d", b"$", json.as_bytes()]);
}

/// `depth` nested `{"a":…}`, the fifth holding a `"zz":1` member first, so
/// `$..a..a..a..a..a..zz` matches once however deep the chain is.
fn chain_with_zz_under_the_fifth(depth: usize) -> String {
    let mut text = "{}".to_string();
    for level in (0..depth).rev() {
        let zz = if level == 5 { r#""zz":1,"# } else { "" };
        text = format!(r#"{{{zz}"a":{text}}}"#);
    }
    text
}

/// `depth` nested `{"a":…}` around `{}`.
fn chain(depth: usize) -> String {
    format!("{}{{}}{}", r#"{"a":"#.repeat(depth), "}".repeat(depth))
}

/// `depth` nested `[…]` around `inner`.
fn nest(depth: usize, inner: &str) -> String {
    format!("{}{inner}{}", "[".repeat(depth), "]".repeat(depth))
}

fn array(count: usize, element: &str) -> String {
    format!("[{}]", vec![element; count].join(","))
}

/// An object of `count` members `"<prefix><i>":<value>`.
fn object(count: usize, prefix: &str, value: &str) -> String {
    let members: Vec<String> = (0..count).map(|i| format!(r#""{prefix}{i:06}":{value}"#)).collect();
    format!("{{{}}}", members.join(","))
}

/// `$` then `arrivals` unions of sixteen `0`s, then `[0]` to `depth` levels
/// in all: 16^`arrivals` arrivals at what a `depth`-deep nest holds.
fn arrivals_path(arrivals: usize, depth: usize, tail: &str) -> String {
    let union = format!("[{}]", vec!["0"; 16].join(","));
    format!("${}{}{tail}", union.repeat(arrivals), "[0]".repeat(depth - arrivals))
}

/// `$`, `nested` selectors `..a`, then `..zz`.
fn descends(nested: usize) -> String {
    format!("${}..zz", "..a".repeat(nested))
}

/// The verdict of a control: no walk of its node was refused.
fn assert_none_refused(server: &Server) {
    assert_eq!(server.walks_refused().unwrap_or(0), 0, "a command within the ceiling was refused");
}

/// The verdict of a refused row: the reply is the refusal, a keyed read of
/// the walk's cell sent behind the command is answered meanwhile, and one
/// refusal is counted on the node.
fn assert_refused(server: &Server, what: &str, parts: &[&[u8]]) {
    let before = server.walks_refused();
    let mut walker = server.connect();
    let mut other = server.connect();
    walker.send(parts);
    // `d` is the walked document's key, so the node routes this read to the
    // cell that walks it.
    other.send(&[b"EXISTS", b"d"]);
    let reply = walker.reply(HANG_BOUND, what);
    let read = other.reply(HANG_BOUND, "the keyed read behind the walk");
    assert!(reply == REFUSED, "{what} answered {}", shown(&reply));
    assert_eq!(read, b":1\r\n", "the keyed read behind {what}");
    let before = before.expect("INFO counts the walks a spent meter refused");
    let after = server.walks_refused().expect("INFO counts them still");
    assert_eq!(after - before, 1, "{what}: one refusal counted, on one cell");
}

/// One refused read of `d`, holding `json`.
fn refused_row(name: &str, json: &str, parts: &[&[u8]]) {
    let dir = dir(name);
    let server = Server::start(&dir);
    set_doc(&mut server.connect(), json);
    assert_refused(&server, name, parts);
}

// ---- the walk's own loops ---------------------------------------------------

/// Six nested `..` over a 40-deep chain pass 14.6 million entries: each `..`
/// restarts below every match of the last.
#[test]
fn nested_descends_over_a_deep_chain_are_refused() {
    let path = descends(5);
    refused_row("nested-descends", &chain(40), &[b"JSON.GET", b"d", path.as_bytes()]);
}

/// Six unions of sixteen equal members over a nest pass 35.8 million: each
/// member yields again over the same node.
#[test]
fn nested_unions_over_a_deep_nest_are_refused() {
    let path = arrivals_path(6, 6, ".zz");
    refused_row("nested-unions", &nest(8, "0"), &[b"JSON.GET", b"d", path.as_bytes()]);
}

/// 65,536 arrivals at a 10,000-key object, each searching it for an absent
/// key: 6.6 × 10⁸ entries behind 1.4 × 10⁵ items.
#[test]
fn a_wide_key_search_reached_many_times_is_refused() {
    let json = nest(4, &object(10_000, "k", "0"));
    let path = arrivals_path(4, 4, ".zz");
    refused_row("key-search", &json, &[b"JSON.GET", b"d", path.as_bytes()]);
}

/// 65,536 arrivals at a 10,000-element array, each resolving `[-1]`: the
/// array's length, then its last ordinal + 1, 1.3 × 10⁹ entries.
#[test]
fn a_negative_index_reached_many_times_is_refused() {
    let json = nest(4, &array(10_000, "0"));
    let path = arrivals_path(4, 4, "[-1].zz");
    refused_row("negative-index", &json, &[b"JSON.GET", b"d", path.as_bytes()]);
}

/// 256 arrivals at a slice whose start is past a 4,000,000-element array's
/// end: no element is selected, and each arrival passes the array.
#[test]
fn an_empty_slice_tail_reached_many_times_is_refused() {
    let json = nest(2, &array(4_000_000, "0"));
    let path = arrivals_path(2, 2, "[5000000:]");
    refused_row("slice-tail", &json, &[b"JSON.GET", b"d", path.as_bytes()]);
}

// ---- one meter a command ----------------------------------------------------

/// Sixty-four paths of one `JSON.GET`, each 317 thousand entries and under
/// the ceiling alone, 20 million together.
#[test]
fn the_paths_of_one_get_spend_one_meter() {
    let paths: Vec<String> = (0..64).map(|i| format!("{}{i:02}", descends(3))).collect();
    let mut parts: Vec<&[u8]> = vec![b"JSON.GET", b"d"];
    parts.extend(paths.iter().map(String::as_bytes));
    refused_row("get-paths", &chain(40), &parts);
}

/// Sixty-four keys of one `JSON.MGET` on one cell, each 317 thousand entries:
/// the refusal answers the command, and no element reads null for it.
#[test]
fn the_keys_of_one_mget_on_a_cell_spend_one_meter() {
    let path = descends(3);
    let mut parts: Vec<&[u8]> = vec![b"JSON.MGET"];
    parts.extend([b"d".as_slice(); 64]);
    parts.push(path.as_bytes());
    refused_row("mget-keys", &chain(40), &parts);
}

/// A write whose walk the meter ends writes nothing: 14.6 million entries to
/// find the one number it would change.
#[test]
fn a_refused_write_changes_nothing() {
    let dir = dir("write");
    let server = Server::start(&dir);
    let mut client = server.connect();
    set_doc(&mut client, &chain_with_zz_under_the_fifth(40));
    let document = client.setup(&[b"JSON.GET", b"d", b"$"]);
    let path = descends(5);
    assert_refused(&server, "refused-write", &[b"JSON.NUMINCRBY", b"d", path.as_bytes(), b"1"]);
    assert_eq!(client.setup(&[b"JSON.GET", b"d", b"$"]), document, "the refused write wrote");
}

// ---- a match's value --------------------------------------------------------

/// 65,536 arrivals at a 1,000,000-element array, its length taken at each.
#[test]
fn an_array_length_reached_many_times_is_refused() {
    let json = nest(4, &array(1_000_000, "0"));
    let path = arrivals_path(4, 4, "");
    refused_row("array-length", &json, &[b"JSON.ARRLEN", b"d", path.as_bytes()]);
}

/// The same arrivals, each scanning the array for an absent element.
#[test]
fn an_array_scan_reached_many_times_is_refused() {
    let json = nest(4, &array(1_000_000, "0"));
    let path = arrivals_path(4, 4, "");
    refused_row("array-scan", &json, &[b"JSON.ARRINDEX", b"d", path.as_bytes(), b"1"]);
}

/// The same arrivals at a 500,000-key object, its length taken at each.
#[test]
fn an_object_length_reached_many_times_is_refused() {
    let json = nest(4, &object(500_000, "k", "0"));
    let path = arrivals_path(4, 4, "");
    refused_row("object-length", &json, &[b"JSON.OBJLEN", b"d", path.as_bytes()]);
}

/// 4 MiB of `x`, inside `depth` arrays.
fn long_string(depth: usize) -> String {
    nest(depth, &format!("\"{}\"", "x".repeat(4 << 20)))
}

/// 4,096 arrivals at a 4 MiB string, each compared with a needle of its
/// length that differs in its last byte: 2²⁸ blocks of 64 compared bytes.
#[test]
fn an_equal_length_compare_reached_many_times_is_refused() {
    let needle = format!("\"{}y\"", "x".repeat((4 << 20) - 1));
    let path = arrivals_path(3, 4, "");
    let parts: [&[u8]; 4] = [b"JSON.ARRINDEX", b"d", path.as_bytes(), needle.as_bytes()];
    refused_row("equal-length-compare", &long_string(5), &parts);
}

// ---- linear work, answered --------------------------------------------------

/// 65,536 matches past 4,000,000 leading elements: 4.13 million entries,
/// under the ceiling, and every value.
#[test]
fn matches_past_four_million_elements_answer_their_values() {
    let dir = dir("late-matches");
    let server = Server::start(&dir);
    let mut client = server.connect();
    let late = vec![r#"{"v":0}"#; 65_536].join(",");
    let lead = vec!["0"; 4_000_000].join(",");
    set_doc(&mut client, &format!("[{lead},{late}]"));
    let reply = client.call(&[b"JSON.GET", b"d", b"$[*].v"], HANG_BOUND, "the late matches");
    let values = array(65_536, "0");
    let want = format!("${}\r\n{values}\r\n", values.len());
    assert!(reply == want.as_bytes(), "the late matches answered {}", shown(&reply));
}

/// 40,000 keys merged into 40,000 others at the root: 1.4 million entries of
/// a linear merge.
#[test]
fn a_merge_of_disjoint_keys_answers() {
    const KEYS: usize = 40_000;
    let dir = dir("merge");
    let server = Server::start(&dir);
    let mut client = server.connect();
    set_doc(&mut client, &object(KEYS, "t", "0"));
    let patch = object(KEYS, "p", "1");
    let parts: [&[u8]; 4] = [b"JSON.MERGE", b"d", b"$", patch.as_bytes()];
    assert_eq!(client.call(&parts, HANG_BOUND, "the merge"), b"+OK\r\n");
    let members = format!("*1\r\n:{}\r\n", 2 * KEYS);
    assert_eq!(client.setup(&[b"JSON.OBJLEN", b"d", b"$"]), members.as_bytes());
}

// ---- controls: at or under the ceiling --------------------------------------

/// One selector fewer than the refused rows': 2.4 million entries of five
/// nested `..`, 2.2 million of five nested unions, and 65,536 matches of one
/// `*`. Each answers.
#[test]
fn five_nested_selectors_and_a_wide_match_answer() {
    let dir = dir("controls");
    let server = Server::start(&dir);
    let mut client = server.connect();
    set_doc(&mut client, &chain(40));
    assert_eq!(client.setup(&[b"JSON.GET", b"d", descends(4).as_bytes()]), EMPTY);
    set_doc(&mut client, &nest(8, "0"));
    let unions = arrivals_path(5, 5, ".zz");
    assert_eq!(client.setup(&[b"JSON.GET", b"d", unions.as_bytes()]), EMPTY);
    let zeros = array(65_536, "0");
    set_doc(&mut client, &zeros);
    let want = format!("${}\r\n{zeros}\r\n", zeros.len());
    let reply = client.setup(&[b"JSON.GET", b"d", b"$[*]"]);
    assert!(reply == want.as_bytes(), "the wide match answered {}", shown(&reply));
    assert_none_refused(&server);
}

/// The refused value rows' shapes within the ceiling: one arrival at the
/// 1,000,000-element array, and 65,536 compares of the 4 MiB string with a
/// needle one byte shorter, which a length answers.
#[test]
fn one_arrival_and_a_shorter_needle_answer() {
    let dir = dir("value-controls");
    let server = Server::start(&dir);
    let mut client = server.connect();
    set_doc(&mut client, &nest(4, &array(1_000_000, "0")));
    let length = client.setup(&[b"JSON.ARRLEN", b"d", arrivals_path(0, 4, "").as_bytes()]);
    assert_eq!(length, b"*1\r\n:1000000\r\n", "{}", shown(&length));
    set_doc(&mut client, &long_string(5));
    let needle = format!("\"{}\"", "x".repeat((4 << 20) - 1));
    let path = arrivals_path(4, 4, "");
    let found = client.setup(&[b"JSON.ARRINDEX", b"d", path.as_bytes(), needle.as_bytes()]);
    let want = [b"*65536\r\n".as_slice(), &b":-1\r\n".repeat(65_536)].concat();
    assert!(found == want, "the shorter needle answered {}", shown(&found));
    assert_none_refused(&server);
}

/// `nulls` nulls, then `{"zz":0}`: `$..zz` passes 2 × `nulls` + 6 entries.
fn flat_with_zz(nulls: usize) -> String {
    format!("[{},{{\"zz\":0}}]", vec!["null"; nulls].join(","))
}

/// Within 1 % of the ceiling, and under it by more than a small reply's and
/// a few items' charges.
const NEAR_CEILING: usize = ENTRIES_MAX - ENTRIES_MAX / 256;
const _: () = assert!(NEAR_CEILING > ENTRIES_MAX / 100 * 99);

/// Writes whose walks pass within 1 % of the ceiling are admitted, and a
/// node killed behind them replays them to the same documents. A `JSON.SET`
/// walks twice, its probe and its plan, so its document is half as wide.
#[test]
fn writes_within_the_ceiling_are_admitted_and_replayed() {
    let dir = dir("writes");
    let server = Server::start(&dir);
    let mut client = server.connect();
    client.ok(&[b"INF.NS", b"CREATE", b"docs", b"MODE", b"durable", b"FSYNC", b"always"]);
    client.ok(&[b"INF.NS", b"USE", b"docs"]);
    let wide = flat_with_zz(NEAR_CEILING / 2);
    for key in [b"incr".as_slice(), b"del"] {
        client.ok(&[b"JSON.SET", key, b"$", wide.as_bytes()]);
    }
    let half = flat_with_zz(NEAR_CEILING / 4);
    client.ok(&[b"JSON.SET", b"set", b"$", half.as_bytes()]);
    assert_eq!(client.setup(&[b"JSON.NUMINCRBY", b"incr", b"$..zz", b"1"]), b"$3\r\n[1]\r\n");
    assert_eq!(client.setup(&[b"JSON.DEL", b"del", b"$..zz"]), b":1\r\n");
    client.ok(&[b"JSON.SET", b"set", b"$..zz", b"5"]);
    let keys = [b"incr".as_slice(), b"del", b"set"];
    let documents = keys.map(|key| client.setup(&[b"JSON.GET", key, b"$"]));
    for (document, end) in documents.iter().zip([r#"{"zz":1}"#, "{}", r#"{"zz":5}"#]) {
        assert!(document.ends_with(format!(",{end}]]\r\n").as_bytes()), "wrote {end}");
    }
    assert_none_refused(&server);
    drop(client);
    drop(server);
    let server = Server::start(&dir);
    let mut client = server.connect();
    client.ok(&[b"INF.NS", b"USE", b"docs"]);
    for (key, document) in keys.into_iter().zip(&documents) {
        let replayed = client.setup(&[b"JSON.GET", key, b"$"]);
        assert!(&replayed == document, "{} replayed differs", String::from_utf8_lossy(key));
    }
}

/// One meter a command does not bound a loop iteration (ADR-0217 D13): eight
/// pipelined commands within 1 % of the ceiling all answer, and a keyed read
/// of their cell on a second connection answers behind them. Its wait is
/// printed, not judged: ADR-0168 D9's split walk bounds it.
#[test]
fn pipelined_commands_within_the_ceiling_all_answer() {
    let dir = dir("pipeline");
    let server = Server::start(&dir);
    let mut client = server.connect();
    set_doc(&mut client, &array(NEAR_CEILING / 2, "null"));
    let mut other = server.connect();
    let command = wire(&[b"JSON.GET", b"d", b"$..zz"]);
    client.stream.write_all(&command.repeat(8)).expect("write");
    let sent = Instant::now();
    other.send(&[b"EXISTS", b"d"]);
    assert_eq!(other.reply(SETUP_BOUND, "the keyed read"), b":1\r\n");
    eprintln!("a keyed read behind eight walks waited {:?}", sent.elapsed());
    for n in 0..8 {
        assert_eq!(client.reply(SETUP_BOUND, "a pipelined walk"), EMPTY, "walk {n}");
    }
    assert_none_refused(&server);
}

/// ADR-0239 D2.2, at the shipped topology: a node on a data directory, whose
/// secret its first boot draws, keys every cell's path cache under that
/// secret, so every cell's plane builds and `JSON.GET` answers as it did
/// under the fixed hash. The third `$.a`, after `$.b`, is not the most
/// recent entry, so it is a hashed hit, which the reply cannot show: the
/// cells' summed hits rise by one across the four reads.
#[test]
fn the_keyed_path_cache_answers_as_before() {
    let dir = dir("keyed-path-cache");
    let server = Server::start(&dir);
    assert!(dir.0.join("data").join("key-hash.toml").is_file(), "the boot drew its secret");
    let mut client = server.connect();
    client.ok(&[b"JSON.SET", b"k", b"$", br#"{"a":1,"b":"x"}"#]);
    let before = server.cells_summed(PATH_CACHE_HITS).expect("INFO counts the path cache's hits");
    let reads: [(&[u8], &[u8]); 4] = [
        (b"$.a", b"$3\r\n[1]\r\n"),
        (b"$.b", b"$5\r\n[\"x\"]\r\n"),
        (b"$.a", b"$3\r\n[1]\r\n"),
        (b".a", b"$1\r\n1\r\n"),
    ];
    for (path, expected) in reads {
        let reply = client.call(&[b"JSON.GET", b"k", path], SETUP_BOUND, "a JSON.GET");
        let shown_path = String::from_utf8_lossy(path);
        assert_eq!(reply, expected, "JSON.GET k {shown_path} answered {}", shown(&reply));
    }
    let after = server.cells_summed(PATH_CACHE_HITS).expect("INFO counts the path cache's hits");
    assert_eq!(after - before, 1, "the four reads' hashed hits");
}

// ---- a namespace's path entry limit (ADR-0244) -------------------------------

/// Each `JSON.*` command's own charge over one document and path, pinned
/// where the store tier reads it from the command's meter.
#[path = "../../../crates/inf-server/tests/support/path_limit_charges.rs"]
mod path_limit_charges;

use path_limit_charges as charges;

/// Redis Cluster's key slot (CRC16/XMODEM of the key, mod 16,384), and the
/// cell a node of `CELLS` contiguous ranges gives it: the test places its
/// keys by the wire's rule, not the server's code.
fn cell_of(key: &[u8]) -> usize {
    let mut crc: u16 = 0;
    for &byte in key {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    usize::from(crc % 16_384) * CELLS / 16_384
}

/// The first key `prefix<i>` that cell `cell` owns.
fn key_on(prefix: &str, cell: usize) -> String {
    (0..)
        .map(|i| format!("{prefix}{i}"))
        .find(|key| cell_of(key.as_bytes()) == cell)
        .expect("a key")
}

impl Server {
    /// A connection the accept hand-off gave cell `cell`; 64 tries a cell.
    fn connect_on(&self, cell: usize) -> Client {
        for _ in 0..64 * CELLS {
            let mut client = self.connect();
            let stats = client.text(&[b"INFO"]);
            let on = stats.lines().find_map(|line| line.strip_prefix("cell:")?.trim().parse().ok());
            if on == Some(cell) {
                return client;
            }
        }
        panic!("256 connections never reached cell {cell}");
    }
}

/// `INF.NS CREATE ns MODE durable FSYNC always`, with `PATH-ENTRIES-MAX
/// limit` where it is set.
fn create_limited(client: &mut Client, ns: &str, limit: Option<u64>) {
    let limit = limit.map(|v| v.to_string());
    let mut argv: Vec<&[u8]> = vec![b"INF.NS", b"CREATE", ns.as_bytes()];
    argv.extend([b"MODE".as_slice(), b"durable", b"FSYNC", b"always"]);
    if let Some(v) = &limit {
        argv.extend([b"PATH-ENTRIES-MAX".as_slice(), v.as_bytes()]);
    }
    client.ok(&argv);
}

/// A row's words over `key`: its command, the key, the table's path, its
/// tail.
fn row_argv<'a>(row: &'a charges::Charge, key: &'a str) -> Vec<&'a [u8]> {
    let mut argv: Vec<&[u8]> = vec![row.command.as_bytes(), key.as_bytes()];
    argv.push(charges::PATH.as_bytes());
    argv.extend(row.tail.iter().map(|word| word.as_bytes()));
    argv
}

/// One command's reply on `client`, and the refusals it moved on the node.
fn counted(server: &Server, client: &mut Client, argv: &[&[u8]]) -> (Vec<u8>, u64) {
    let before = server.walks_refused().expect("INFO counts the walks a spent meter refused");
    let reply = client.call(argv, SETUP_BOUND, "a row's command");
    let after = server.walks_refused().expect("INFO counts them still");
    (reply, after - before)
}

/// The rows of one test: on a node of four cells, each row's command over
/// the chain in three namespaces, one with no key, one at the row's own
/// charge V and one at V − 1, row `i`'s key on cell `i % 4`. At V it
/// answers what the namespace with no key answers, at V − 1 the meter's
/// error with one refusal counted; the document is unchanged at each.
fn rows_answer_at_their_charges(name: &str, chunk: usize) {
    let rows = charges::S48_CHARGES.chunks(ROWS_A_TEST).nth(chunk).expect("the chunk's rows");
    let dir = dir(name);
    let server = Server::start(&dir);
    let chain = charges::chain(charges::CHAIN_DEPTH);
    for (at, row) in rows.iter().enumerate() {
        let key = key_on("d", at % CELLS);
        let argv = row_argv(row, &key);
        let v = row.entries;
        let mut answers = Vec::new();
        for (ns, limit) in [("open", None), ("at", Some(v)), ("below", Some(v - 1))] {
            let ns = format!("{ns}{chunk}x{at}");
            let mut client = server.connect();
            create_limited(&mut client, &ns, limit);
            client.ok(&[b"INF.NS", b"USE", ns.as_bytes()]);
            client.ok(&[b"JSON.SET", key.as_bytes(), b"$", chain.as_bytes()]);
            let document = client.setup(&[b"JSON.GET", key.as_bytes(), b"$"]);
            let (reply, refused) = counted(&server, &mut client, &argv);
            let what = format!("{} in {ns}", row.command);
            let spent = limit == Some(v - 1);
            assert_eq!(reply == REFUSED, spent, "{what}: refused iff at V - 1, {}", shown(&reply));
            assert_eq!(refused, u64::from(spent), "{what}: refusals counted");
            let left = client.setup(&[b"JSON.GET", key.as_bytes(), b"$"]);
            assert!(left == document, "{what}: the document changed");
            answers.push(reply);
        }
        let command = row.command;
        assert_eq!(answers[1], answers[0], "{command} at V: {}", shown(&answers[1]));
    }
}

/// The table's rows a test of [`rows_answer_at_their_charges`] runs: three
/// tests, so each node walks a third of them.
const ROWS_A_TEST: usize = 7;

/// ADR-0244 D1 at the binary (the first third of the table's rows).
#[test]
fn a_namespace_limit_bounds_each_json_command_at_its_charge_first_rows() {
    rows_answer_at_their_charges("limit-rows-0", 0);
}

/// ADR-0244 D1 at the binary (the second third of the table's rows).
#[test]
fn a_namespace_limit_bounds_each_json_command_at_its_charge_middle_rows() {
    rows_answer_at_their_charges("limit-rows-1", 1);
}

/// ADR-0244 D1 at the binary (the last third of the table's rows); the
/// three tests hold every row.
#[test]
fn a_namespace_limit_bounds_each_json_command_at_its_charge_last_rows() {
    assert_eq!(charges::S48_CHARGES.chunks(ROWS_A_TEST).count(), 3, "three tests, every row");
    rows_answer_at_their_charges("limit-rows-2", 2);
}

/// `JSON.GET`'s own charge over the chain, the table's row.
fn get_charge() -> u64 {
    let row = charges::S48_CHARGES.iter().find(|row| row.command == "JSON.GET");
    row.expect("a JSON.GET row").entries
}

/// In `ns`, the chain under a key of each cell, read with the table's path
/// by `JSON.GET`: each answers `want`, and a refusal counts one on the node.
fn assert_cells(server: &Server, ns: &str, want: &[u8], what: &str) {
    let chain = charges::chain(charges::CHAIN_DEPTH);
    let mut client = server.connect();
    client.ok(&[b"INF.NS", b"USE", ns.as_bytes()]);
    for cell in 0..CELLS {
        let key = key_on("k", cell);
        client.ok(&[b"JSON.SET", key.as_bytes(), b"$", chain.as_bytes()]);
        let argv: [&[u8]; 3] = [b"JSON.GET", key.as_bytes(), charges::PATH.as_bytes()];
        let (reply, refused) = counted(server, &mut client, &argv);
        assert_eq!(reply, want, "{what}: {ns} on cell {cell} answered {}", shown(&reply));
        assert_eq!(refused, u64::from(want == REFUSED), "{what}: {ns} on cell {cell}'s refusals");
    }
}

/// ADR-0244 F3's wire leg, and its decode at the binary: a node writes at
/// a namespace's limit V (and refuses the same write at V − 1), is killed
/// behind it, and the restart replays the write to the same document,
/// replay reading no limit; a namespace created at `JSON.GET`'s V − 1
/// refuses it on every cell after the restart, decoded from the catalog,
/// while one with no key answers on every cell.
#[test]
fn a_namespace_limit_and_a_write_at_it_survive_a_restart() {
    let dir = dir("limit-restart");
    let write = &charges::REPLAYED_WRITE;
    let v = get_charge();
    let server = Server::start(&dir);
    let mut client = server.connect();
    let under = write.entries - 1;
    let namespaces =
        [("open", None), ("lim", Some(v - 1)), ("at", Some(write.entries)), ("under", Some(under))];
    for (ns, limit) in namespaces {
        create_limited(&mut client, ns, limit);
    }
    let document = charges::chain_with_zz(charges::CHAIN_DEPTH);
    let argv = row_argv(write, "w");
    let mut written = Vec::new();
    for (ns, admitted) in [("under", false), ("at", true)] {
        client.ok(&[b"INF.NS", b"USE", ns.as_bytes()]);
        client.ok(&[b"JSON.SET", b"w", b"$", document.as_bytes()]);
        let before = client.setup(&[b"JSON.GET", b"w", b"$"]);
        let (reply, refused) = counted(&server, &mut client, &argv);
        assert_eq!(reply == REFUSED, !admitted, "the write in {ns}: {}", shown(&reply));
        assert_eq!(refused, u64::from(!admitted), "the write in {ns}: refusals counted");
        written = client.setup(&[b"JSON.GET", b"w", b"$"]);
        assert_eq!(written != before, admitted, "the write in {ns} changed the document");
    }
    drop(client);
    drop(server);
    let server = Server::start(&dir);
    let mut client = server.connect();
    client.ok(&[b"INF.NS", b"USE", b"at"]);
    let replayed = client.setup(&[b"JSON.GET", b"w", b"$"]);
    assert!(replayed == written, "the restart replays the write to the same document");
    assert_cells(&server, "lim", REFUSED, "the restarted node serves the limit it decoded");
    assert_cells(&server, "open", EMPTY, "no key, the ceiling");
}

/// ADR-0244 F4 at the binary: the `CREATE` leg carries the limit to every
/// peer, so `JSON.GET` over a key of every cell meters at it, whichever
/// cell's connection sent the `CREATE`; a namespace at V answers on every
/// cell; and the restarted node serves both limits as `META` holds them.
#[test]
fn the_create_leg_carries_the_limit_to_every_cell() {
    let dir = dir("limit-leg");
    let v = get_charge();
    let server = Server::start(&dir);
    let mut origin = server.connect_on(0);
    create_limited(&mut origin, "lim", Some(v - 1));
    create_limited(&mut origin, "at", Some(v));
    let mut peer = server.connect_on(2);
    create_limited(&mut peer, "lim2", Some(v - 1));
    drop((origin, peer));
    let peers = "the leg carried the limit to the peers";
    assert_cells(&server, "lim", REFUSED, peers);
    assert_cells(&server, "lim2", REFUSED, peers);
    assert_cells(&server, "at", EMPTY, "at V");
    drop(server);
    let server = Server::start(&dir);
    let restarted = "the restarted node serves the limit META holds";
    assert_cells(&server, "lim", REFUSED, restarted);
    assert_cells(&server, "lim2", REFUSED, restarted);
}
