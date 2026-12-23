//! A close runs the bytes its client handed over, at the binary (ADR-0196
//! and its A1; ADR-0123 A2). A client that ends its stream (a FIN) is
//! answered for every command read before the end, then closed; a client
//! whose socket is gone (a reset) has those commands run, unanswered; a
//! cell stalled by `DEBUG SLEEP` runs them once the stall ends, though the
//! close came during it. Each test starts its own node and reads the store
//! back over a fresh connection. A stopped process (`SIGSTOP`) reads
//! nothing, so the bytes and the end of the stream reach the node at one
//! reap once it runs again: the deterministic shape of a client whose last
//! command and FIN share one completion pass. Linux: the receive buffer and
//! the reset are set with `setsockopt`.
#![cfg(target_os = "linux")]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and a data directory, not cell code"
)]
#![allow(
    clippy::disallowed_types,
    reason = "test target: the node's stderr file and the signal commands, not cell code"
)]

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;

use node::{Node, NodeBinary};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

struct Server {
    child: Node,
    port: u16,
    stderr: PathBuf,
    dir: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        // A stopped process must run again before it can die of its kill.
        let _ = signal(self.child.id(), "-CONT");
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Server {
    /// A node of `cells` cells, every cell reachable through the accept
    /// hand-off, on a data directory of its own.
    fn spawn(cells: u16, name: &str) -> Server {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/e2e-close-bytes")
            .join(format!("{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("data dir");
        let stderr = dir.join("stderr");
        // `--port 0`: the node binds a port of the kernel's choosing and
        // prints it, so no probe's port is lost to a concurrent binder.
        let child = NodeBinary::built()
            .command()
            .args(["--port", "0", "--cells", &cells.to_string()])
            .args(["--accept-handoff", "on", "--device-probe", "off", "--data-dir"])
            .arg(dir.join("data"))
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")))
            .spawn()
            .expect("spawn infinityd");
        let mut server = Server { child, port: 0, stderr, dir };
        let deadline = hang::Deadline::hang("the node's boot");
        loop {
            if let Some(status) = server.child.try_wait().expect("try_wait") {
                panic!("infinityd exited during boot: {status} — {}", server.text());
            }
            let text = server.text();
            if let Some(port) = text
                .lines()
                .find_map(|line| line.strip_prefix("infinityd: listening on "))
                .and_then(|port| port.trim().parse().ok())
                && text.contains("control: recovery complete")
                && TcpStream::connect(("127.0.0.1", port)).is_ok()
            {
                server.port = port;
                return server;
            }
            deadline.check(|| format!("infinityd never came up: {text}"));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        stream.set_read_timeout(Some(hang::HANG)).expect("timeout");
        stream.set_nodelay(true).expect("nodelay");
        stream
    }

    /// A connection the node has answered one `PING` on, so it holds it.
    fn connect_held(&self) -> Held {
        let mut stream = self.connect();
        assert_eq!(call(&mut stream, &[b"PING"]), b"+PONG\r\n", "the node holds the connection");
        Held(stream)
    }

    /// Stops the process: it reads nothing until [`Server::resume`].
    fn stop(&self) {
        assert!(signal(self.child.id(), "-STOP"), "SIGSTOP");
    }

    fn resume(&self) {
        assert!(signal(self.child.id(), "-CONT"), "SIGCONT");
    }
}

/// Sends `signal` (`-STOP`, `-CONT`) to `pid` with `kill(1)`.
fn signal(pid: u32, signal: &str) -> bool {
    Command::new("kill")
        .args([signal, &pid.to_string()])
        .status()
        .is_ok_and(|status| status.success())
}

fn wire(parts: &[&[u8]]) -> Vec<u8> {
    let mut wire = format!("*{}\r\n", parts.len()).into_bytes();
    for part in parts {
        wire.extend_from_slice(format!("${}\r\n", part.len()).as_bytes());
        wire.extend_from_slice(part);
        wire.extend_from_slice(b"\r\n");
    }
    wire
}

/// The names `prefix:0` to `prefix:{count - 1}`.
fn names(prefix: &str, count: usize) -> Vec<String> {
    (0..count).map(|n| format!("{prefix}:{n}")).collect()
}

/// A `SET` of every name, pipelined.
fn sets(names: &[String]) -> Vec<u8> {
    names.iter().flat_map(|name| wire(&[b"SET", name.as_bytes(), b"1"])).collect()
}

/// `n` `+OK` replies.
fn oks(n: usize) -> Vec<u8> {
    b"+OK\r\n".repeat(n)
}

/// How a read to the end ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// The server's FIN.
    Fin,
    /// The server's reset.
    Reset,
}

/// Every byte the server sends until it closes, and how it closed. A read
/// past [`hang::HANG`] is a hang: the server never closed.
fn read_to_end(stream: &mut TcpStream, what: &str) -> (Vec<u8>, End) {
    let mut delivered = Vec::new();
    let mut chunk = vec![0u8; 1 << 16];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return (delivered, End::Fin),
            Ok(n) => delivered.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {
                return (delivered, End::Reset);
            }
            Err(e) => {
                panic!("{what}: the server never closed after {} bytes ({e})", delivered.len())
            }
        }
    }
}

/// One reply line, then a bulk's payload when the line opens one.
#[track_caller]
fn reply(stream: &mut TcpStream) -> Vec<u8> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while !line.ends_with(b"\r\n") {
        hang::read_reply(stream, &mut byte);
        line.push(byte[0]);
    }
    if line[0] == b'$' && !line.starts_with(b"$-1") {
        let len: usize =
            std::str::from_utf8(&line[1..line.len() - 2]).expect("utf8").parse().expect("len");
        let mut payload = vec![0u8; len + 2];
        hang::read_reply(stream, &mut payload);
        line.extend_from_slice(&payload);
    }
    line
}

