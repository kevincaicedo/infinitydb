#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and stamps, not cell code"
)]
//! Tiered namespace lifetimes at the binary: a node holds at most 64
//! tiered namespace lifetimes (ADR-0148 D1, one node-wide grant being one
//! position on every cell), and the 65th tiered `INF.NS CREATE` is refused
//! with `-ERR tiered namespace limit reached` while no grant is retiring
//! (ADR-0172 D3), before any effect. A tiered `CREATE` refused after its
//! catalog swap leaves no namespace behind: once `META` names the
//! definition, an origin whose store refuses it withdraws the definition
//! durably before the refusal is answered (ADR-0148 D5), so no boot after
//! a cut serves it.
//!
//! A boot whose catalog names more live tiered definitions than the node
//! holds lifetimes is refused before any cell, with a typed error and no
//! migration (ADR-0148 D5); at or below the limit it serves, and drop
//! tombstones with their residue take no lifetime. A catalog whose
//! counter is not past a live id is refused the same way.
//!
//! Shapes: the limit test runs a two-cell durable node, each namespace's
//! ring at the 4 MiB floor (`MEM-BUDGET 3mb` beside the default 1 MiB
//! `MAINTAIN-SLICE`: a ring is their sum rounded up to a power of two), so
//! 65 rings reserve 260 MiB of addresses on a cell and the node's
//! reserved-address admission (256 GiB by default, a share per cell) is not
//! what refuses. The refusal-after-swap test runs a two-cell node under a
//! 4 GiB address-space cap, so a 4 GiB ring passes that admission and
//! cannot be mapped. Harness rules are the topology test's: `--port 0`,
//! readiness is a `DBSIZE` answer, a refusal is the exit.
#![cfg(target_os = "linux")]

// The one written tiered namespace states its `TAIL-STALL-TIMEOUT`; every
// other one is created, refused or booted from a seeded catalog and never
// written, so its window's stall bound is never read.

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;

use node::{BoxWide, Node, NodeBinary, NodeCommand, Ulimit};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// Tiered namespace lifetimes a node holds (ADR-0148 A1.1's limit).
const LIFETIMES_MAX: usize = 64;

/// A child's address-space cap (`ulimit -v`, KiB), 4 GiB: a ring of 4 GiB
/// cannot be mapped beside the process's own mappings under it.
const CHILD_AS_CAP_KIB: u64 = 4 * 1024 * 1024;

fn unique() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn data_root(tag: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-ns-lifetimes")
        .join(format!("{tag}-{}-{}", std::process::id(), unique()));
    let _ = std::fs::remove_dir_all(&root);
    root
}

struct Server {
    child: Node,
    port: u16,
    stderr: PathBuf,
}

