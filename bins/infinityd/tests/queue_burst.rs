//! A pipeline past its connection's queue mark, at the binary on its real ring (ADR-0229 D7): the
//! cell stops parsing before the command its queue does not admit, so the queue holds at most the
//! mark less one and one frame; what arrived after the stop is kept and parsed once the queue
//! drained; and the client reads one reply a command, in order. The client writes from one thread
//! without reading and reads from another.
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and a data directory, not cell code"
)]
#![allow(clippy::disallowed_types, reason = "test target: the node's stderr file, not cell code")]

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use inf_server::limits::CONN_QUEUE_BYTES_HIGH_WATER;
use node::{Node, NodeBinary};

/// `SET`s of values at the byte mark: from the first key the other cell holds the pump owes a
/// reply, and each later `SET` crosses the mark alone, a stop and a resume a command.
const LARGE: Burst = Burst { sets: 48, value_bytes: 1 << 20 };
/// `SET`s smaller than a receive buffer: a parse that ran a buffer past the mark, or parsed one
/// that came after the stop, would queue more than the mark and one frame. A `SET` and its `ECHO`
/// average past 1 KiB an entry, so the queue meets its bytes' mark before its count's.
const SMALL: Burst = Burst { sets: 10_000, value_bytes: 2500 };
/// Bursts a run sends until one meets the mark: whether one does is the race of two cells.
const BURSTS_MAX: usize = 16;

/// `SET`s, each followed by an `ECHO` of its number, their keys spread over both cells.
#[derive(Clone, Copy)]
struct Burst {
    sets: usize,
    value_bytes: usize,
}

/// The bytes a checkpoint's durable namespace takes in before each held burst, and the `SET`s of
/// the burst: 24 MiB of frames whose flat bytes are one receive buffer, so the byte mark is a
/// whole count of them and one more passes the bound.
const LOADED: Burst = Burst { sets: 128, value_bytes: 64 << 10 };
const HELD_SETS: usize = 6_144;
const RECV_BUFFER_BYTES: usize = 4_096;

struct Server {
    child: Node,
    port: u16,
    dir: PathBuf,
    /// Whether the kernel receives ahead of the cell's reap, into buffers it was provided, by the
    /// boot's own line: io_uring's multishot receive does. kqueue's arms once too, and reads one
    /// buffer at a readiness, so nothing comes after its disarm.
    ahead: bool,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Which receive a node's ring arms.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Receive {
    /// The one its kernel offers.
    Probed,
    /// A oneshot one, whose take holds one buffer of a connection.
    Oneshot,
}

impl Server {
    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        stream.set_read_timeout(Some(hang::HANG)).expect("timeout");
        stream
    }

    /// A connection on `cell`: the kernel places each new one.
    fn connect_to(&self, cell: u64) -> TcpStream {
        let deadline = hang::Deadline::hang("a connection on the client's cell");
        loop {
            let mut stream = self.connect();
            if info(&mut stream, "server", "cell") == cell {
                return stream;
            }
            deadline.check(|| format!("no connection reached cell {cell}"));
        }
    }
}