fn call(stream: &mut TcpStream, parts: &[&[u8]]) -> Vec<u8> {
    stream.write_all(&wire(parts)).expect("write");
    reply(stream)
}

/// How many of `names` exist, counted by `EXISTS` in batches of 500.
fn existing(server: &Server, ns: Option<&[u8]>, names: &[String]) -> usize {
    let mut reader = server.connect();
    if let Some(ns) = ns {
        assert_eq!(call(&mut reader, &[b"INF.NS", b"USE", ns]), b"+OK\r\n", "USE");
    }
    let mut count = 0;
    for batch in names.chunks(500) {
        let mut parts: Vec<&[u8]> = vec![b"EXISTS"];
        parts.extend(batch.iter().map(String::as_bytes));
        let line = call(&mut reader, &parts);
        let text = std::str::from_utf8(&line).expect("an integer reply");
        count += text.trim_start_matches(':').trim_end().parse::<usize>().expect("a count");
    }
    count
}

/// Polls until every one of `names` exists, or the hang bound passes.
fn assert_all_land(server: &Server, ns: Option<&[u8]>, names: &[String], what: &str) {
    let deadline = hang::Deadline::hang("the closed connection's writes");
    loop {
        let count = existing(server, ns, names);
        if count == names.len() {
            return;
        }
        deadline
            .check(|| format!("{what}: {count} of {} names were set after the close", names.len()));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Sets the socket option `option` of `stream` to `value`.
fn set_option<T>(stream: &TcpStream, option: libc::c_int, value: &T) {
    let len = libc::socklen_t::try_from(std::mem::size_of::<T>()).expect("a small option");
    // SAFETY: `stream` owns an open socket for the call's whole duration, and
    // `value` is a live, initialised `T` of `len` bytes that setsockopt only
    // reads; neither pointer is kept past the call.
    let status = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            std::ptr::from_ref(value).cast(),
            len,
        )
    };
    assert_eq!(status, 0, "setsockopt {option}: {}", std::io::Error::last_os_error());
}

/// A connection the node holds ([`Server::connect_held`]): only one may be
/// reset, since a reset of one still in the listen backlog can drop it,
/// bytes and all, before the node accepts it, and its bytes never run.
struct Held(TcpStream);

/// Closes `stream` with a reset: `SO_LINGER` 0, then the close.
fn reset(stream: Held) {
    let Held(stream) = stream;
    set_option(&stream, libc::SO_LINGER, &libc::linger { l_onoff: 1, l_linger: 0 });
    drop(stream);
}

/// Sets the receive buffer of `stream` to `bytes`.
fn small_receive_buffer(stream: &TcpStream, bytes: libc::c_int) {
    set_option(stream, libc::SO_RCVBUF, &bytes);
}