impl Server {
    /// `SIGTERM` (the graceful stop), then the exit status and the node's
    /// standard error, read before a caller removes the directory it is in;
    /// the process is killed by `Drop` if it outlives the hang bound.
    fn stop(&mut self) -> (std::process::ExitStatus, String) {
        let sent = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("kill(1)");
        assert!(sent.success(), "kill -TERM failed");
        let deadline = hang::Deadline::hang("the node's exit after SIGTERM");
        loop {
            let ended = self.child.try_wait().expect("try_wait");
            let text = std::fs::read_to_string(&self.stderr).unwrap_or_default();
            if let Some(status) = ended {
                return (status, text);
            }
            deadline.check(|| format!("still running after SIGTERM: {text}"));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// `SIGKILL`, a power cut's stand-in: nothing of the node runs after
    /// the signal, so no shutdown path persists anything.
    fn cut(&mut self) {
        self.child.kill().expect("SIGKILL");
        self.child.wait().expect("wait");
    }
}

/// A two-cell durable node on `dir`, up: listening and out of `-LOADING`.
fn start(dir: &Path) -> Server {
    spawn(dir, NodeBinary::built().command())
}

/// [`start`] under an address-space cap of `cap_kib` KiB, so the OS
/// refuses a mapping the cap cannot hold.
fn start_capped(dir: &Path, cap_kib: u64) -> Server {
    spawn(dir, NodeBinary::built().command().ulimit(Ulimit::AddressSpaceKib(cap_kib)))
}

fn spawn(dir: &Path, command: NodeCommand<BoxWide>) -> Server {
    std::fs::create_dir_all(dir).expect("data dir");
    let stderr = dir.join(format!("stderr-{}-{}", std::process::id(), unique()));
    let mut child = command
        .args(["--port", "0", "--cells", "2", "--data-dir"])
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
        if let Some(port) = announced_port(&text)
            && serving(port)
        {
            return Server { child, port, stderr };
        }
        deadline.check(|| format!("infinityd never came up: {text}"));
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn announced_port(stderr: &str) -> Option<u16> {
    stderr
        .lines()
        .find_map(|line| line.strip_prefix("infinityd: listening on "))
        .and_then(|port| port.trim().parse().ok())
}

/// One `DBSIZE` on a throwaway connection: an integer reply means ready.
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

fn resp(parts: &[&[u8]]) -> Vec<u8> {
    let mut wire = format!("*{}\r\n", parts.len()).into_bytes();
    for p in parts {
        wire.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
        wire.extend_from_slice(p);
        wire.extend_from_slice(b"\r\n");
    }
    wire
}

/// One simple-line reply to `parts`.
#[track_caller]
fn line(c: &mut TcpStream, parts: &[&[u8]]) -> String {
    c.write_all(&resp(parts)).expect("write");
    let mut reply = Vec::new();
    let mut byte = [0u8; 1];
    while !reply.ends_with(b"\r\n") {
        hang::read_reply(c, &mut byte);
        reply.push(byte[0]);
    }
    String::from_utf8_lossy(&reply).into_owned()
}

/// The 65th tiered `CREATE` on a two-cell node is refused at the limit,
/// with the 64 before it accepted: a node holds at most 64 tiered
/// namespace lifetimes.
#[test]
fn the_sixty_fifth_tiered_create_is_refused_at_the_limit() {
    let dir = data_root("limit");
    let mut server = start(&dir);
    let mut c = TcpStream::connect(("127.0.0.1", server.port)).expect("connect");
    c.set_read_timeout(Some(hang::HANG)).expect("timeout");
    let mut replies = Vec::new();
    for at in 0..=LIFETIMES_MAX {
        let name = format!("tiered-{at:02}");
        let parts: [&[u8]; 7] =
            [b"INF.NS", b"CREATE", name.as_bytes(), b"MODE", b"durable", b"MEM-BUDGET", b"3mb"];
        replies.push(line(&mut c, &parts));
    }
    drop(c);
    let (status, text) = server.stop();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(status.success(), "the node stopped gracefully: {status}: {text}");
    let refused: Vec<(usize, &String)> =
        replies[..LIFETIMES_MAX].iter().enumerate().filter(|(_, r)| *r != "+OK\r\n").collect();
    assert!(refused.is_empty(), "a CREATE below the limit was refused: {refused:?}");
    assert_eq!(
        replies[LIFETIMES_MAX], "-ERR tiered namespace limit reached\r\n",
        "the 65th tiered CREATE on a two-cell node, rings at the 4 MiB floor"
    );
}

/// A tiered `CREATE` refused after its catalog swap is not served after a
/// cut. Under the 4 GiB cap, `MEM-BUDGET 3gb` passes every check before
/// the swap (the reserved-address admission is arithmetic: 4 GiB of a
/// cell's 128 GiB share), the catalog writer accepts it and `META` names
/// it, and the origin's ring (3 GiB plus the 1 MiB slice, rounded up to
/// 4 GiB) cannot be mapped, so the origin's store refuses it. The node is
/// killed with no later DDL, so no later catalog write drops the
/// definition, and rebooted uncapped. There the same `CREATE` of another
/// name answers `+OK`: the capped refusal was the reservation's, after the
/// swap, not a check's before it. The test reads the order's consequence
/// after a cut; the order itself, the withdrawal durable before the answer,
/// is read without timing by `inf-server`'s `node_e2e`
/// `an_origin_refused_create_leaves_no_meta_naming_it_once_answered`.
#[test]
fn a_tiered_create_refused_after_its_catalog_swap_is_not_served_after_a_cut() {
    const NOT_FOUND: &str = "-ERR namespace 'refused' not found\r\n";
    let create = |name: &'static [u8]| -> [&'static [u8]; 7] {
        [b"INF.NS", b"CREATE", name, b"MODE", b"durable", b"MEM-BUDGET", b"3gb"]
    };
    let dir = data_root("refused");
    let mut capped = start_capped(&dir, CHILD_AS_CAP_KIB);
    let mut c = TcpStream::connect(("127.0.0.1", capped.port)).expect("connect");
    c.set_read_timeout(Some(hang::HANG)).expect("timeout");
    let refusal = line(&mut c, &create(b"refused"));
    let before_cut = line(&mut c, &[b"INF.NS", b"USE", b"refused"]);
    drop(c);
    capped.cut();
    drop(capped);
    let mut server = start(&dir);
    let mut c = TcpStream::connect(("127.0.0.1", server.port)).expect("connect");
    c.set_read_timeout(Some(hang::HANG)).expect("timeout");
    let after_cut = line(&mut c, &[b"INF.NS", b"USE", b"refused"]);
    let uncapped = line(&mut c, &create(b"uncapped"));
    drop(c);
    let (status, text) = server.stop();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(status.success(), "the rebooted node stopped gracefully: {status}: {text}");
    assert_eq!(
        refusal, "-ERR MEM-BUDGET + MAINTAIN-SLICE has no representable ring reservation\r\n",
        "engagement: the capped node refused the CREATE at its ring reservation"
    );
    assert_eq!(uncapped, "+OK\r\n", "engagement: the same CREATE passes every check uncapped");
    assert_eq!(before_cut, NOT_FOUND, "the refused namespace is served before the cut");
    assert_eq!(after_cut, NOT_FOUND, "the refused namespace is served after a cut and a reboot");
}

/// `INF.NS INFO name`'s `id` on `c`: the reply read whole, up to a `PING`'s
/// answer sent behind it.
#[track_caller]
fn ns_id(c: &mut TcpStream, name: &[u8]) -> u32 {
    c.write_all(&resp(&[b"INF.NS", b"INFO", name])).expect("write");
    c.write_all(&resp(&[b"PING"])).expect("write");
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"+PONG\r\n") {
        hang::read_reply(c, &mut byte);
        raw.push(byte[0]);
        assert!(raw.len() < 1 << 16, "an INF.NS INFO reply of bounded size");
    }
    let text = String::from_utf8_lossy(&raw).into_owned();
    let lines: Vec<&str> = text.split("\r\n").collect();
    let at = lines.iter().position(|line| *line == "id").expect("an id field");
    lines[at + 2].parse().unwrap_or_else(|_| panic!("a numeric id in {text:?}"))
}

/// At the binary (two cells): a `CREATE` of a taken name is refused and
/// spends no namespace id, so the next accepted `CREATE`'s id is the last
/// accepted one's successor.
#[test]
fn a_refused_create_spends_no_namespace_id_at_the_binary() {
    let dir = data_root("ids");
    let mut server = start(&dir);
    let mut c = TcpStream::connect(("127.0.0.1", server.port)).expect("connect");
    c.set_read_timeout(Some(hang::HANG)).expect("timeout");
    let create = |name: &'static [u8]| -> [&'static [u8]; 5] {
        [b"INF.NS", b"CREATE", name, b"MODE", b"durable"]
    };
    assert_eq!(line(&mut c, &create(b"a")), "+OK\r\n");
    let accepted = ns_id(&mut c, b"a");
    for _ in 0..2 {
        assert_eq!(line(&mut c, &create(b"a")), "-ERR namespace already exists\r\n");
    }
    assert_eq!(line(&mut c, &create(b"b")), "+OK\r\n");
    let next = ns_id(&mut c, b"b");
    drop(c);
    let (status, text) = server.stop();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(status.success(), "the node stopped gracefully: {status}: {text}");
    assert_eq!(
        next,
        accepted + 1,
        "the CREATE after two refused ones took {next}; last {accepted}"
    );
}

