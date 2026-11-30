#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and stamps, not cell code"
)]
//! A log write a killed process left with the kernel (`O_DIRECT` through
//! io_uring) lands after `LOCK` is released. A boot that reads the log
//! before it lands serves without it; the write then lands in a file that
//! boot reopened or kept, and the boot after that replays it (ADR-0222 D1).
//!
//! The late write is placed by the test, so no row depends on a device's
//! speed: life 1 writes the burst and is killed; its frames are taken out
//! of the segment (the bytes a crash found unlanded: zeros, as they were
//! before the burst), and the test locks the data directory, as the dead
//! life's ring does until its last request ends. The bytes land when boot 2
//! says that it waits, and the lock goes after them. A boot 2 that serves
//! instead takes its acknowledged writes first: the bytes land over those.
//! Life 3 must serve every write life 2 acknowledged. The burst's own
//! acknowledgements do not count: the image stands for the kill that found
//! those frames in flight.
#![cfg(target_os = "linux")]

#[path = "support/node.rs"]
mod node;

use node::{Node, NodeBinary};

use std::io::{Read, Write};
use std::net::TcpStream;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use inf_log::{SegmentId, segment_file_name};

const SEGMENT_BYTES: &str = "16777216";
/// How a boot says that the dead owner's rings still hold the directory.
const WAITING: &str = "infinityd: waiting for the data directory's last owner";
/// One frame's worth of value: the frame is cut in two halves below.
const BIG_BYTES: usize = 2 << 20;
const BLOCK: usize = 4096;

fn unique() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn data_root(tag: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-late-write")
        .join(format!("{tag}-{}-{}", std::process::id(), unique()));
    let _ = std::fs::remove_dir_all(&root);
    root
}

struct Server {
    /// Held for its drop, which ends the node.
    _node: Node,
    port: u16,
}

struct Launched {
    child: Node,
    stderr: PathBuf,
}

fn launch(dir: &Path) -> Launched {
    std::fs::create_dir_all(dir).expect("data dir");
    let stderr = dir.join(format!("stderr-{}-{}", std::process::id(), unique()));
    let child = NodeBinary::built()
        .command()
        .args(["--port", "0", "--cells", "1", "--data-dir"])
        .arg(dir)
        .args(["--device-probe", "off", "--barrier-class", "fua"])
        .args(["--segment-bytes", SEGMENT_BYTES])
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")))
        .spawn()
        .expect("spawn infinityd");
    Launched { child, stderr }
}