/// `CLIENT LIST` read from a fresh connection.
fn client_list(server: &Server) -> String {
    let mut probe = server.connect();
    String::from_utf8(call(&mut probe, &[b"CLIENT", b"LIST"])).expect("CLIENT LIST is text")
}

/// `CLIENT LIST` of the cell that holds client `id` (an id is `cell << 48 |
/// seq`): the list is the cell's own, so a probe is read only once it lands
/// on that cell, at most 64 tries.
fn client_list_of(server: &Server, id: &str) -> String {
    let cell = id.parse::<u64>().expect("a client id") >> 48;
    for _ in 0..64 {
        let mut probe = server.connect();
        let own = call(&mut probe, &[b"CLIENT", b"ID"]);
        let own = std::str::from_utf8(&own).expect("text").trim_start_matches(':').trim_end();
        if own.parse::<u64>().expect("a client id") >> 48 == cell {
            let list = call(&mut probe, &[b"CLIENT", b"LIST"]);
            return String::from_utf8(list).expect("CLIENT LIST is text");
        }
    }
    panic!("no probe of 64 reached cell {cell}");
}

/// Whether `CLIENT LIST` holds a row of client `id`.
fn has_row(list: &str, id: &str) -> bool {
    list.lines().any(|line| line.contains(&format!("id={id} ")))
}

/// A `SET` and the FIN written while the process is stopped reach the node
/// at one reap: the command is run and answered, then the connection
/// closes, and a fresh client reads the value.
#[test]
fn a_set_written_with_its_fin_is_run_and_answered() {
    let server = Server::spawn(2, "pre-eof");
    let mut writer = server.connect();
    server.stop();
    writer.write_all(&wire(&[b"SET", b"pre-eof", b"v"])).expect("write");
    writer.shutdown(Shutdown::Write).expect("FIN");
    server.resume();
    let (delivered, end) = read_to_end(&mut writer, "the writer");
    assert_all_land(&server, None, &["pre-eof".to_string()], "the SET written with its FIN");
    assert_eq!(delivered, b"+OK\r\n", "the writer read {:?}", String::from_utf8_lossy(&delivered));
    assert_eq!(end, End::Fin, "the answered client is closed with a FIN");
}

/// HC1: 100 and then 5,000 pipelined `SET`s and the FIN, the node running:
/// every reply, then the FIN, and every name set. With the node running,
/// the data's reap may come iterations before the FIN's, so this reading is
/// the wire's witness, not the deterministic red (HC2 is).
#[test]
fn a_half_closed_pipeline_is_answered_then_closed() {
    let server = Server::spawn(2, "hc1");
    for (prefix, count) in [("hc1-small", 100), ("hc1-large", 5_000)] {
        let names = names(prefix, count);
        let mut client = server.connect();
        client.write_all(&sets(&names)).expect("write");
        client.shutdown(Shutdown::Write).expect("FIN");
        let (delivered, end) = read_to_end(&mut client, prefix);
        assert_all_land(&server, None, &names, prefix);
        assert!(
            delivered == oks(count),
            "{prefix}: {} reply bytes of {} for {count} SETs",
            delivered.len(),
            oks(count).len()
        );
        assert_eq!(end, End::Fin, "{prefix}: closed by a FIN after its replies");
    }
}

/// HC2: the same with the node stopped until the FIN is written, so the
/// data and the FIN share one reap: the deterministic red of the half-close.
#[test]
fn a_half_closed_pipeline_reaped_with_its_fin_is_answered() {
    let server = Server::spawn(2, "hc2");
    for (prefix, count) in [("hc2-small", 100), ("hc2-large", 5_000)] {
        let names = names(prefix, count);
        let mut client = server.connect();
        server.stop();
        client.write_all(&sets(&names)).expect("write");
        client.shutdown(Shutdown::Write).expect("FIN");
        server.resume();
        let (delivered, end) = read_to_end(&mut client, prefix);
        assert_all_land(&server, None, &names, prefix);
        assert!(
            delivered == oks(count),
            "{prefix}: {} reply bytes of {} for {count} SETs",
            delivered.len(),
            oks(count).len()
        );
        assert_eq!(end, End::Fin, "{prefix}: closed by a FIN after its replies");
    }
}