/// A durable tiered definition of `id` at the ring floor, as `INF.NS
/// CREATE tiered-<id> MODE durable MEM-BUDGET 3mb` writes it.
fn tiered_definition(id: u32) -> inf_store::NsSpec {
    inf_store::NsSpec {
        id: inf_store::NsId(id),
        name: format!("tiered-{id}").into_bytes(),
        mode: inf_store::NsMode::Durable,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: Some(inf_store::TierSpec::for_budget(3 << 20)),
        path_entries_max: None,
    }
}

/// Replaces `dir`'s `META` with a catalog of `live` live tiered definitions
/// (ids from 16) and two drop tombstones above them, each tombstone's
/// directory holding a tier file's residue. Returns the last live name.
fn seed_tiered_catalog(dir: &Path, live: u32) -> String {
    let first = inf_store::FIRST_NAMED_NS_ID;
    let dropped = vec![first + live, first + live + 1];
    for id in &dropped {
        let cold = dir.join(format!("shard-0/ns-{id}/cold"));
        std::fs::create_dir_all(&cold).expect("residue directory");
        std::fs::write(cold.join("tier-000000.itier"), b"residue").expect("residue file");
    }
    let catalog = inf_store::NsCatalog {
        next_id: first + live + 2,
        entries: (first..first + live).map(tiered_definition).collect(),
        index: inf_store::IndexCatalog::default(),
        dropped,
    };
    let fs = inf_log::fs::StdSegmentFs;
    inf_log::meta::write_meta(&fs, dir, &catalog.encode()).expect("seed META");
    format!("tiered-{}", first + live - 1)
}

