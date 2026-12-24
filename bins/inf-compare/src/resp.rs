//! Tiny client-side RESP — only what the harness needs: a readiness `PING`
//! and a one-shot command (FLUSHALL, CONFIG SET) between benchmark rows. The
//! actual load is driven by memtier/redis-benchmark; this never touches a hot
//! path. Independent of `inf-wire` on purpose: the orchestrator shares no code
//! with the system under test.

use std::borrow::Cow;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::time::Duration;

#[path = "resp/frame.rs"]
mod frame;
pub use frame::{Decoder, Error, MAX_BYTES};

/// `true` iff `host:port` answers `PING` with `+PONG`.
pub fn ping(host: &str, port: u16) -> bool {
    let Ok(mut stream) = connect(host, port) else { return false };
    matches!(request(&mut stream, &[b"PING"]), Ok(reply) if reply.starts_with(b"+PONG"))
}

/// Send one command and return its raw reply. Errors on transport failure or a
/// RESP error reply (`-ERR ...`), so callers can fail loudly.
pub fn command(host: &str, port: u16, argv: &[&[u8]]) -> Result<Vec<u8>, String> {
    let mut stream = connect(host, port)?;
    let reply = request(&mut stream, argv)?;
    if reply.first() == Some(&b'-') {
        let line = String::from_utf8_lossy(&reply);
        return Err(format!("server error: {}", line.trim()));
    }
    Ok(reply)
}

/// Decode a non-null RESP bulk reply into its payload. INFO uses this form
/// on both Redis and InfinityDB.
pub fn bulk_text(reply: &[u8]) -> Result<String, String> {
    if reply_len(reply).map_err(|error| error.to_string())? != Some(reply.len()) {
        return Err("expected one complete bulk reply".into());
    }
    if reply.first() != Some(&b'$') {
        return Err("expected bulk reply".into());
    }
    let Some(header_end) = reply.windows(2).position(|w| w == b"\r\n") else {
        return Err("bulk reply has no header terminator".into());
    };
    let len: usize = core::str::from_utf8(&reply[1..header_end])
        .map_err(|e| format!("bulk length utf8: {e}"))?
        .parse()
        .map_err(|e| format!("bulk length: {e}"))?;
    let start = header_end + 2;
    let end = start.checked_add(len).ok_or("bulk length overflow")?;
    let payload = reply.get(start..end).ok_or("truncated bulk reply")?;
    if reply.get(end..end + 2) != Some(b"\r\n") {
        return Err("bulk reply has no payload terminator".into());
    }
    String::from_utf8(payload.to_vec()).map_err(|e| format!("INFO utf8: {e}"))
}

/// Send `argvs` in order on **one** connection and return the last reply
/// (connection-state commands — `INF.NS USE` then a probe — need the
/// same socket). Errors like [`command`].
pub fn commands(host: &str, port: u16, argvs: &[&[&[u8]]]) -> Result<Vec<u8>, String> {
    let mut stream = connect(host, port)?;
    let mut last = Vec::new();
    for argv in argvs {
        last = request(&mut stream, argv)?;
        if last.first() == Some(&b'-') {
            let line = String::from_utf8_lossy(&last);
            return Err(format!("server error: {}", line.trim()));
        }
    }
    Ok(last)
}

/// Preload the JSON lanes: `k:<i>` holds `doc` for each key memtier draws,
/// 0 to `keyspace` with both ends in, so the read lane never measures a miss.
pub fn json_fill(host: &str, port: u16, keyspace: u64, doc: &str) -> Result<(), String> {
    let mut stream = connect(host, port)?;
    preload(&mut stream, keyspace + 1, |i| (format!("k:{i}"), doc.into()))
}

/// The namespace of the `ql` lanes' documents, which their statements name.
const QL_NAMESPACE: &str = "docs";
/// Items the server puts on a page: the fill passes the last key a range
/// starts at by as many, so every page is a full one.
const QL_PAGE_ITEMS: u64 = 100;
/// A `ql` lane's document, in bytes.
pub const QL_DOCUMENT_BYTES: usize = 1_024;
/// The hang bound of an index over an empty namespace.
const QL_INDEX_WAIT: Duration = Duration::from_secs(30);

/// Document `i` of the `ql` lanes: its number, which the lane's index is on,
/// and padding to [`QL_DOCUMENT_BYTES`].
fn ql_document(i: u64) -> String {
    let head = format!("{{\"n\":{i},\"pad\":\"");
    let padding = "x".repeat(QL_DOCUMENT_BYTES - head.len() - 2);
    format!("{head}{padding}\"}}")
}