/// HC4: 1,500 `SET`s, `QUIT`, 2,000 `SET`s and the FIN: the 1,500 and the
/// `QUIT` are answered, then a FIN (ADR-0196 D6.2); nothing behind the
/// `QUIT` runs.
#[test]
fn a_quit_inside_a_half_closed_pipeline_ends_it() {
    let server = Server::spawn(2, "hc4");
    let before = names("hc4-a", 1_500);
    let behind = names("hc4-b", 2_000);
    let mut bytes = sets(&before);
    bytes.extend(wire(&[b"QUIT"]));
    bytes.extend(sets(&behind));
    let mut client = server.connect();
    client.write_all(&bytes).expect("write");
    client.shutdown(Shutdown::Write).expect("FIN");
    let (delivered, end) = read_to_end(&mut client, "hc4");
    assert_all_land(&server, None, &before, "hc4: the SETs before the QUIT");
    assert_eq!(existing(&server, None, &behind), 0, "hc4: a SET behind the QUIT ran");
    assert!(
        delivered == oks(1_501),
        "hc4: {} reply bytes of {} (1,500 SETs and the QUIT)",
        delivered.len(),
        oks(1_501).len()
    );
    assert_eq!(end, End::Fin, "hc4: closed by a FIN (ADR-0196 D6.2)");
}

/// Eight `GET`s of a 1 MiB value and the FIN from a client whose receive
/// buffer is 64 KiB and that reads nothing for 0.5 s, so the replies wait on
/// the socket (`quit` adds a `QUIT` before the FIN). Returns the bytes read,
/// how the stream ended, and whether `CLIENT LIST` held the client's row
/// 0.2 s after the FIN and after its end.
fn slow_half_closed_reader(server: &Server, quit: bool) -> (Vec<u8>, End, bool, bool) {
    let mut setup = server.connect();
    assert_eq!(call(&mut setup, &[b"SET", b"big", &vec![b'b'; 1 << 20]]), b"+OK\r\n");
    let mut client = server.connect();
    small_receive_buffer(&client, 64 * 1024);
    let id = call(&mut client, &[b"CLIENT", b"ID"]);
    let id = std::str::from_utf8(&id).expect("text").trim_start_matches(':').trim_end().to_string();
    let mut bytes: Vec<u8> = (0..8).flat_map(|_| wire(&[b"GET", b"big"])).collect();
    if quit {
        bytes.extend(wire(&[b"QUIT"]));
    }
    client.write_all(&bytes).expect("write");
    client.shutdown(Shutdown::Write).expect("FIN");
    std::thread::sleep(Duration::from_millis(200));
    let during = has_row(&client_list_of(server, &id), &id);
    std::thread::sleep(Duration::from_millis(300));
    let (delivered, end) = read_to_end(&mut client, "the slow reader");
    let after = has_row(&client_list_of(server, &id), &id);
    (delivered, end, during, after)
}

/// One `GET big` reply: the bulk header and the 1 MiB payload.
const BIG_REPLY_BYTES: usize = "$1048576\r\n".len() + (1 << 20) + 2;

/// HC5 and HC8: every byte of the eight replies, 8,388,704, then the end of
/// stream (D6.4: Redis drops them at 1,064,944); the client's row is listed
/// while its replies are unsent and gone after its end (D6.5).
#[test]
fn a_slow_half_closed_reader_reads_every_reply() {
    let server = Server::spawn(2, "hc5");
    let (delivered, end, during, after) = slow_half_closed_reader(&server, false);
    // One verdict over the four readings, so a failing run reports them all:
    // the bytes and the end, and the row while replies are unsent and after.
    let owed = 8 * BIG_REPLY_BYTES;
    let read = delivered.len();
    assert!(
        read == owed && end == End::Fin && during && !after,
        "hc5: {read} of {owed} bytes read, then {end:?} (owed every byte, then Fin); hc8: the \
         row listed while replies are unsent {during} (owed true), after the end {after} (owed \
         false)"
    );
}

/// HC10: the same client sends `QUIT` before its FIN: the eight replies,
/// then the `QUIT`'s `+OK` (D6.4: Redis drops it), then the end.
#[test]
fn a_slow_reader_that_quits_before_its_fin_reads_every_reply() {
    let server = Server::spawn(2, "hc10");
    let (delivered, end, during, after) = slow_half_closed_reader(&server, true);
    assert_eq!(delivered.len(), 8 * BIG_REPLY_BYTES + 5, "hc10: the bytes read before the end");
    assert!(delivered.ends_with(b"+OK\r\n"), "hc10: the QUIT's +OK follows the eight replies");
    assert_eq!(end, End::Fin, "hc10: closed by a FIN after its replies");
    assert!(during, "hc10: the client's row left CLIENT LIST with replies unsent");
    assert!(!after, "hc10: the closed client's row is still listed");
}