/// A node of two cells on a data directory of its own.
fn spawn(name: &str, receive: Receive) -> Server {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-queue-burst")
        .join(format!("{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("data dir");
    let stderr = dir.join("stderr");
    let command = NodeBinary::built().command();
    let command = match receive {
        Receive::Probed => command,
        Receive::Oneshot => command.env("INF_URING_FORCE_DEGRADED", "1"),
    };
    let child = command
        .args(["--port", "0", "--cells", "2", "--device-probe", "off", "--data-dir"])
        .arg(dir.join("data"))
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")))
        .spawn()
        .expect("spawn infinityd");
    let mut server = Server { child, port: 0, dir, ahead: false };
    let deadline = hang::Deadline::hang("the node's boot");
    loop {
        let text = std::fs::read_to_string(&stderr).unwrap_or_default();
        if let Some(status) = server.child.try_wait().expect("try_wait") {
            panic!("infinityd exited during boot: {status}: {text}");
        }
        let port = text.lines().find_map(|line| line.strip_prefix("infinityd: listening on "));
        if let Some(port) = port.and_then(|port| port.trim().parse().ok())
            && text.contains("control: recovery complete")
        {
            server.port = port;
            server.ahead = text.contains("provided_buffers: true");
            return server;
        }
        deadline.check(|| format!("infinityd never came up: {text}"));
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn frame(argv: &[&[u8]]) -> Vec<u8> {
    let mut bytes = format!("*{}\r\n", argv.len()).into_bytes();
    for arg in argv {
        bytes.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        bytes.extend_from_slice(arg);
        bytes.extend_from_slice(b"\r\n");
    }
    bytes
}

fn key(number: usize) -> Vec<u8> {
    format!("burst:{number:05}").into_bytes()
}

/// A `SET`'s flat bytes but its value's: an argument count, three end offsets, the name and a key.
const SET_FLAT_BYTES: usize = 4 + 4 * 3 + b"SET".len() + b"burst:00000".len();

/// The cell's own counter `name`, read by `INFO` on `stream`'s connection.
fn counter(stream: &mut TcpStream, name: &str) -> u64 {
    info(stream, "tripwires", name)
}

/// The number `name` of `INFO section`, read on `stream`'s connection.
fn info(stream: &mut TcpStream, section: &str, name: &str) -> u64 {
    stream.write_all(&frame(&[b"INFO", section.as_bytes()])).expect("write INFO");
    let mut text = Vec::new();
    let mut byte = [0u8; 1];
    while !text.ends_with(b"\r\n") {
        stream.read_exact(&mut byte).expect("INFO's header");
        text.push(byte[0]);
    }
    let header = String::from_utf8(text).expect("a header line");
    let length: usize = header.trim_start_matches('$').trim().parse().expect("a bulk length");
    let mut body = vec![0u8; length + 2];
    stream.read_exact(&mut body).expect("INFO's body");
    let body = String::from_utf8(body).expect("INFO is text");
    let line = body.lines().find_map(|line| line.strip_prefix(&format!("{name}:")));
    line.unwrap_or_else(|| panic!("INFO has no {name}: {body}")).trim().parse().expect("a count")
}

/// Bursts on one connection until its queue met the mark: each burst's replies, one a command, in
/// order, and the queue's bound.
fn bounded_kept_and_answered_in_order(name: &str, burst: Burst) {
    let Burst { sets, value_bytes } = burst;
    let server = spawn(name, Receive::Probed);
    let mut reader = server.connect();
    let mut expected = Vec::new();
    for number in 0..sets {
        let digits = number.to_string();
        expected.extend_from_slice(format!("+OK\r\n${}\r\n{digits}\r\n", digits.len()).as_bytes());
    }
    let bound = CONN_QUEUE_BYTES_HIGH_WATER - 1 + (SET_FLAT_BYTES + value_bytes) as u64;
    let met = (0..BURSTS_MAX).any(|_| {
        let mut writer = reader.try_clone().expect("a second handle");
        let sender = std::thread::spawn(move || {
            let value = vec![b'v'; value_bytes];
            for number in 0..sets {
                writer.write_all(&frame(&[b"SET", &key(number), &value])).expect("write SET");
                let echo = frame(&[b"ECHO", number.to_string().as_bytes()]);
                writer.write_all(&echo).expect("write ECHO");
            }
        });
        let mut replies = vec![0u8; expected.len()];
        reader.read_exact(&mut replies).expect("one reply a command");
        sender.join().expect("the sender");
        assert!(replies == expected, "one reply a command, in order");
        let peak = counter(&mut reader, "conn_queue_bytes_max");
        assert!(peak <= bound, "queue-bound: {peak} B, past the mark and one frame, {bound} B");
        peak >= CONN_QUEUE_BYTES_HIGH_WATER
    });
    assert!(met, "engagement: no burst's queue met its mark");
    assert!(counter(&mut reader, "conn_stops") > 0, "engagement: the reader stopped");
    assert!(counter(&mut reader, "resume_laps") > 0, "engagement: a resume pass ran whole");
    reader.write_all(&frame(&[b"DBSIZE"])).expect("write DBSIZE");
    let mut size = format!(":{sets}\r\n").into_bytes();
    let whole = size.clone();
    reader.read_exact(&mut size).expect("DBSIZE's reply");
    assert_eq!(size, whole, "every SET ran");
}

#[test]
fn a_burst_past_the_mark_is_bounded_kept_and_answered_in_order() {
    bounded_kept_and_answered_in_order("large", LARGE);
}

#[test]
fn a_burst_of_frames_under_a_buffer_stops_within_one_of_the_mark() {
    bounded_kept_and_answered_in_order("small", SMALL);
}

/// Commands on `stream` from one thread, their `+OK`s read on this one.
fn all_ok(stream: &mut TcpStream, commands: Vec<Vec<u8>>, who: &str) {
    let replies = commands.len();
    let mut writer = stream.try_clone().expect("a second handle");
    let sender = std::thread::spawn(move || {
        commands.iter().for_each(|command| writer.write_all(command).expect("write"));
    });
    expect_ok(stream, replies, who);
    sender.join().expect("the sender");
}

fn expect_ok(stream: &mut TcpStream, replies: usize, who: &str) {
    let mut read = vec![0u8; b"+OK\r\n".len() * replies];
    stream.read_exact(&mut read).expect("one reply a command");
    assert!(read == b"+OK\r\n".repeat(replies), "{who}: one +OK a command");
}

/// Whether no byte of a reply waits on `stream`. By a read timeout, which the thread that writes
/// on the same socket does not share, where a nonblocking mode is the socket's own.
fn unanswered(stream: &TcpStream) -> bool {
    // nextest-clock: a look, not a wait: whichever it reads, the caller's loop judges by its count.
    stream.set_read_timeout(Some(Duration::from_millis(1))).expect("a short timeout");
    let waiting = stream.peek(&mut [0u8]);
    stream.set_read_timeout(Some(hang::HANG)).expect("timeout");
    match waiting {
        Ok(_) => false,
        Err(error) => match error.kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => true,
            other => panic!("peek: {other:?}"),
        },
    }
}

/// A client's pump waits on `INF.CKPT WAIT` while its 24 MiB of `SET`s arrive, unread: every one
/// that is parsed is queued, so the queue meets its byte mark with the burst still coming, and
/// holds the mark less one and one frame at most (`queue-bound`). The frame is one receive buffer,
/// so a tail of one buffer past the stop reads red. A burst counts only where its reader stopped
/// before the checkpoint was answered, and where the kernel receives ahead only where the stash
/// kept a buffer of the tail: neither is `VACUOUS`.
fn held_by_a_checkpoint(name: &str, receive: Receive) {
    let server = spawn(name, receive);
    let value = vec![b'v'; RECV_BUFFER_BYTES - SET_FLAT_BYTES];
    let bound = CONN_QUEUE_BYTES_HIGH_WATER - 1 + RECV_BUFFER_BYTES as u64;
    let mut client = server.connect();
    let cell = info(&mut client, "server", "cell");
    let mut observer = server.connect_to(cell);
    let create = frame(&[b"INF.NS", b"CREATE", b"loaded", b"MODE", b"durable"]);
    all_ok(&mut observer, vec![create], "INF.NS CREATE");
    let engaged = (0..BURSTS_MAX).any(|_| {
        let load = vec![b'l'; LOADED.value_bytes];
        let mut commands = vec![frame(&[b"INF.NS", b"USE", b"loaded"])];
        commands.extend((0..LOADED.sets).map(|number| frame(&[b"SET", &key(number), &load])));
        all_ok(&mut server.connect(), commands, "the load");
        let before = counter(&mut observer, "conn_stops");
        let mut writer = client.try_clone().expect("a second handle");
        let value = value.clone();
        let sender = std::thread::spawn(move || {
            writer.write_all(&frame(&[b"INF.CKPT", b"WAIT"])).expect("write INF.CKPT");
            for number in 0..HELD_SETS {
                writer.write_all(&frame(&[b"SET", &key(number), &value])).expect("write SET");
            }
        });
        let deadline = hang::Deadline::hang("the reader's stop or the checkpoint's reply");
        let held = loop {
            let stopped = counter(&mut observer, "conn_stops") > before;
            // Read after the count, so a stop seen came before any reply.
            let unanswered = unanswered(&client);
            if stopped || !unanswered {
                break stopped && unanswered;
            }
            deadline.check(|| "neither came".to_owned());
        };
        expect_ok(&mut client, 1 + HELD_SETS, "the held burst");
        sender.join().expect("the sender");
        let peak = counter(&mut observer, "conn_queue_bytes_max");
        assert!(peak <= bound, "queue-bound: {peak} B, past the mark and one frame, {bound} B");
        let kept = counter(&mut observer, "conn_stash_bytes_max");
        let tail = !server.ahead || kept >= RECV_BUFFER_BYTES as u64;
        held && peak >= CONN_QUEUE_BYTES_HIGH_WATER && tail
    });
    assert!(engaged, "VACUOUS: no burst stopped under its checkpoint with a tail kept");
}

#[test]
fn a_burst_behind_a_checkpoint_queues_the_mark_and_one_frame() {
    held_by_a_checkpoint("held", Receive::Probed);
}

/// The same on a oneshot receive, the control of the multishot one: a red on both is the admit
/// test's, a red on the multishot one alone is its tail's.
#[test]
fn a_burst_behind_a_checkpoint_queues_the_mark_and_one_frame_on_a_oneshot_receive() {
    held_by_a_checkpoint("held-oneshot", Receive::Oneshot);
}