/// Starts infinityd on `dir` and waits for it to exit before it listens:
/// its status and stderr. A node that comes up is a failure.
fn boot_refused(dir: &Path) -> (std::process::ExitStatus, String) {
    let stderr = dir.join(format!("stderr-refused-{}", unique()));
    let mut child = NodeBinary::built()
        .command()
        .args(["--port", "0", "--cells", "2", "--data-dir"])
        .arg(dir)
        .args(["--device-probe", "off"])
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")))
        .spawn()
        .expect("spawn infinityd");
    let deadline = hang::Deadline::hang("the boot's refusal");
    loop {
        let text = std::fs::read_to_string(&stderr).unwrap_or_default();
        if let Some(status) = child.try_wait().expect("try_wait") {
            return (status, text);
        }
        if announced_port(&text).is_some() || deadline.passed() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("infinityd came up, or never exited, on a catalog it must refuse: {text}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The boot boundary (ADR-0148 D5, A1.2) at 63, 64 and 65 live tiered
/// definitions, each catalog with two drop tombstones and their residue on
/// disk: 63 and 64 boot and serve every definition, the tombstones taking
/// no lifetime, and the booted book has room for one more tiered `CREATE`
/// at 63 and none at 64; 65 is refused before any cell, exit 1, the error
/// naming the count and the limit. A catalog whose counter is not past a live id is
/// refused the same way (the counter check every boot's load runs).
#[test]
fn a_boot_serves_at_most_sixty_four_live_tiered_definitions() {
    let dir = data_root("boot-boundary");
    let mut fresh = start(&dir);
    let (status, text) = fresh.stop();
    assert!(status.success(), "the fresh node stopped gracefully: {status}: {text}");
    for live in [63, LIFETIMES_MAX as u32] {
        let last = seed_tiered_catalog(&dir, live);
        let mut server = start(&dir);
        let mut c = TcpStream::connect(("127.0.0.1", server.port)).expect("connect");
        c.set_read_timeout(Some(hang::HANG)).expect("timeout");
        let used = line(&mut c, &[b"INF.NS", b"USE", last.as_bytes()]);
        let parts: [&[u8]; 7] =
            [b"INF.NS", b"CREATE", b"one-more", b"MODE", b"durable", b"MEM-BUDGET", b"3mb"];
        let created = line(&mut c, &parts);
        drop(c);
        let (status, text) = server.stop();
        assert_eq!(used, "+OK\r\n", "{live} live tiered definitions serve their last, {last}");
        let room = if live == 63 { "+OK\r\n" } else { "-ERR tiered namespace limit reached\r\n" };
        assert_eq!(created, room, "the booted book holds {live} grants, the tombstones none");
        assert!(status.success(), "the node of {live} stopped gracefully: {status}: {text}");
    }
    seed_tiered_catalog(&dir, LIFETIMES_MAX as u32 + 1);
    let (status, stderr) = boot_refused(&dir);
    assert_eq!(status.code(), Some(1), "65 live tiered definitions are refused at boot: {stderr}");
    assert!(
        stderr.contains("the catalog names 65 live tiered namespaces, more than the 64 tiered"),
        "the refusal names the count and the limit: {stderr}"
    );
    let ahead = inf_store::NsCatalog {
        next_id: 21,
        entries: vec![tiered_definition(20)],
        index: inf_store::IndexCatalog::default(),
        dropped: Vec::new(),
    };
    // The writer refuses a live id at or above its counter, so the counter's
    // bytes (the four little-endian bytes after the version byte) are set here.
    let mut low = ahead.encode();
    low[1..5].copy_from_slice(&18u32.to_le_bytes());
    inf_log::meta::write_meta(&inf_log::fs::StdSegmentFs, &dir, &low).expect("META");
    let (status, stderr) = boot_refused(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status.code(), Some(1), "a counter not past a live id is refused: {stderr}");
    assert!(
        stderr.contains("namespace id 20 is at or above the catalog's next id 18"),
        "the refusal names the id and the counter: {stderr}"
    );
}

/// The `.itier` files of namespace `id` on every shard of `dir`.
fn tier_files(dir: &Path, id: u32) -> usize {
    let Ok(shards) = std::fs::read_dir(dir) else { return 0 };
    shards
        .flatten()
        .filter_map(|shard| std::fs::read_dir(shard.path().join(format!("ns-{id}/cold"))).ok())
        .flat_map(|cold| cold.flatten())
        .filter(|file| file.path().extension().is_some_and(|ext| ext == "itier"))
        .count()
}

/// `field` of `INFO section`'s reply on `c`, as a number.
#[track_caller]
fn info_field(c: &mut TcpStream, section: &[u8], field: &str) -> u64 {
    c.write_all(&resp(&[b"INFO", section])).expect("write");
    let header = line_raw(c);
    let len: usize = header.trim_start_matches('$').trim().parse().expect("a bulk length");
    let mut body = vec![0u8; len + 2];
    hang::read_reply(c, &mut body);
    let text = String::from_utf8_lossy(&body).into_owned();
    text.lines()
        .find_map(|line| line.strip_prefix(&format!("{field}:")))
        .unwrap_or_else(|| panic!("no {field} in {text}"))
        .trim()
        .parse()
        .expect("a number")
}

#[track_caller]
fn line_raw(c: &mut TcpStream) -> String {
    let mut reply = Vec::new();
    let mut byte = [0u8; 1];
    while !reply.ends_with(b"\r\n") {
        hang::read_reply(c, &mut byte);
        reply.push(byte[0]);
    }
    String::from_utf8_lossy(&reply).into_owned()
}

/// The return leg (ADR-0148 D3, ADR-0156 D3): two cells and 64 tiered
/// namespaces, the first written until its tier files are on disk, then
/// dropped. The next tiered `CREATE` answers `+OK` (after `-TRYAGAIN` while
/// the grant retires): the dropped namespace's files were closed and
/// unlinked by the control thread's worker, every cell's receipt followed,
/// and `INFO`'s `retire_worker_jobs` counts at least those files.
#[test]
fn a_dropped_namespaces_lifetime_returns_once_the_worker_retired_its_files() {
    const KEYS: usize = 16_384;
    const BATCH: usize = 512;
    let dir = data_root("return");
    let mut server = start(&dir);
    let mut c = TcpStream::connect(("127.0.0.1", server.port)).expect("connect");
    c.set_read_timeout(Some(hang::HANG)).expect("timeout");
    let created = line(
        &mut c,
        &[
            b"INF.NS",
            b"CREATE",
            b"tiered-00",
            b"MODE",
            b"durable",
            b"MEM-BUDGET",
            b"3mb",
            b"TAIL-STALL-TIMEOUT",
            hang::STALL_MS.to_string().as_bytes(),
        ],
    );
    assert_eq!(created, "+OK\r\n");
    for at in 1..LIFETIMES_MAX {
        let name = format!("tiered-{at:02}");
        let parts: [&[u8]; 7] =
            [b"INF.NS", b"CREATE", name.as_bytes(), b"MODE", b"durable", b"MEM-BUDGET", b"3mb"];
        assert_eq!(line(&mut c, &parts), "+OK\r\n", "{name}");
    }
    let id = ns_id(&mut c, b"tiered-00");
    let mut writer = TcpStream::connect(("127.0.0.1", server.port)).expect("connect");
    writer.set_read_timeout(Some(hang::HANG)).expect("timeout");
    assert_eq!(line(&mut writer, &[b"INF.NS", b"USE", b"tiered-00"]), "+OK\r\n");
    let value = vec![b'v'; 1024];
    let deadline = hang::Deadline::hang("the written namespace's first tier file");
    let mut next = 0usize;
    while tier_files(&dir, id) == 0 {
        deadline.check(|| "the written namespace never flushed a tier file".to_owned());
        let mut wire = Vec::new();
        for i in next..next + BATCH {
            wire.extend_from_slice(&resp(&[
                b"SET",
                format!("k{:06}", i % KEYS).as_bytes(),
                &value,
            ]));
        }
        next += BATCH;
        writer.write_all(&wire).expect("write");
        for _ in 0..BATCH {
            assert_eq!(line_raw(&mut writer), "+OK\r\n");
        }
    }
    drop(writer);
    let files = tier_files(&dir, id);
    let jobs_before = info_field(&mut c, b"tripwires", "retire_worker_jobs");
    assert_eq!(line(&mut c, &[b"INF.NS", b"DROP", b"tiered-00"]), "+OK\r\n");
    let create: [&[u8]; 7] =
        [b"INF.NS", b"CREATE", b"tiered-64", b"MODE", b"durable", b"MEM-BUDGET", b"3mb"];
    let deadline = hang::Deadline::hang("the dropped namespace's lifetime");
    loop {
        let reply = line(&mut c, &create);
        if reply == "+OK\r\n" {
            break;
        }
        assert_eq!(reply, "-TRYAGAIN tiered namespace capacity in use\r\n", "while it retires");
        deadline.check(|| "the dropped namespace's lifetime never returned".to_owned());
        std::thread::sleep(Duration::from_millis(20));
    }
    let left = tier_files(&dir, id);
    let jobs = info_field(&mut c, b"tripwires", "retire_worker_jobs") - jobs_before;
    drop(c);
    let (status, text) = server.stop();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(status.success(), "the node stopped gracefully: {status}: {text}");
    assert_eq!(left, 0, "the dropped namespace's tier files are gone ({files} before the DROP)");
    assert!(jobs >= files as u64, "the worker ran {jobs} jobs for {files} tier files");
}