/// HC9: 100 `SET`s, then a reset (`SO_LINGER` 0), with the node stopped:
/// every name is set though no reply can reach the client.
#[test]
fn a_reset_pipeline_is_run_unanswered() {
    let server = Server::spawn(2, "hc9");
    let names = names("hc9", 100);
    let client = server.connect_held();
    let mut writer = client.0.try_clone().expect("clone");
    server.stop();
    writer.write_all(&sets(&names)).expect("write");
    drop(writer);
    reset(client);
    server.resume();
    assert_all_land(&server, None, &names, "hc9: the SETs sent before the reset");
}

/// A connection bound by `INF.NS USE`, so every command rides its pump:
/// 1,000 `SET`s, then a reset with the node stopped. The queue still runs
/// after `Closed`, unanswered.
#[test]
fn a_namespace_bound_reset_runs_its_queue() {
    let server = Server::spawn(2, "queue");
    let mut setup = server.connect();
    assert_eq!(
        call(&mut setup, &[b"INF.NS", b"CREATE", b"queued", b"MODE", b"memory"]),
        b"+OK\r\n"
    );
    // One hash tag, so every name has one owner and a batch `EXISTS` is one
    // cell's.
    let names = names("{queue}", 1_000);
    let mut client = server.connect_held();
    assert_eq!(call(&mut client.0, &[b"INF.NS", b"USE", b"queued"]), b"+OK\r\n");
    server.stop();
    client.0.write_all(&sets(&names)).expect("write");
    reset(client);
    server.resume();
    assert_all_land(&server, Some(b"queued"), &names, "the bound client's SETs");
}

/// A document past what both sockets hold, asked for from the other cell by a
/// client that does not read, `GET`s of a 60 KB value and a `QUIT` behind it.
/// `FLUSHALL` once its first byte arrived takes the document from under its
/// stream: the client reads a prefix of the document, then the end, and no
/// byte of the replies behind it, which its frame would count in (ADR-0249
/// D4). `DEL` there leaves every reply whole.
#[test]
fn a_document_flushed_under_its_reader_ends_at_its_cut() {
    const DOCUMENT_BYTES: usize = 12_000_000;
    let server = Server::spawn(2, "cut-stream");
    // Each place of the text names itself.
    let text: String = (0..DOCUMENT_BYTES / 8).map(|at| format!("{at:07} ")).collect();
    let document = format!("\"{text}\"").into_bytes();
    let value = vec![b'Z'; 60_000];
    for (taker, whole) in [(&[&b"FLUSHALL"[..]][..], false), (&[b"DEL", b"foo", b"bar"], true)] {
        let mut writer = server.connect();
        for key in [&b"foo"[..], b"bar"] {
            let set = call(&mut writer, &[b"JSON.SET", key, b"$", &document]);
            assert_eq!(set, b"+OK\r\n", "the document is set");
        }
        assert_eq!(call(&mut writer, &[b"SET", b"value", &value]), b"+OK\r\n");
        let mut client = server.connect();
        // Far under the document, and room enough that a whole reply is read fast.
        small_receive_buffer(&client, 1 << 18);
        let id = String::from_utf8(call(&mut client, &[b"CLIENT", b"ID"])).expect("text");
        let id = id.trim_start_matches(':').trim_end().parse::<u64>().expect("a client id");
        // `foo` is cell 1's and `bar` cell 0's.
        let remote: &[u8] = if id >> 48 == 0 { b"foo" } else { b"bar" };
        let mut request = wire(&[b"JSON.GET", remote]);
        request.extend(wire(&[b"GET", b"value"]).repeat(4));
        request.extend(wire(&[b"QUIT"]));
        client.write_all(&request).expect("write");
        let mut first = [0u8; 1];
        hang::read_reply(&mut client, &mut first);
        call(&mut writer, taker);
        let (mut delivered, end) = read_to_end(&mut client, "the client");
        delivered.splice(0..0, first);
        let mut own = format!("${}\r\n", document.len()).into_bytes();
        own.extend([&document[..], b"\r\n"].concat());
        let same = own.iter().zip(&delivered).take_while(|(own, read)| own == read).count();
        let next = String::from_utf8_lossy(&delivered[same..delivered.len().min(same + 24)]);
        if whole {
            assert_eq!(same, own.len(), "a deleted document's reply is whole, not {next:?} next");
            assert!(delivered.ends_with(b"Z\r\n+OK\r\n"), "the replies behind it follow");
        } else {
            assert!(same > 60_000, "engagement: a chunk was read, and not {same} B");
            assert!(same < own.len(), "engagement: the document is past both sockets");
            assert_eq!(delivered.len(), same, "cut-stream-followed: {next:?} at byte {same}");
        }
        assert_eq!(end, End::Fin, "closed by a FIN");
    }
}