/// Preload the `ql` lanes: a memory namespace, an index on `$.n` and
/// `d:<i>` holding [`ql_document`] for each `i` memtier draws and a page past
/// the last. The index is declared first, over nothing, and the writes keep
/// it: no build runs beside the lane. An attached server keeps both for the
/// next lane, whose fill writes the same documents.
pub fn ql_fill(host: &str, port: u16, keyspace: u64) -> Result<(), String> {
    let namespace = QL_NAMESPACE.as_bytes();
    let create = |words: &[&[u8]]| match command(host, port, words) {
        Err(refused) if !refused.contains("exists") => Err(refused),
        Ok(_) | Err(_) => Ok(()),
    };
    create(&[b"INF.NS", b"CREATE", namespace, b"MODE", b"memory"])?;
    let index: [&[u8]; 9] =
        [b"INF.IDX", b"CREATE", b"n", b"ON", namespace, b"PATH", b"$.n", b"TYPE", b"i64"];
    create(&index)?;
    let page = format!("SELECT * FROM {QL_NAMESPACE} WHERE n >= 0");
    let began = std::time::Instant::now();
    while let Err(refused) = command(host, port, &[b"INF.QL", page.as_bytes()]) {
        if !refused.contains("ready index") || began.elapsed() > QL_INDEX_WAIT {
            return Err(format!("the ql lanes' index: {refused}"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut stream = connect(host, port)?;
    let entered = request(&mut stream, &[b"INF.NS", b"USE", namespace])?;
    if entered != b"+OK\r\n" {
        return Err(format!("INF.NS USE {QL_NAMESPACE}: {}", String::from_utf8_lossy(&entered)));
    }
    preload(&mut stream, keyspace + QL_PAGE_ITEMS, |i| (format!("d:{i}"), ql_document(i).into()))
}

/// Writes documents 0 to `count`, that one out, each by `JSON.SET key $ doc`
/// down one pipelined connection. Every reply must be `+OK`: the first that is
/// not fails the fill, as on an engine whose surface was mis-detected.
fn preload<'d>(
    stream: &mut TcpStream,
    count: u64,
    document: impl Fn(u64) -> (String, Cow<'d, str>),
) -> Result<(), String> {
    let mut batch = Vec::new();
    let mut pending = 0usize;
    for i in 0..count {
        let (key, doc) = document(i);
        batch.extend_from_slice(&encode(&[b"JSON.SET", key.as_bytes(), b"$", doc.as_bytes()]));
        pending += 1;
        // Bounded batches: flush + drain replies every 512 commands so
        // neither side buffers unboundedly (L3 batching, explicit cap).
        if pending == 512 || i + 1 == count {
            stream.write_all(&batch).map_err(|e| format!("document fill write: {e}"))?;
            batch.clear();
            drain_ok(stream, pending)?;
            pending = 0;
        }
    }
    Ok(())
}

/// Read exactly `count` simple replies, requiring `+OK` for each.
fn drain_ok(stream: &mut TcpStream, count: usize) -> Result<(), String> {
    let mut reader = BufReader::new(stream);
    for _ in 0..count {
        let reply = read_reply(&mut reader)?;
        if reply != b"+OK\r\n" {
            let reply = String::from_utf8_lossy(&reply);
            return Err(format!("document fill expected +OK: {}", reply.trim()));
        }
    }
    Ok(())
}

fn connect(host: &str, port: u16) -> Result<TcpStream, String> {
    let stream =
        TcpStream::connect((host, port)).map_err(|e| format!("connect {host}:{port}: {e}"))?;
    stream.set_nodelay(true).map_err(|e| format!("nodelay: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(30))).map_err(|e| format!("timeout: {e}"))?;
    Ok(stream)
}

fn request(stream: &mut TcpStream, argv: &[&[u8]]) -> Result<Vec<u8>, String> {
    stream.write_all(&encode(argv)).map_err(|e| format!("write: {e}"))?;
    read_reply(&mut BufReader::new(stream))
}

/// Keep at most one bounded reply; leave pipelined successors in the reader.
fn read_reply(reader: &mut impl BufRead) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let mut decoder = Decoder::default();
    loop {
        let chunk = reader.fill_buf().map_err(|error| format!("read: {error}"))?;
        if chunk.is_empty() {
            return Err("connection closed mid-reply".into());
        }
        let previous = buf.len();
        let count = chunk.len().min(MAX_BYTES - previous);
        buf.extend_from_slice(&chunk[..count]);
        if let Some(end) = decoder.advance(&buf).map_err(|error| error.to_string())? {
            reader.consume(end - previous);
            buf.truncate(end);
            return Ok(buf);
        }
        reader.consume(count);
    }
}

fn encode(argv: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + argv.iter().map(|a| a.len() + 16).sum::<usize>());
    out.extend_from_slice(format!("*{}\r\n", argv.len()).as_bytes());
    for arg in argv {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// Complete frame end, incomplete input, or a terminal protocol/limit error.
pub fn reply_len(buf: &[u8]) -> Result<Option<usize>, Error> {
    Decoder::default().advance(buf)
}

#[cfg(test)]
mod tests {
    use super::bulk_text;

    #[test]
    fn buffered_reader_preserves_pipelined_replies_and_refuses_oversize_headers() {
        let mut reader = std::io::Cursor::new(b"+OK\r\n:2\r\n");
        assert_eq!(super::read_reply(&mut reader).unwrap(), b"+OK\r\n");
        assert_eq!(super::read_reply(&mut reader).unwrap(), b":2\r\n");
        let mut reader = std::io::Cursor::new(b"$999999999\r\n");
        assert!(super::read_reply(&mut reader).unwrap_err().contains("byte limit"));
    }

    #[test]
    fn empty_containers_count_toward_depth_and_payloads_are_bounded() {
        let mut reply = b"*1\r\n".repeat(super::frame::MAX_DEPTH);
        reply.extend_from_slice(b"*0\r\n");
        assert!(super::reply_len(&reply).is_err());
        let bytes = 1024 * 1024;
        let reply = format!("${bytes}\r\n{}\r\n", "x".repeat(bytes));
        assert!(super::reply_len(reply.as_bytes()).is_err());
        assert!(super::reply_len(b"$1\r\nx!!").is_err());
    }

    #[test]
    fn socket_reports_depth_refusal_instead_of_waiting_for_more_bytes() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let sender = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 64];
            assert!(stream.read(&mut request).unwrap() > 0);
            stream.write_all(&b"*1\r\n".repeat(super::frame::MAX_DEPTH + 1)).unwrap();
        });
        let error = super::command("127.0.0.1", port, &[b"PING"]).unwrap_err();
        sender.join().unwrap();
        assert!(error.contains("nesting"), "{error}");
    }

    /// One command off `reader`; `None` where the client ended, a reset
    /// included: one that refused a reply leaves the rest unread.
    fn read_command(reader: &mut impl std::io::BufRead) -> Option<Vec<Vec<u8>>> {
        let mut number = |mark: char| {
            let mut line = String::new();
            reader.read_line(&mut line).ok()?;
            line.trim().strip_prefix(mark).map(|digits| digits.parse::<usize>().unwrap())
        };
        let count = number('*')?;
        let mut words = Vec::new();
        for _ in 0..count {
            let mut line = String::new();
            reader.read_line(&mut line).ok()?;
            let mut word = vec![0; line.trim()[1..].parse::<usize>().unwrap() + 2];
            reader.read_exact(&mut word).ok()?;
            word.truncate(word.len() - 2);
            words.push(word);
        }
        Some(words)
    }

    /// Serves `connections` one after another, `reply` answering a command by
    /// the ones before it, and returns every command read.
    fn served(
        connections: usize,
        reply: impl Fn(&[Vec<Vec<u8>>], &[Vec<u8>]) -> &'static [u8] + Send + 'static,
        client: impl FnOnce(u16) -> Result<(), String>,
    ) -> (Result<(), String>, Vec<Vec<Vec<u8>>>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let mut read = Vec::new();
            for _ in 0..connections {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = std::io::BufReader::new(stream);
                while let Some(command) = read_command(&mut reader) {
                    let answer = reply(&read, &command);
                    read.push(command);
                    if reader.get_mut().write_all(answer).is_err() {
                        break;
                    }
                }
            }
            read
        });
        let ended = client(port);
        (ended, server.join().unwrap())
    }

    /// The `ql` preload: the index first, waited for, then one document of
    /// 1,024 bytes for each key memtier draws and a page past the last.
    #[test]
    fn the_query_preload_holds_a_full_page_at_every_key() {
        let reply = |before: &[Vec<Vec<u8>>], command: &[Vec<u8>]| -> &'static [u8] {
            match command[0].as_slice() {
                b"INF.QL" if before.iter().any(|read| read[0] == b"INF.QL") => b"*0\r\n",
                b"INF.QL" => b"-ERR no key condition names the primary key or a ready index\r\n",
                _ => b"+OK\r\n",
            }
        };
        let (ended, read) = served(5, reply, |port| super::ql_fill("127.0.0.1", port, 1_000));
        assert_eq!(ended, Ok(()));
        let line = |command: &[Vec<u8>]| String::from_utf8(command.join(&b' ')).unwrap();
        let head: Vec<String> = read[..5].iter().map(|command| line(command)).collect();
        let page = "INF.QL SELECT * FROM docs WHERE n >= 0";
        assert_eq!(
            head,
            [
                "INF.NS CREATE docs MODE memory",
                "INF.IDX CREATE n ON docs PATH $.n TYPE i64",
                page,
                page,
                "INF.NS USE docs",
            ]
        );
        assert_eq!(read.len() - 5, 1_100, "keys 0 to 1000, and 99 past it");
        for (i, command) in read[5..].iter().enumerate() {
            assert_eq!(command[..3].concat(), format!("JSON.SETd:{i}$").into_bytes());
            assert!(command[3].starts_with(format!("{{\"n\":{i},\"pad\":\"x").as_bytes()));
            assert_eq!(command[3].len(), super::QL_DOCUMENT_BYTES);
        }
    }

    /// A namespace and an index an earlier lane left are used again; refused
    /// for any other reason, each ends the fill at once.
    #[test]
    fn a_refusal_ends_the_query_preload_unless_what_it_creates_stands() {
        let fill = |port| super::ql_fill("127.0.0.1", port, 10);
        let again = |_: &[Vec<Vec<u8>>], command: &[Vec<u8>]| -> &'static [u8] {
            match command[0].as_slice() {
                b"INF.NS" if command[1] == b"CREATE" => b"-ERR namespace already exists\r\n",
                b"INF.IDX" => b"-ERR index name exists\r\n",
                b"INF.QL" => b"*0\r\n",
                _ => b"+OK\r\n",
            }
        };
        let (ended, read) = served(4, again, fill);
        assert_eq!((ended, read.len()), (Ok(()), 3 + 1 + 110));
        for refused in ["INF.NS", "INF.IDX", "INF.QL"] {
            let reply = move |_: &[Vec<Vec<u8>>], command: &[Vec<u8>]| -> &'static [u8] {
                let named = command[0] == refused.as_bytes();
                if named { b"-ERR no such thing\r\n" } else { b"+OK\r\n" }
            };
            let sent = ["INF.NS", "INF.IDX", "INF.QL"].iter().position(|at| *at == refused);
            let (ended, read) = served(sent.unwrap() + 1, reply, fill);
            assert!(ended.unwrap_err().contains("no such thing"), "{refused}");
            assert_eq!(read.last().unwrap()[0], refused.as_bytes());
        }
    }

    /// memtier draws its keys from 0 to the key space, both ends in, and
    /// every one holds the JSON lanes' document.
    #[test]
    fn the_json_preload_reaches_the_last_key_drawn() {
        let reply = |_: &[Vec<Vec<u8>>], _: &[Vec<u8>]| -> &'static [u8] { b"+OK\r\n" };
        for keyspace in [1, 511, 512] {
            let (ended, read) =
                served(1, reply, |port| super::json_fill("127.0.0.1", port, keyspace, "{}"));
            assert_eq!(ended, Ok(()));
            assert_eq!(read.len() as u64, keyspace + 1);
            assert_eq!(read[keyspace as usize][1], format!("k:{keyspace}").into_bytes());
        }
        let refuse = |_: &[Vec<Vec<u8>>], _: &[Vec<u8>]| -> &'static [u8] { b"-OOM full\r\n" };
        let (ended, _) = served(1, refuse, |port| super::json_fill("127.0.0.1", port, 1, "{}"));
        assert!(ended.unwrap_err().contains("-OOM full"));
    }

    #[test]
    fn decodes_info_bulk_payload_exactly() {
        assert_eq!(bulk_text(b"$6\r\na:1\r\nb\r\n").unwrap(), "a:1\r\nb");
        assert!(bulk_text(b"+OK\r\n").is_err());
        assert!(bulk_text(b"$4\r\nabc\r\n").is_err());
    }

    /// F-L18-07 (review of 2026-08-30): a reply nested past the depth cap
    /// is refused with a depth error, never a stack
    /// overflow.
    #[test]
    fn framing_past_the_cap_is_refused() {
        let deep = b"*1\r\n".repeat(200_000);
        assert_eq!(super::reply_len(&deep), Err(super::Error::DepthLimit));
        let mut at_cap = b"*1\r\n".repeat(super::frame::MAX_DEPTH);
        at_cap.extend_from_slice(b":1\r\n");
        assert_eq!(super::reply_len(&at_cap), Ok(Some(at_cap.len())));
        let mut past = b"*1\r\n".repeat(super::frame::MAX_DEPTH + 1);
        past.extend_from_slice(b":1\r\n");
        assert_eq!(super::reply_len(&past), Err(super::Error::DepthLimit));
    }
}
