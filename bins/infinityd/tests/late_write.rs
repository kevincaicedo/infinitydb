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
//! life's ring does until its last request ends. The bytes land once boot 2
//! has waited for two hundred of its polls, and the lock goes after them. A
//! boot 2 that serves instead, at once or past a wait that ended early, takes
//! its acknowledged writes first: the bytes land over those.
//! Life 3 must serve every write life 2 acknowledged. The burst's own
//! acknowledgements do not count: the image stands for the kill that found
//! those frames in flight.
#![cfg(target_os = "linux")]

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;
#[path = "support/resp_client.rs"]
mod resp_client;

use node::{Node, NodeBinary};
use resp_client::{Client, resp};

use std::io::{Read, Write};
use std::net::TcpStream;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use inf_log::fs::StdSegmentFs;
use inf_log::{
    SegmentId, TIER_FOOTER_BYTES, TIER_FRAME_BYTES, TIER_FRAME_DATA, TIER_HEADER_BYTES,
    parse_tier_footer, read_manifest, segment_file_name, tier_file_name,
};

const SEGMENT_BYTES: &str = "16777216";
/// How a boot says that the dead owner's rings still hold the directory.
const WAITING: &str = "infinityd: waiting for the data directory's last owner";
/// How a boot says that its wait has ended.
const WAITED: &str = "infinityd: waited ";
/// How long a boot that waits is kept waiting before the bytes land: about two
/// hundred of its polls, in which a wait that ends early is read as one. The
/// lock is held throughout, so a boot that waits for it cannot leave, however
/// long this is (ADR-0200 D7).
// nextest-clock: a hold's length, no bound: the wait it watches has a deadline
const HELD_BACK: Duration = Duration::from_millis(500);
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
    launch_cells(dir, 1)
}