/// The stall variant, one cell: client A sends `DEBUG SLEEP 1`; 0.2 s in,
/// client B sends `CLIENT SETNAME ghost`, 100 `SET`s and its FIN, and
/// client C sends `CLIENT SETNAME ghost2`, 100 `SET`s and a reset. After
/// A's `+OK` every name is set, B reads its 101 `+OK`s then the end, and
/// neither name is a `CLIENT LIST` row (ADR-0196 HC3, A1's HC9).
#[test]
fn a_stall_runs_the_bytes_of_connections_closed_during_it() {
    let server = Server::spawn(1, "stall");
    let mut sleeper = server.connect();
    let mut fin = server.connect();
    let reset_client = server.connect_held();
    let fin_names = names("stall-fin", 100);
    let reset_names = names("stall-reset", 100);
    sleeper.write_all(&wire(&[b"DEBUG", b"SLEEP", b"1"])).expect("write");
    std::thread::sleep(Duration::from_millis(200));
    let mut bytes = wire(&[b"CLIENT", b"SETNAME", b"ghost"]);
    bytes.extend(sets(&fin_names));
    fin.write_all(&bytes).expect("write");
    fin.shutdown(Shutdown::Write).expect("FIN");
    let mut bytes = wire(&[b"CLIENT", b"SETNAME", b"ghost2"]);
    bytes.extend(sets(&reset_names));
    let mut writer = reset_client.0.try_clone().expect("clone");
    writer.write_all(&bytes).expect("write");
    drop(writer);
    reset(reset_client);
    assert_eq!(reply(&mut sleeper), b"+OK\r\n", "the sleeper's +OK");
    assert_all_land(&server, None, &fin_names, "the FIN client's SETs");
    assert_all_land(&server, None, &reset_names, "the reset client's SETs");
    let (delivered, end) = read_to_end(&mut fin, "the FIN client");
    assert!(
        delivered == oks(101),
        "the FIN client read {} reply bytes of {}",
        delivered.len(),
        oks(101).len()
    );
    assert_eq!(end, End::Fin, "the FIN client is closed with a FIN after its replies");
    let list = client_list(&server);
    assert!(!list.contains("name=ghost "), "a closed client's name is listed: {list}");
    assert!(!list.contains("name=ghost2 "), "a reset client's name is listed: {list}");
}

/// A `SET` of a key of each cell, then a frame whose bulk length is not a
/// number, written in one piece while the node is stopped, so the three
/// reach it at one reap: whichever cell holds the connection, one `SET` is
/// remote and its reply is owed when PARSE meets the error (`foo` is slot
/// 12,182, cell 1's; `bar` slot 5,061, cell 0's). The two `+OK`s, then the
/// error, then the end; both keys are set.
#[test]
fn protocol_error_after_deferred() {
    let server = Server::spawn(2, "protocol-order");
    let mut client = server.connect();
    let mut bytes = wire(&[b"SET", b"foo", b"1"]);
    bytes.extend(wire(&[b"SET", b"bar", b"1"]));
    bytes.extend_from_slice(b"*1\r\n$x\r\n");
    server.stop();
    client.write_all(&bytes).expect("write");
    server.resume();
    let (delivered, end) = read_to_end(&mut client, "the client");
    assert_all_land(&server, None, &["foo".to_string(), "bar".to_string()], "the two SETs");
    assert_eq!(
        String::from_utf8_lossy(&delivered),
        "+OK\r\n+OK\r\n-ERR Protocol error: invalid bulk length\r\n",
        "reply-order: the replies owed before the error, then the error"
    );
    assert_eq!(end, End::Fin, "closed by a FIN after the error");
}