/// Up = listening *and* out of the `-LOADING` window (a loop-resident
/// recovery listens before it finishes, and a fail-stop inside it exits
/// after the port was announced — so readiness is a gated command
/// answering, and an exit at any point is the refusal).
fn wait_up(mut launched: Launched) -> Result<(Server, String), (i32, String)> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = launched.child.try_wait().expect("try_wait") {
            let text = std::fs::read_to_string(&launched.stderr).unwrap_or_default();
            return Err((status.code().unwrap_or(-1), text));
        }
        let text = std::fs::read_to_string(&launched.stderr).unwrap_or_default();
        if let Some(port) = announced_port(&text)
            && serving(port)
        {
            return Ok((Server { _node: launched.child, port }, text));
        }
        assert!(Instant::now() < deadline, "infinityd never came up: {text}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One `DBSIZE` (no LOADING flag) on a throwaway connection: an integer
/// reply means every cell is ready; `-LOADING`, a refused connect or a
/// reset are all "not yet".
fn serving(port: u16) -> bool {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else { return false };
    s.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
    if s.write_all(&resp(&[b"DBSIZE"])).is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    match s.read(&mut buf) {
        Ok(n) => buf[..n].starts_with(b":"),
        Err(_) => false,
    }
}

fn announced_port(stderr: &str) -> Option<u16> {
    stderr
        .lines()
        .find_map(|line| line.strip_prefix("infinityd: listening on "))
        .and_then(|port| port.trim().parse().ok())
}

fn spawn(dir: &Path) -> Result<(Server, String), (i32, String)> {
    wait_up(launch(dir))
}

/// The data directory's lock, as the rings of a dead life hold it.
struct DeadRing(std::fs::File);

impl DeadRing {
    fn over(dir: &Path) -> DeadRing {
        let held = std::fs::File::open(dir).expect("the data directory");
        // A killed life's own rings hold it until the kernel has freed them.
        let deadline = Instant::now() + Duration::from_secs(60);
        while let Err(err) = held.try_lock() {
            assert!(Instant::now() < deadline, "life 1's rings never left: {err}");
            std::thread::sleep(Duration::from_millis(2));
        }
        DeadRing(held)
    }

    /// The ring's last request ends.
    fn end(self) {
        drop(self.0);
    }
}

/// A boot under a dead ring, up to its first choice.
enum Boot {
    /// It says that it waits, and has not served.
    Waits(Launched),
    /// It serves over the dead ring's writes.
    Serves(Server),
}

/// Launches a boot and reads it until it waits or serves.
fn boot_under_a_dead_ring(dir: &Path) -> Boot {
    let mut launched = launch(dir);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let text = std::fs::read_to_string(&launched.stderr).unwrap_or_default();
        if text.contains(WAITING) {
            return Boot::Waits(launched);
        }
        if let Some(port) = announced_port(&text)
            && serving(port)
        {
            return Boot::Serves(Server { _node: launched.child, port });
        }
        let exited = launched.child.try_wait().expect("try_wait");
        assert!(exited.is_none(), "boot 2 neither waited nor served: {exited:?}\n{text}");
        assert!(Instant::now() < deadline, "boot 2 neither waits nor serves: {text}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Boot 2 of a directory whose dead life's write is `land`: it lands, and
/// the dead ring goes, when that boot waits, else once `life` has taken its
/// acknowledged writes. What `life` made, and whether the boot waited.
fn second_life<R>(dir: &Path, land: impl Fn(), life: impl FnOnce(&Server) -> R) -> (R, bool) {
    let ring = DeadRing::over(dir);
    match boot_under_a_dead_ring(dir) {
        Boot::Waits(launched) => {
            land();
            ring.end();
            let (server, _) = wait_up(launched).expect("boot 2 serves once the ring is gone");
            (life(&server), true)
        }
        Boot::Serves(server) => {
            let made = life(&server);
            land();
            ring.end();
            (made, false)
        }
    }
}

fn resp(parts: &[&[u8]]) -> Vec<u8> {
    let mut wire = format!("*{}\r\n", parts.len()).into_bytes();
    for p in parts {
        wire.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
        wire.extend_from_slice(p);
        wire.extend_from_slice(b"\r\n");
    }
    wire
}

/// One connection (`INF.NS USE` is per-connection); `-LOADING` retried.
struct Client(TcpStream);

impl Client {
    fn connect(port: u16) -> Client {
        let c = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        c.set_read_timeout(Some(Duration::from_secs(60))).expect("timeout");
        Client(c)
    }

    fn call(&mut self, parts: &[&[u8]]) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let reply = self.call_once(parts);
            if !reply.starts_with(b"-LOADING") {
                return reply;
            }
            assert!(Instant::now() < deadline, "still loading after 60 s");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn call_once(&mut self, parts: &[&[u8]]) -> Vec<u8> {
        self.0.write_all(&resp(parts)).expect("write");
        let mut reply = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            self.0.read_exact(&mut byte).expect("read");
            reply.push(byte[0]);
            if reply.ends_with(b"\r\n") {
                break;
            }
        }
        if reply[0] == b'$' && !reply.starts_with(b"$-1") {
            let len: usize = std::str::from_utf8(&reply[1..reply.len() - 2])
                .expect("utf8")
                .parse()
                .expect("len");
            let mut payload = vec![0u8; len + 2];
            self.0.read_exact(&mut payload).expect("bulk");
            reply.extend_from_slice(&payload);
        }
        reply
    }

    fn ok(&mut self, parts: &[&[u8]]) {
        let reply = self.call(parts);
        assert_eq!(reply, b"+OK\r\n", "{}", String::from_utf8_lossy(&reply));
    }

    fn get(&mut self, key: &[u8]) -> String {
        String::from_utf8_lossy(&self.call(&[b"GET", key])).into_owned()
    }
}

/// What a killed life 1 leaves: the first segment, and the burst's bytes.
struct Crash {
    dir: PathBuf,
    segment: PathBuf,
    burst: Range<usize>,
    bytes: Vec<u8>,
}

impl Crash {
    /// Life 1: a durable document, then `burst`, then SIGKILL; `tag` names
    /// the data directory. The burst's bytes are what the segment gained.
    fn of(tag: &str, burst: impl FnOnce(&mut Client)) -> Crash {
        let dir = data_root(tag);
        let segment = dir.join("shard-0/log").join(segment_file_name(SegmentId(0)));
        let (server, _) = spawn(&dir).expect("first boot");
        let mut c = Client::connect(server.port);
        c.ok(&[b"INF.NS", b"CREATE", b"al", b"MODE", b"durable", b"FSYNC", b"always"]);
        c.ok(&[b"INF.NS", b"USE", b"al"]);
        let doc = format!("{{\"n\":0,\"pad\":\"{}\"}}", "x".repeat(4000));
        c.ok(&[b"JSON.SET", b"doc", b"$", doc.as_bytes()]);
        let before = std::fs::read(&segment).expect("segment");
        burst(&mut c);
        drop(c);
        drop(server);
        let after = std::fs::read(&segment).expect("segment");
        assert_eq!(before.len(), after.len(), "the burst stays in the first segment");
        let first = (0..after.len()).find(|&at| before[at] != after[at]).expect("a burst");
        let last = (0..after.len()).rfind(|&at| before[at] != after[at]).expect("a burst");
        let burst = first / BLOCK * BLOCK..(last / BLOCK + 1) * BLOCK;
        assert!(before[burst.clone()].iter().all(|&byte| byte == 0), "the burst is an append");
        let bytes = after[burst.clone()].to_vec();
        Crash { dir, segment, burst, bytes }
    }

    fn put(&self, at: usize, bytes: &[u8]) {
        let file = std::fs::OpenOptions::new().write(true).open(&self.segment).expect("segment");
        file.write_all_at(bytes, at as u64).expect("place");
        file.sync_all().expect("sync");
    }

    /// The burst's blocks `part` are still with the device at the crash.
    fn unland(&self, part: Range<usize>) {
        let zeros = vec![0u8; part.len()];
        self.put(self.burst.start + part.start, &zeros);
    }

    /// The device finishes the blocks `part`.
    fn land(&self, part: Range<usize>) {
        self.put(self.burst.start + part.start, &self.bytes[part]);
    }

    fn all(&self) -> Range<usize> {
        0..self.bytes.len()
    }

    /// The head half of a one-frame burst, whole blocks.
    fn head(&self) -> Range<usize> {
        0..self.bytes.len() / 2 / BLOCK * BLOCK
    }
}

/// Three deltas of the document, each its own acknowledged frame.
fn deltas(c: &mut Client) {
    for n in 1..=3u32 {
        assert_eq!(increment(c, "1"), n, "life 1's delta");
    }
}

/// One 2 MiB value: one frame.
fn big(c: &mut Client) {
    c.ok(&[b"SET", b"big", &vec![b'b'; BIG_BYTES]]);
}

fn number(reply: &[u8]) -> u32 {
    let text = String::from_utf8_lossy(reply);
    let body = text.lines().nth(1).unwrap_or_else(|| panic!("a bulk reply: {text}"));
    body.trim_matches(['[', ']']).parse().unwrap_or_else(|_| panic!("a number: {text}"))
}

fn increment(c: &mut Client, by: &str) -> u32 {
    number(&c.call(&[b"JSON.NUMINCRBY", b"doc", b"$.n", by.as_bytes()]))
}

fn used(server: &Server) -> Client {
    let mut c = Client::connect(server.port);
    c.ok(&[b"INF.NS", b"USE", b"al"]);
    c
}

fn doc_n(server: &Server) -> u32 {
    number(&used(server).call(&[b"JSON.GET", b"doc", b"$.n"]))
}

/// Life 2 takes a delta, `always`; the answer it acknowledged.
fn takes_a_delta(server: &Server) -> u32 {
    increment(&mut used(server), "10")
}

/// Life 2 takes sixty-four distinct values, each acknowledged `always`.
fn takes_values(server: &Server) {
    let mut c = used(server);
    for i in 0..64u32 {
        c.ok(&[b"SET", format!("k{i}").as_bytes(), &vec![b'2'; 1000]]);
    }
}

/// Life 2's frames are at the dead frame's hole, in place: what its head
/// landing late would land over.
fn assert_wrote_at_the_hole(crash: &Crash) {
    let log = std::fs::read(&crash.segment).expect("segment");
    let hole = &log[crash.burst.start..][..crash.head().len()];
    assert!(
        hole[0] != 0 && hole != &crash.bytes[crash.head()],
        "life 2 wrote at the hole, in place"
    );
}

/// How many of life 2's acknowledged values a third boot serves.
fn third_life_keeps(dir: &Path) -> usize {
    let (server, _) = match spawn(dir) {
        Ok(up) => up,
        Err((code, text)) => panic!("the third boot refused ({code}): {text}"),
    };
    let mut c = used(&server);
    (0..64u32).filter(|i| !c.get(format!("k{i}").as_bytes()).starts_with("$-1")).count()
}

/// A life killed with the zero-fill of its next segment in flight: that
/// segment at its full length, none of its blocks written.
struct Zerofill {
    dir: PathBuf,
    next: PathBuf,
}

impl Zerofill {
    fn of(tag: &str) -> Zerofill {
        let dir = data_root(tag);
        let next = dir.join("shard-0/log").join(segment_file_name(SegmentId(1)));
        let (server, _) = spawn(&dir).expect("first boot");
        let mut c = Client::connect(server.port);
        c.ok(&[b"INF.NS", b"CREATE", b"al", b"MODE", b"durable", b"FSYNC", b"always"]);
        let bytes: u64 = SEGMENT_BYTES.parse().expect("bytes");
        let deadline = Instant::now() + Duration::from_secs(60);
        while std::fs::metadata(&next).map(|m| m.len()).unwrap_or(0) < bytes {
            assert!(Instant::now() < deadline, "life 1 never made its next segment");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(c);
        drop(server);
        let file = std::fs::OpenOptions::new().write(true).open(&next).expect("next segment");
        file.set_len(0).expect("no block of it landed");
        file.set_len(bytes).expect("its length, which a crash keeps");
        file.sync_all().expect("sync");
        Zerofill { dir, next }
    }

    /// The device finishes the segment's first slices.
    fn land(&self) {
        let file = std::fs::OpenOptions::new().write(true).open(&self.next).expect("next segment");
        file.write_all_at(&vec![0u8; BIG_BYTES], 0).expect("zeros");
        file.sync_all().expect("sync");
    }
}

#[test]
fn a_frame_that_never_lands_costs_the_second_life_nothing() {
    let crash = Crash::of("never-delta", deltas);
    crash.unland(crash.all());
    let (server, _) = spawn(&crash.dir).expect("second boot");
    let acked = takes_a_delta(&server);
    assert_eq!(acked, 10, "life 2 read the document without the burst");
    drop(server);
    let (server, _) = spawn(&crash.dir).expect("third boot");
    assert_eq!(doc_n(&server), acked, "life 2's acknowledged delta");
}

#[test]
fn a_frame_that_lands_before_the_boot_is_part_of_the_log() {
    let crash = Crash::of("early-delta", deltas);
    let (server, _) = spawn(&crash.dir).expect("second boot");
    let acked = takes_a_delta(&server);
    assert_eq!(acked, 13, "life 2 read the burst");
    drop(server);
    let (server, _) = spawn(&crash.dir).expect("third boot");
    assert_eq!(doc_n(&server), acked, "life 2's acknowledged delta");
}

#[test]
#[ignore = "red until ADR-0222 is built: a dead process's frame that lands after the next boot's \
            scan is replayed by the boot after it, below the second life's own frames, and the \
            second life's acknowledged delta is skipped as stale"]
fn a_frame_still_in_flight_at_the_boot_never_undoes_an_acknowledged_delta() {
    let crash = Crash::of("late-delta", deltas);
    crash.unland(crash.all());
    let (acked, waited) = second_life(&crash.dir, || crash.land(crash.all()), takes_a_delta);
    let (server, _) = spawn(&crash.dir).expect("third boot");
    assert_eq!(doc_n(&server), acked, "life 2's acknowledged delta");
    assert!(waited, "boot 2 waited for the dead ring");
    assert_eq!(acked, 13, "life 2 read the burst");
}

#[test]
fn a_frame_whose_head_never_lands_is_truncated_and_costs_nothing() {
    let crash = Crash::of("never-big", big);
    crash.unland(crash.head());
    let (server, _) = spawn(&crash.dir).expect("second boot");
    takes_values(&server);
    assert_wrote_at_the_hole(&crash);
    drop(server);
    assert_eq!(third_life_keeps(&crash.dir), 64, "life 2's acknowledged values");
}

#[test]
#[ignore = "red until ADR-0222 is built: the next boot reopens the torn segment in place and writes \
            at the hole a dead process's frame still has in flight; the frame's head lands over \
            the second life's finished writes"]
fn a_frames_head_still_in_flight_at_the_boot_never_overwrites_acknowledged_values() {
    let crash = Crash::of("late-big", big);
    crash.unland(crash.head());
    let life = |server: &Server| {
        takes_values(server);
        used(server).get(b"big").len()
    };
    let (big_reply, waited) = second_life(&crash.dir, || crash.land(crash.head()), life);
    assert_eq!(third_life_keeps(&crash.dir), 64, "life 2's acknowledged values");
    assert!(waited, "boot 2 waited for the dead ring");
    assert!(big_reply > BIG_BYTES, "life 2 read the whole frame");
}

#[test]
fn a_next_segments_zeros_that_never_land_cost_the_second_life_nothing() {
    let crash = Zerofill::of("never-zeros");
    let (server, _) = spawn(&crash.dir).expect("second boot");
    takes_values(&server);
    assert_ne!(std::fs::read(&crash.next).expect("segment")[0], 0, "life 2's tail is that segment");
    drop(server);
    assert_eq!(third_life_keeps(&crash.dir), 64, "life 2's acknowledged values");
}

#[test]
#[ignore = "red until ADR-0222 is built: the next boot keeps the empty next segment as its tail and \
            writes there while a dead process's zeros for it are still in flight; they land over \
            the second life's finished writes"]
fn a_next_segments_zeros_still_in_flight_at_the_boot_never_erase_acknowledged_values() {
    let crash = Zerofill::of("late-zeros");
    let life = |server: &Server| {
        takes_values(server);
        std::fs::read(&crash.next).expect("segment")[0]
    };
    let (first, waited) = second_life(&crash.dir, || crash.land(), life);
    assert_ne!(first, 0, "life 2's tail is that segment");
    assert_eq!(third_life_keeps(&crash.dir), 64, "life 2's acknowledged values");
    assert!(waited, "boot 2 waited for the dead ring");
}