fn launch_cells(dir: &Path, cells: u16) -> Launched {
    std::fs::create_dir_all(dir).expect("data dir");
    let stderr = dir.join(format!("stderr-{}-{}", std::process::id(), unique()));
    let child = NodeBinary::built()
        .command()
        .args(["--port", "0", "--cells", &cells.to_string(), "--data-dir"])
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
    let deadline = hang::Deadline::hang("the node's boot");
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
        deadline.check(|| format!("infinityd never came up: {text}"));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One `DBSIZE` (no LOADING flag) on a throwaway connection: an integer
/// reply means every cell is ready; `-LOADING`, a refused connect or a
/// reset are all "not yet".
fn serving(port: u16) -> bool {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else { return false };
    s.set_read_timeout(Some(hang::HANG)).expect("timeout");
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
        let deadline = hang::Deadline::hang("life 1's rings");
        while let Err(err) = held.try_lock() {
            deadline.check(|| format!("life 1's rings never left: {err}"));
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
    /// It said that it waits, [`HELD_BACK`] ago, and has not left the wait.
    Waits(Launched),
    /// It serves over the dead ring's writes.
    Serves(Server),
}

/// Launches a boot and reads it until it has waited or serves. One that says
/// its wait has ended is read until it serves: the lock is held all along.
fn boot_under_a_dead_ring(dir: &Path) -> Boot {
    let mut launched = launch(dir);
    let deadline = hang::Deadline::hang("boot 2's wait or its serving");
    let mut waits_since = None;
    loop {
        let text = std::fs::read_to_string(&launched.stderr).unwrap_or_default();
        if let Some(port) = announced_port(&text)
            && serving(port)
        {
            return Boot::Serves(Server { _node: launched.child, port });
        }
        if text.contains(WAITING) && !text.contains(WAITED) {
            let since: Instant = *waits_since.get_or_insert_with(Instant::now);
            // nextest-clock: a hold's least length: load only lengthens it
            if since.elapsed() >= HELD_BACK {
                return Boot::Waits(launched);
            }
        }
        let exited = launched.child.try_wait().expect("try_wait");
        assert!(exited.is_none(), "boot 2 neither waited nor served: {exited:?}\n{text}");
        deadline.check(|| format!("boot 2 neither waits nor serves: {text}"));
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Boot 2 of a directory whose dead life's write is `land`: it lands, and
/// the dead ring goes, when that boot has waited, else once `life` has taken
/// its acknowledged writes. What `life` made, and whether the boot waited.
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

/// What a killed life 1 leaves: the segment it wrote last, and the burst's
/// bytes.
struct Crash {
    dir: PathBuf,
    segment: PathBuf,
    burst: Range<usize>,
    bytes: Vec<u8>,
}

impl Crash {
    /// Life 1: a durable document, then `burst`, then SIGKILL; `tag` names
    /// the data directory. The burst's bytes are what the segment gained.
    ///
    /// A log begins in a segment that is not zero-filled and moves to the
    /// next one at the first frame after that one is (ADR-0086 D4), at a time
    /// the device decides. The burst begins once it has moved, and no life
    /// moves again: the tail is zero-filled already.
    fn of(tag: &str, burst: impl FnOnce(&mut Client)) -> Crash {
        let dir = data_root(tag);
        let segment = dir.join("shard-0/log").join(segment_file_name(SegmentId(1)));
        let (server, _) = spawn(&dir).expect("first boot");
        let mut c = Client::connect(server.port);
        c.ok(&[b"INF.NS", b"CREATE", b"al", b"MODE", b"durable", b"FSYNC", b"always"]);
        c.ok(&[b"INF.NS", b"USE", b"al"]);
        let doc = format!("{{\"n\":0,\"pad\":\"{}\"}}", "x".repeat(4000));
        let deadline = hang::Deadline::hang("the log's second segment");
        loop {
            c.ok(&[b"JSON.SET", b"doc", b"$", doc.as_bytes()]);
            if begun(&segment) {
                break;
            }
            deadline.check(|| "VACUOUS: the log never left its first segment".to_owned());
            std::thread::sleep(Duration::from_millis(20));
        }
        let before = std::fs::read(&segment).expect("segment");
        burst(&mut c);
        drop(c);
        drop(server);
        let after = std::fs::read(&segment).expect("segment");
        assert_eq!(before.len(), after.len(), "VACUOUS: the segment's length moved");
        let gained = |&at: &usize| before[at] != after[at];
        let first = (0..after.len()).find(gained).expect("VACUOUS: a burst in the segment");
        let last = (0..after.len()).rfind(gained).expect("VACUOUS: a burst in the segment");
        let burst = first / BLOCK * BLOCK..(last / BLOCK + 1) * BLOCK;
        let append = before[burst.clone()].iter().all(|&byte| byte == 0);
        assert!(append, "VACUOUS: the burst is an append");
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

/// Whether the log has a frame at the segment's start.
fn begun(segment: &Path) -> bool {
    let mut first = [0u8; 1];
    std::fs::File::open(segment).is_ok_and(|file| file.read_exact_at(&mut first, 0).is_ok())
        && first[0] != 0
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
        "VACUOUS: life 2 wrote at the hole, in place"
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
/// segment is empty and at its full length. Its blocks are allocated, so a
/// boot that keeps it as its tail writes every frame in it: a tail with a hole
/// is left for the next segment once that one is zero-filled (ADR-0086 D4), at
/// a time the device decides.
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
        let deadline = hang::Deadline::hang("life 1's next segment");
        while std::fs::metadata(&next).map(|m| m.len()).unwrap_or(0) < bytes {
            deadline.check(|| "life 1 never made its next segment".to_owned());
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(c);
        drop(server);
        let file = std::fs::OpenOptions::new().write(true).open(&next).expect("next segment");
        file.set_len(0).expect("nothing life 1 wrote in it");
        let blocks = usize::try_from(bytes).expect("a length");
        file.write_all_at(&vec![0u8; blocks], 0).expect("its blocks, and its length");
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

// nextest-long: 35 s
#[test]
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
    assert!(begun(&crash.next), "VACUOUS: life 2's tail is that segment");
    drop(server);
    assert_eq!(third_life_keeps(&crash.dir), 64, "life 2's acknowledged values");
}

#[test]
fn a_next_segments_zeros_still_in_flight_at_the_boot_never_erase_acknowledged_values() {
    let crash = Zerofill::of("late-zeros");
    let life = |server: &Server| {
        takes_values(server);
        begun(&crash.next)
    };
    let (kept, waited) = second_life(&crash.dir, || crash.land(), life);
    assert!(kept, "VACUOUS: life 2's tail is that segment");
    assert_eq!(third_life_keeps(&crash.dir), 64, "life 2's acknowledged values");
    assert!(waited, "boot 2 waited for the dead ring");
}

/// What one client of one life wrote: the keys acknowledged, and how many it
/// had sent, when its life was killed.
struct Wrote {
    life: usize,
    client: usize,
    acked: usize,
    sent: usize,
}

const CLIENTS: usize = 4;
/// Keys a client sends at once, and the most it sends in a life.
const BATCH: usize = 32;
const KEYS_MAX: usize = 262_144;
const VALUE_BYTES: usize = 1024;

fn key(life: usize, client: usize, at: usize) -> Vec<u8> {
    format!("l{life}:c{client}:{at}").into_bytes()
}

/// A key's value: its own bytes, so another key's is never read as it.
fn value(key: &[u8]) -> Vec<u8> {
    let mut value = key.to_vec();
    value.resize(VALUE_BYTES, b'.');
    value
}

/// Whether a boot serves `key`, and then nothing but its value.
fn serves(c: &mut Client, key: &[u8]) -> bool {
    let reply = c.call(&[b"GET", key]);
    if reply == b"$-1\r\n" {
        return false;
    }
    let whole = [b"$1024\r\n".as_slice(), &value(key), b"\r\n"].concat();
    assert!(reply == whole, "{}: another value", String::from_utf8_lossy(key));
    true
}

/// Writes batch after batch until the life is killed under it.
fn load(mut stream: TcpStream, namespace: &str, life: usize, client: usize) -> Wrote {
    let mut wrote = Wrote { life, client, acked: 0, sent: 0 };
    let mut replies = [0u8; 5];
    let mut wire = resp(&[b"INF.NS", b"USE", namespace.as_bytes()]);
    let mut first = true;
    while wrote.sent < KEYS_MAX {
        let batch = wrote.sent..wrote.sent + BATCH;
        for at in batch.clone() {
            let key = key(life, client, at);
            wire.extend_from_slice(&resp(&[b"SET", &key, &value(&key)]));
        }
        wrote.sent = batch.end;
        if stream.write_all(&wire).is_err() {
            return wrote;
        }
        wire.clear();
        for at in 0..BATCH + usize::from(std::mem::take(&mut first)) {
            if stream.read_exact(&mut replies).is_err() {
                return wrote;
            }
            assert_eq!(&replies, b"+OK\r\n");
            // The first reply is the namespace's.
            wrote.acked += usize::from(batch.start != 0 || at != 0);
        }
    }
    wrote
}

/// The clients that write on a life until it is killed.
struct Loading(Vec<std::thread::JoinHandle<Wrote>>);

impl Loading {
    fn on(server: &Server, namespace: &'static str, life: usize) -> Loading {
        let one = |client| {
            let stream = TcpStream::connect(("127.0.0.1", server.port)).expect("connect");
            std::thread::spawn(move || load(stream, namespace, life, client))
        };
        Loading((0..CLIENTS).map(one).collect())
    }

    /// Kills the life under them.
    fn killed(self, server: Server) -> Vec<Wrote> {
        drop(server);
        let wrote: Vec<Wrote> =
            self.0.into_iter().map(|client| client.join().expect("a client")).collect();
        let in_flight = wrote.iter().any(|wrote| wrote.acked < wrote.sent);
        assert!(in_flight, "VACUOUS: the life was killed with nothing in flight");
        wrote
    }
}

/// Five lives in a row, each killed with its clients' writes in flight. A boot
/// serves every write promised before it; and what it serves of a killed life
/// is what each later boot serves: no loss, and no ghost.
fn five_lives(tag: &str, cells: u16, fsync: &str) {
    const LIVES: usize = 5;
    let dir = data_root(tag);
    let mut lives: Vec<Wrote> = Vec::new();
    // Per killed life's client: the keys its first boot served.
    let mut served: Vec<Vec<bool>> = Vec::new();
    for life in 0..=LIVES {
        let (server, _) = wait_up(launch_cells(&dir, cells)).expect("a boot after a kill serves");
        let mut c = Client::connect(server.port);
        if life == 0 {
            let fsync = fsync.as_bytes();
            c.ok(&[b"INF.NS", b"CREATE", b"load", b"MODE", b"durable", b"FSYNC", fsync]);
            c.ok(&[b"INF.NS", b"CREATE", b"al", b"MODE", b"durable", b"FSYNC", b"always"]);
        }
        c.ok(&[b"INF.NS", b"USE", b"load"]);
        for (at, wrote) in lives.iter().enumerate() {
            let now: Vec<bool> = (0..wrote.sent)
                .map(|i| serves(&mut c, &key(wrote.life, wrote.client, i)))
                .collect();
            let promised = if fsync == "always" { wrote.acked } else { 0 };
            let kept = now[..promised].iter().all(|&kept| kept);
            assert!(kept, "boot {life} lost a promised write of life {}", wrote.life);
            match served.get(at) {
                Some(before) => assert_eq!(*before, now, "boot {life}: life {}", wrote.life),
                None => served.push(now),
            }
        }
        for past in 0..life {
            let fence = c.get(format!("fence:{past}").as_bytes());
            assert_eq!(fence, "$1\r\nv\r\n", "boot {life} lost life {past}'s promised write");
        }
        if life == LIVES {
            break;
        }
        // Promised under either policy: an acknowledgement of `always` on every
        // cell makes durable what the cell's log held before it.
        c.ok(&[b"SET", format!("fence:{life}").as_bytes(), b"v"]);
        c.ok(&[b"INF.NS", b"USE", b"al"]);
        for at in 0..64 {
            c.ok(&[b"SET", format!("always:{life}:{at}").as_bytes(), b"v"]);
        }
        let loading = Loading::on(&server, "load", life);
        std::thread::sleep(Duration::from_millis(150));
        lives.extend(loading.killed(server));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn five_killed_lives_of_one_cell_under_always_lose_nothing_and_bring_nothing_back() {
    five_lives("lives-1-always", 1, "always");
}

#[test]
fn five_killed_lives_of_one_cell_under_everysec_lose_nothing_and_bring_nothing_back() {
    five_lives("lives-1-everysec", 1, "everysec");
}

#[test]
fn five_killed_lives_of_four_cells_under_always_lose_nothing_and_bring_nothing_back() {
    five_lives("lives-4-always", 4, "always");
}

// nextest-long: 43 s
#[test]
fn five_killed_lives_of_four_cells_under_everysec_lose_nothing_and_bring_nothing_back() {
    five_lives("lives-4-everysec", 4, "everysec");
}

/// The tier file a boot of `dir` cuts: the last one its manifest names, and
/// the end of what it keeps of it. Past that are the blocks of flush rounds no
/// manifest names.
fn named_last(dir: &Path) -> Option<(PathBuf, u64)> {
    let shard = dir.join("shard-0");
    let manifest = read_manifest(&StdSegmentFs, &shard).expect("MANIFEST")?;
    let tier = manifest.tiers.first()?;
    let range = tier.files.last()?;
    let frames = range.durable_len.div_ceil(TIER_FRAME_DATA as u64);
    let cut = TIER_HEADER_BYTES as u64 + frames * TIER_FRAME_BYTES as u64;
    let cold = shard.join(format!("ns-{}/cold", tier.ns));
    Some((cold.join(tier_file_name(range.id)), cut))
}

/// A life killed under its tier's flush rounds, and the blocks of that file
/// past what a boot keeps.
struct TierRound {
    dir: PathBuf,
    file: PathBuf,
    cut: u64,
    kept_back: Vec<u8>,
    wrote: Vec<Wrote>,
}

impl TierRound {
    fn of(tag: &str) -> TierRound {
        let dir = data_root(tag);
        let (server, _) = spawn(&dir).expect("first boot");
        let mut c = Client::connect(server.port);
        let kind: [&[u8]; 5] = [b"MODE", b"durable", b"FSYNC", b"always", b"MEM-BUDGET"];
        let create =
            [&[b"INF.NS".as_slice(), b"CREATE", b"t"], kind.as_slice(), &[b"3mb"]].concat();
        c.ok(&[
            create.as_slice(),
            &[b"TAIL-STALL-TIMEOUT".as_slice(), hang::STALL_MS.to_string().as_bytes()],
        ]
        .concat());
        let loading = Loading::on(&server, "t", 0);
        let deadline = hang::Deadline::hang("a round past a checkpoint's end");
        // Until a round has written past what the last checkpoint named: where
        // that fell on a file's end, the next one names another.
        loop {
            c.ok(&[b"INF.CKPT", b"WAIT"]);
            std::thread::sleep(Duration::from_millis(20));
            if rounds_past(&dir) >= BLOCK {
                break;
            }
            deadline.check(|| "VACUOUS: no round wrote past a checkpoint's end".to_owned());
        }
        let wrote = loading.killed(server);
        // What the kernel still had of life 1 has ended: the test places the rest.
        DeadRing::over(&dir).end();
        let (file, cut) = named_last(&dir).expect("a manifest");
        let kept_back = std::fs::read(&file).expect("the tier file")[cut as usize..].to_vec();
        let kept_back = kept_back[..kept_back.len().min(rounds_past(&dir))].to_vec();
        assert!(kept_back.len() >= BLOCK, "VACUOUS: no block of a round past the durable length");
        let crash = TierRound { dir, file, cut, kept_back, wrote };
        crash.open().set_len(cut).expect("the round's blocks are with the device");
        crash.open().sync_all().expect("sync");
        crash
    }

    fn open(&self) -> std::fs::File {
        std::fs::OpenOptions::new().write(true).open(&self.file).expect("the tier file")
    }

    /// The device finishes the round's blocks.
    fn land(&self) {
        let file = self.open();
        file.write_all_at(&self.kept_back, self.cut).expect("place");
        file.sync_all().expect("sync");
    }

    /// A boot serves each value life 1 acknowledged, the cold ones too.
    fn assert_served(&self, server: &Server, boot: u32) {
        let mut c = Client::connect(server.port);
        c.ok(&[b"INF.NS", b"USE", b"t"]);
        for wrote in &self.wrote {
            for at in 0..wrote.acked {
                let served = serves(&mut c, &key(wrote.life, wrote.client, at));
                assert!(served, "boot {boot} lost c{}:{at}, acknowledged", wrote.client);
            }
        }
    }
}

/// The bytes flush rounds wrote past what a boot of `dir` keeps. A footer is
/// no round's: its file had sealed, by a system call, after them.
fn rounds_past(dir: &Path) -> usize {
    let Some((file, cut)) = named_last(dir) else { return 0 };
    let bytes = std::fs::read(&file).expect("the tier file");
    let past = &bytes[usize::try_from(cut).expect("a length").min(bytes.len())..];
    let sealed =
        past.last_chunk::<TIER_FOOTER_BYTES>().is_some_and(|last| parse_tier_footer(last).is_ok());
    past.len() - if sealed { TIER_FOOTER_BYTES } else { 0 }
}

// nextest-long: 35 s
#[test]
fn a_tier_round_still_in_flight_at_the_boot_never_lands_in_a_file_the_boot_sealed() {
    let crash = TierRound::of("late-round");
    let life = |server: &Server| {
        crash.assert_served(server, 2);
        std::fs::read(&crash.file).expect("the tier file")
    };
    let (sealed, waited) = second_life(&crash.dir, || crash.land(), life);
    let now = std::fs::read(&crash.file).expect("the tier file");
    assert!(sealed == now, "boot 2's tier file changed after it was sealed");
    assert!(waited, "boot 2 waited for the dead ring");
    let cut = usize::try_from(crash.cut).expect("the file's length");
    assert_eq!(sealed.len(), cut + TIER_FOOTER_BYTES, "boot 2 cut the round off and sealed");
    let (server, _) = spawn(&crash.dir).expect("third boot");
    crash.assert_served(&server, 3);
    drop(server);
    let _ = std::fs::remove_dir_all(&crash.dir);
}
