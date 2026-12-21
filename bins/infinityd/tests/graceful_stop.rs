//! Review 2026-08-30 F-L15-08 (batch 51, ADR-0124): `SIGTERM` is a
//! graceful stop. Black-box over the real binary — these compile and run
//! against the pre-fix tree, where the child dies by signal 15 with no
//! exit code and the next boot replays every frame.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // harness process, not cell code

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;

use node::{BoxWide, Node, NodeBinary, NodeCommand, NodeError};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// One spawning test at a time (batch 69): macOS sets `CLOEXEC` after
/// `socket(2)`, so a sibling test's `posix_spawn` in that window inherits
/// this test's client socket and its port picker — the client then never
/// sees the server's FIN, and the picked port is a ghost's. Separate
/// processes cannot race this way, so the lock binds the threads of one test
/// process only.
// nextest-in-process: a spawn race between the threads of one test process
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

fn unique() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn data_root(tag: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-graceful-stop")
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
    /// `--port 0` gives every cell its own kernel-assigned port and only
    /// cell 0's is announced, so a multi-cell node takes a probed free
    /// port (the compat harness's pattern).
    fn spawn(dir: &Path, cells: &str, extra: &[&str]) -> Server {
        Self::spawn_mode(dir, cells, extra, true)
    }

    fn spawn_mode(dir: &Path, cells: &str, extra: &[&str], durable: bool) -> Server {
        Self::spawn_by(dir, cells, extra, durable, NodeCommand::spawn)
    }

    /// A durable node that stops at the binary's own `--shutdown-timeout-ms`.
    fn spawn_at_default_stop(dir: &Path, cells: &str, extra: &[&str]) -> Server {
        Self::spawn_by(dir, cells, extra, true, NodeCommand::spawn_at_default_stop)
    }

    fn spawn_by(
        dir: &Path,
        cells: &str,
        extra: &[&str],
        durable: bool,
        start: fn(NodeCommand<BoxWide>) -> Result<Node, NodeError>,
    ) -> Server {
        let command = Self::command(dir, cells, extra, durable);
        let stderr = dir.join(format!("stderr-{}-{}", std::process::id(), unique()));
        let command =
            command.stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")));
        let child = start(command).expect("spawn infinityd");
        let mut server = Server { child, port: 0, stderr };
        let deadline = hang::Deadline::hang("the node's boot");
        loop {
            if let Some(status) = server.child.try_wait().expect("try_wait") {
                panic!("infinityd exited during boot: {status} — {}", server.text());
            }
            if let Some(port) = server
                .text()
                .lines()
                .find_map(|line| line.strip_prefix("infinityd: listening on "))
                .and_then(|port| port.trim().parse().ok())
                && TcpStream::connect(("127.0.0.1", port)).is_ok()
            {
                server.port = port;
                return server;
            }
            deadline.check(|| format!("infinityd never came up: {}", server.text()));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The node's command, its standard error the caller's to set.
    fn command(dir: &Path, cells: &str, extra: &[&str], durable: bool) -> NodeCommand<BoxWide> {
        std::fs::create_dir_all(dir).expect("data dir");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("probe bind")
            .local_addr()
            .expect("addr")
            .port()
            .to_string();
        let mut command = NodeBinary::built().command().args(["--port", &port, "--cells", cells]);
        if durable {
            command = command.arg("--data-dir").arg(dir).args(["--device-probe", "off"]);
        }
        command.args(extra).stdout(Stdio::null())
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    /// `SIGTERM`, then the exit status within the hang bound — `None` if the
    /// process outlived it (it is killed by `Drop`).
    fn sigterm_and_wait(&mut self) -> Option<ExitStatus> {
        sigterm_and_wait(&mut self.child, || {})
    }
}

/// `SIGTERM` to `node`, then its exit status within the hang bound, `None`
/// past it; `each_poll` runs before each look at the node.
fn sigterm_and_wait(node: &mut Node, each_poll: impl Fn()) -> Option<ExitStatus> {
    let sent =
        Command::new("kill").args(["-TERM", &node.id().to_string()]).status().expect("kill(1)");
    assert!(sent.success(), "kill -TERM failed");
    let deadline = hang::Deadline::hang("the node's exit after SIGTERM");
    loop {
        each_poll();
        if let Some(status) = node.try_wait().expect("try_wait") {
            return Some(status);
        }
        if deadline.passed() {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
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

struct Client(TcpStream);

impl Client {
    fn connect(port: u16) -> Client {
        // macOS answers a connect right behind a closed one on the same
        // pair with a transient `EADDRNOTAVAIL` (batch 69): retry briefly.
        let deadline = hang::Deadline::hang("a connection");
        let c = loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(c) => break c,
                Err(e) if !deadline.passed() => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("connect: {e:?}"),
            }
        };
        c.set_read_timeout(Some(hang::HANG)).expect("timeout");
        c.set_nodelay(true).expect("nodelay");
        Client(c)
    }

    #[track_caller]
    fn call(&mut self, parts: &[&[u8]]) -> Vec<u8> {
        let deadline = hang::Deadline::hang("the node's loading");
        loop {
            self.0.write_all(&resp(parts)).expect("write");
            let reply = self.read_reply();
            if !reply.starts_with(b"-LOADING") {
                return reply;
            }
            deadline.check(|| "still loading".to_owned());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[track_caller]
    fn read_line(&mut self) -> Vec<u8> {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            hang::read_reply(&mut self.0, &mut byte);
            line.push(byte[0]);
            if line.ends_with(b"\r\n") {
                return line;
            }
        }
    }

    #[track_caller]
    fn read_reply(&mut self) -> Vec<u8> {
        let mut reply = self.read_line();
        if reply[0] == b'$' && !reply.starts_with(b"$-1") {
            let len: usize = std::str::from_utf8(&reply[1..reply.len() - 2])
                .expect("utf8")
                .parse()
                .expect("len");
            let mut payload = vec![0u8; len + 2];
            hang::read_reply(&mut self.0, &mut payload);
            reply.extend_from_slice(&payload);
        }
        reply
    }

    #[track_caller]
    fn ok(&mut self, parts: &[&[u8]]) {
        let reply = self.call(parts);
        assert_eq!(reply, b"+OK\r\n", "{}", String::from_utf8_lossy(&reply));
    }

    #[track_caller]
    fn info_field(&mut self, section: &[u8], field: &str) -> String {
        let text = self.call(&[b"INFO", section]);
        let text = String::from_utf8_lossy(&text).into_owned();
        text.lines()
            .find_map(|line| line.strip_prefix(&format!("{field}:")))
            .unwrap_or_else(|| panic!("no {field} in {text}"))
            .trim()
            .to_string()
    }
}

/// `INFO` is cell-scoped for `# Persistence`: connect until every cell
/// of the node has answered, and return `field` per cell (every tier
/// since batch 70: the macOS accept hand-off, ADR-0128).
fn per_cell_field(port: u16, cells: usize, section: &[u8], field: &str) -> Vec<(u16, String)> {
    let mut seen = std::collections::BTreeMap::new();
    let deadline = hang::Deadline::hang("a connection on each cell");
    while seen.len() < cells {
        let mut c = Client::connect(port);
        let cell: u16 = c.info_field(b"server", "cell").parse().expect("cell id");
        let value = c.info_field(section, field);
        seen.insert(cell, value);
        deadline.check(|| format!("never reached every cell: {seen:?}"));
    }
    seen.into_iter().collect()
}

const N: usize = 4_000;

#[test]
fn cache_boot_setting_is_reported_by_every_cell_and_stays_immutable() {
    let _one_at_a_time = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for (tag, flags, value) in [
        ("cache-default", vec![], "1024"),
        ("cache-off", vec!["--doc-path-cache-size", "0"], "0"),
        ("cache-limit", vec!["--doc-path-cache-size", "4096"], "4096"),
    ] {
        let dir = data_root(tag);
        let mut server = Server::spawn_mode(&dir, "2", &flags, false);
        let mut seen = std::collections::BTreeSet::new();
        let expected = resp(&[b"doc-path-cache-size", value.as_bytes()]);
        for _ in 0..128 {
            let mut client = Client::connect(server.port);
            let cell = client.info_field(b"server", "cell");
            client.0.write_all(&resp(&[b"CONFIG", b"GET", b"doc-path-cache-size"])).unwrap();
            let mut reply = vec![0; expected.len()];
            client.0.read_exact(&mut reply).unwrap();
            assert_eq!(reply, expected, "cache config differs on cell {cell}");
            let refused = client.call(&[b"CONFIG", b"SET", b"doc-path-cache-size", b"1"]);
            assert!(refused.starts_with(b"-ERR"));
            assert!(String::from_utf8_lossy(&refused).contains("immutable config"));
            seen.insert(cell);
            if seen.len() == 2 {
                break;
            }
        }
        assert_eq!(seen.len(), 2, "cache setting did not reach every cell");
        assert!(server.sigterm_and_wait().unwrap().success());
        drop(server);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// The process supervisor must sample memory-only boots as well as durable
/// boots, refresh after a real allocation, and still leave on graceful stop.
/// Omitting its sample call makes the positive-RSS deadline below go red.
#[cfg(target_os = "linux")]
#[test]
fn process_samples_refresh_in_memory_and_durable_nodes() {
    let _one_at_a_time = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for durable in [false, true] {
        let dir = data_root(if durable { "samples-durable" } else { "samples-memory" });
        let mut server = Server::spawn_mode(&dir, "2", &[], durable);
        let mut client = Client::connect(server.port);
        let before = wait_rss(&mut client, 0);
        let value = vec![b'x'; 32 * 1024];
        for key in 0..512 {
            client.ok(&[b"SET", format!("sample:{key}").as_bytes(), &value]);
        }
        let after = wait_rss(&mut client, before + (8 << 20));
        assert!(after > before, "durable={durable}: RSS did not refresh");
        for name in ["used_cpu_sys", "used_cpu_user"] {
            let seconds: f64 = client.info_field(b"cpu", name).parse().expect("CPU seconds");
            assert!(seconds.is_finite() && seconds >= 0.0, "{name}={seconds}");
        }
        let status = server.sigterm_and_wait().expect("supervisor exits");
        assert!(status.success(), "{}", server.text());
    }
}

#[cfg(target_os = "linux")]
fn wait_rss(client: &mut Client, floor: u64) -> u64 {
    let deadline = hang::Deadline::hang("the process sample");
    loop {
        let bytes = client.call(&[b"INFO", b"memory"]);
        let text = std::str::from_utf8(&bytes).expect("INFO is UTF-8");
        let field = |key: &str| -> u64 {
            text.lines()
                .find_map(|line| line.strip_prefix(key))
                .expect("RSS field")
                .trim()
                .parse()
                .expect("RSS bytes")
        };
        let rss = field("process_rss:");
        assert_eq!(rss, field("used_memory_rss:"), "one board sample per reply");
        if rss > floor {
            return rss;
        }
        deadline.check(|| format!("process sample failed to exceed {floor}: {text}"));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Pre-fix: the child dies by signal 15 — no exit code, no `clean stop`
/// line. Post-fix a client with a pipeline still arriving is answered up
/// to the stop (every executed command is answered; input after the mark
/// is dropped unexecuted — QUIT's rule, ADR-0124 D2) and then sees a
/// clean EOF, not a reset.
#[test]
fn sigterm_drains_and_exits_zero() {
    let _one_at_a_time = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = data_root("exit");
    let mut server = Server::spawn(&dir, "2", &[]);
    let mut c = Client::connect(server.port);
    c.ok(&[b"INF.NS", b"CREATE", b"esec", b"MODE", b"durable", b"FSYNC", b"everysec"]);
    c.ok(&[b"INF.NS", b"USE", b"esec"]);
    let mut wire = Vec::new();
    for i in 0..N {
        wire.extend_from_slice(&resp(&[b"SET", format!("k{i}").as_bytes(), b"v"]));
    }
    c.0.write_all(&wire).expect("pipeline");
    let status = server.sigterm_and_wait();
    let text = server.text();
    let status = status.unwrap_or_else(|| panic!("still running after SIGTERM: {text}"));
    assert_eq!(status.code(), Some(0), "not a clean exit: {status} — {text}");
    assert!(text.contains("infinityd: clean stop"), "no clean-stop line: {text}");
    // A prefix of the pipeline's replies, every one `+OK`, then a clean
    // EOF (no reset).
    let mut rest = Vec::new();
    let read = c.0.read_to_end(&mut rest);
    assert!(read.is_ok(), "the close was a reset, not a FIN: {read:?}");
    let lines: Vec<&[u8]> = rest.split(|&b| b == b'\n').filter(|l| !l.is_empty()).collect();
    assert!(!lines.is_empty(), "no reply reached the client");
    assert!(lines.len() <= N, "more replies than commands: {}", lines.len());
    assert!(
        lines.iter().all(|l| *l == b"+OK\r"),
        "a reply is not +OK: {:?}",
        &rest[..64.min(rest.len())]
    );
}

/// Pre-fix: the everysec keys survive only because a process death keeps
/// the page cache, and the next boot replays every frame (`recover_
/// replay_frames > 0` on every cell) — there is no stop checkpoint.
#[test]
fn sigterm_keeps_every_acked_write_and_the_next_boot_replays_nothing() {
    let _one_at_a_time = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = data_root("replay");
    let mut server = Server::spawn(&dir, "2", &[]);
    let mut c = Client::connect(server.port);
    c.ok(&[b"INF.NS", b"CREATE", b"esec", b"MODE", b"durable", b"FSYNC", b"everysec"]);
    c.ok(&[b"INF.NS", b"USE", b"esec"]);
    let mut wire = Vec::new();
    for i in 0..N {
        wire.extend_from_slice(&resp(&[b"SET", format!("k{i}").as_bytes(), b"v"]));
    }
    c.0.write_all(&wire).expect("pipeline");
    for _ in 0..N {
        assert_eq!(c.read_reply(), b"+OK\r\n");
    }
    drop(c);
    let status = server.sigterm_and_wait();
    let text = server.text();
    let status = status.unwrap_or_else(|| panic!("still running after SIGTERM: {text}"));
    assert_eq!(status.code(), Some(0), "not a clean exit: {status} — {text}");
    drop(server);

    let server = Server::spawn(&dir, "2", &[]);
    let mut c = Client::connect(server.port);
    c.ok(&[b"INF.NS", b"USE", b"esec"]);
    let dbsize = c.call(&[b"DBSIZE"]);
    assert_eq!(dbsize, format!(":{N}\r\n").as_bytes(), "acked writes lost across the stop");
    // Pre-fix: no checkpoint at all (`recover_ckpt_bytes:0` — 4 000 small
    // SETs never reach the bytes trigger) and the whole tail replays.
    // Every cell, on every tier (batch 69 had this Linux-only: the macOS
    // listener group handed every connection to one cell — lane L11 N19,
    // fixed by the accept hand-off in batch 70).
    let ckpt = per_cell_field(server.port, 2, b"persistence", "recover_ckpt_bytes");
    assert!(ckpt.iter().all(|(_, v)| v != "0"), "no stop checkpoint was loaded: {ckpt:?}");
    let replayed = per_cell_field(server.port, 2, b"persistence", "recover_replay_records");
    assert!(replayed.iter().all(|(_, v)| v == "0"), "a clean stop still paid replay: {replayed:?}");
}

/// `--shutdown-checkpoint off`: still a clean exit, still every acked
/// write, and the next boot replays the tail (the operator chose it).
#[test]
fn shutdown_checkpoint_off_is_a_clean_exit_that_replays() {
    let _one_at_a_time = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = data_root("nockpt");
    let mut server = Server::spawn(&dir, "1", &["--shutdown-checkpoint", "off"]);
    let mut c = Client::connect(server.port);
    c.ok(&[b"INF.NS", b"CREATE", b"esec", b"MODE", b"durable", b"FSYNC", b"everysec"]);
    c.ok(&[b"INF.NS", b"USE", b"esec"]);
    for i in 0..64 {
        c.ok(&[b"SET", format!("k{i}").as_bytes(), b"v"]);
    }
    drop(c);
    let status = server.sigterm_and_wait().expect("exited");
    assert_eq!(status.code(), Some(0), "{}", server.text());
    drop(server);
    let server = Server::spawn(&dir, "1", &[]);
    let mut c = Client::connect(server.port);
    c.ok(&[b"INF.NS", b"USE", b"esec"]);
    assert_eq!(c.call(&[b"DBSIZE"]), b":64\r\n");
    assert_eq!(c.info_field(b"persistence", "recover_ckpt_bytes"), "0");
    assert_eq!(c.info_field(b"persistence", "recover_replay_records"), "64");
}

/// Batch 71 (L11, Linux/io_uring): a close over unread input, measured.
/// One write pipelines `N` SETs, a `QUIT`, then `N` more SETs the server
/// never reads: every reply up to and including QUIT's `+OK` reaches the
/// client, whatever the kernel does with the tail (Linux answers a close
/// over unread receive data with RST, exactly as Redis 8.0.5 does on the
/// same probe; the driver having drained the pipeline first ends in a
/// FIN instead). The pool is four 4 KiB buffers, so the pipeline runs
/// well past it and multishot recv pauses and resumes underneath.
#[test]
fn quit_past_the_pool_delivers_every_earlier_reply() {
    let _one_at_a_time = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = data_root("quit-pool");
    let server = Server::spawn(&dir, "1", &["--buffers", "4", "--buf-size", "4096"]);
    let mut c = Client::connect(server.port);
    assert_eq!(c.call(&[b"PING"]), b"+PONG\r\n");
    let mut wire = Vec::new();
    for i in 0..N {
        wire.extend_from_slice(&resp(&[b"SET", format!("k{i}").as_bytes(), b"v"]));
    }
    wire.extend_from_slice(&resp(&[b"QUIT"]));
    for i in 0..N {
        wire.extend_from_slice(&resp(&[b"SET", format!("z{i}").as_bytes(), b"v"]));
    }
    c.0.write_all(&wire).expect("pipeline");
    let mut rest = Vec::new();
    let tail = c.0.read_to_end(&mut rest);
    let replies = rest.split(|&b| b == b'\n').filter(|l| *l == b"+OK\r").count();
    assert_eq!(replies, N + 1, "replies before the close (tail {tail:?})");
    assert!(
        tail.is_ok()
            || tail.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset),
        "the tail is neither EOF nor a reset: {tail:?}"
    );
}

/// The node's thread of this name, by `/proc/<pid>/task/*/comm`.
#[cfg(target_os = "linux")]
fn node_thread(pid: u32, name: &str) -> i32 {
    let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).expect("the node's threads");
    let named = tasks.flatten().find_map(|task| {
        let comm = std::fs::read_to_string(task.path().join("comm")).ok()?;
        (comm.trim() == name).then(|| task.file_name().to_str()?.parse().ok()).flatten()
    });
    named.unwrap_or_else(|| panic!("the node has no thread {name}"))
}

/// Threads of the node, each stopped alone by `PTRACE_SEIZE` and
/// `PTRACE_INTERRUPT`; its exit, once the process ends, reaped with
/// `__WALL`, without which the process's own exit would stay unreported.
/// It borrows the node's `Server`, so it drops first, by type: its drop
/// lets each thread go before the node's kill and reap, and a failed leg's
/// unwind never waits on an exit only its tracer can reap.
#[cfg(target_os = "linux")]
struct HeldThreads<'server> {
    server: &'server mut Server,
    tids: Vec<i32>,
}

#[cfg(target_os = "linux")]
impl Drop for HeldThreads<'_> {
    fn drop(&mut self) {
        self.tids.retain(|&tid| {
            // SAFETY: ptrace(2) on a thread this test seized, no address or
            // data argument; it is in a ptrace-stop (never resumed), or gone.
            let detached = unsafe { libc::ptrace(libc::PTRACE_DETACH, tid, 0, 0) };
            detached != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        });
        if self.tids.is_empty() {
            return;
        }
        // Not detachable: the node is killed and each such thread's exit
        // reaped here, polled under a bound, the reaps its parent's wait needs.
        let pid = i32::try_from(self.server.child.id()).expect("a pid fits an i32");
        // SAFETY: kill(2) of this test's own child.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        let deadline = hang::Deadline::hang("the seized threads' reap");
        while !self.tids.is_empty() && !deadline.passed() {
            self.tids.retain(|&tid| {
                let mut status = 0;
                // SAFETY: waitpid(2) on a seized thread into a stack int.
                let reaped =
                    unsafe { libc::waitpid(tid, &raw mut status, libc::__WALL | libc::WNOHANG) };
                reaped == 0
            });
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(target_os = "linux")]
impl<'server> HeldThreads<'server> {
    fn seize(server: &'server mut Server, names: &[&str]) -> HeldThreads<'server> {
        let pid = server.child.id();
        let mut held = HeldThreads { server, tids: Vec::new() };
        for name in names {
            held.hold(node_thread(pid, name));
        }
        held
    }

    fn hold(&mut self, tid: i32) {
        // SAFETY: ptrace(2) requests on a thread of this test's own child,
        // with no address or data argument.
        let seized = unsafe { libc::ptrace(libc::PTRACE_SEIZE, tid, 0, 0) };
        assert_eq!(
            seized,
            0,
            "PTRACE_SEIZE of thread {tid} refused: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: as above.
        let interrupted = unsafe { libc::ptrace(libc::PTRACE_INTERRUPT, tid, 0, 0) };
        assert_eq!(interrupted, 0, "PTRACE_INTERRUPT refused: {}", std::io::Error::last_os_error());
        let mut status = 0;
        // SAFETY: waitpid(2) on the seized thread into a stack int.
        let waited = unsafe { libc::waitpid(tid, &raw mut status, libc::__WALL) };
        assert_eq!(waited, tid, "the seized thread's stop: {}", std::io::Error::last_os_error());
        self.tids.push(tid);
    }

    /// `SIGTERM`, then the node's exit status within the hang bound, each held
    /// thread's exit reaped on the way: the process's own waits for them.
    fn sigterm_and_wait(&mut self) -> Option<ExitStatus> {
        let tids = &self.tids;
        sigterm_and_wait(&mut self.server.child, || {
            for &tid in tids {
                let mut status = 0;
                // SAFETY: waitpid(2) on a seized thread into a stack int.
                let _ =
                    unsafe { libc::waitpid(tid, &raw mut status, libc::__WALL | libc::WNOHANG) };
            }
        })
    }
}

/// The held leg's backstop: should the leg outlive two hang bounds, its
/// boot's wait and its stop's, the node is killed and this process exits
/// naming the leg's witness, so no plant reads as a hang. Disarmed by its
/// drop.
#[cfg(target_os = "linux")]
struct Watchdog {
    disarm: Option<std::sync::mpsc::Sender<()>>,
}

#[cfg(target_os = "linux")]
impl Watchdog {
    /// Armed before the node starts, so it outlives the node's drop; `pid`
    /// holds the node's pid once spawned (0 before).
    fn arm(pid: std::sync::Arc<AtomicU32>) -> Watchdog {
        let (disarm, armed) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let outlived = |_| {
                armed.recv_timeout(hang::HANG) == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            };
            if (0..2).all(outlived) {
                eprintln!("HELD_NODE_NO_EXIT: watchdog: the held leg outlived two hang bounds");
                if let Ok(pid @ 1..) = i32::try_from(pid.load(Ordering::Relaxed)) {
                    // SAFETY: kill(2) of this test's own child.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
                std::process::exit(101);
            }
        });
        Watchdog { disarm: Some(disarm) }
    }
}

#[cfg(target_os = "linux")]
impl Drop for Watchdog {
    fn drop(&mut self) {
        drop(self.disarm.take());
    }
}

/// A quiet node stopped at the shipped `--shutdown-timeout-ms` exits 0: the
/// binary's own half of ADR-0240 A1.5, from the signal's wake to the end of
/// the cells' threads, where the simulator plays the assembly itself. A device
/// stalled past the default ends a try with exit 1, by a cell's deadline or
/// the node's bound, so tries repeat until one exits 0: load delays that and
/// never fails it, and a stop with 10 s of waits of its own never reaches it.
/// Any other end is red at once.
#[test]
fn a_quiet_stop_at_the_shipped_default_exits_zero() {
    let _one_at_a_time = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let deadline = hang::Deadline::hang("a quiet stop that exits 0 at the shipped default");
    for tries in 1.. {
        let dir = data_root("quiet-default");
        let mut server = Server::spawn_at_default_stop(&dir, "2", &[]);
        let mut c = Client::connect(server.port);
        c.ok(&[b"INF.NS", b"CREATE", b"quiet", b"MODE", b"durable", b"FSYNC", b"everysec"]);
        c.ok(&[b"INF.NS", b"USE", b"quiet"]);
        c.ok(&[b"SET", b"k", b"v"]);
        drop(c);
        let status = server.sigterm_and_wait();
        let text = server.text();
        let status = status.unwrap_or_else(|| panic!("still running after SIGTERM: {text}"));
        if status.code() == Some(0) {
            assert!(text.contains("infinityd: clean stop"), "no clean-stop line: {text}");
            return;
        }
        assert_eq!(status.code(), Some(1), "neither a clean stop nor its deadline: {text}");
        deadline.check(|| format!("QUIET_STOP: none of {tries} stops exited 0: {text}"));
    }
}

/// A durable node whose `inf-control` thread is stopped alone, stopped at the
/// shipped `--shutdown-timeout-ms`: its stop reaches the transport's rows,
/// each cell's lane is never released by the held worker, so no cell reaches
/// `Drained` and each cell's stop deadline fires: the node exits 1 with the
/// timeout's text naming that default and the transport, never 101 (a backing
/// dropped before its retirement) or 134. It takes no checkpoint, whose
/// barriers the deadline would have to outlast, so a slow device moves the
/// drain only toward this verdict (ADR-0240 A1.5). A stop can lose that text
/// to the node's bound: a cell read the stop 5 s after `main`, or the thread
/// was stopped inside a print of its own, holding standard error's lock. So
/// the stop repeats until a cell's deadline ends one; any status but 1 is red
/// at once.
#[test]
#[cfg(target_os = "linux")]
fn a_held_control_thread_ends_the_stop_at_its_deadline() {
    /// The binary's `--shutdown-timeout-ms` default, as the exit line says it.
    const SHIPPED: &str = "stop drain timed out after 10000 ms";
    let _one_at_a_time = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let deadline = hang::Deadline::hang("a stop that a cell's own deadline ends");
    let text = loop {
        let text = stop_with_a_held_control_thread();
        if text.contains(SHIPPED) {
            break text;
        }
        deadline.check(|| format!("HELD_NODE_EXIT: no stop ended by a cell's deadline: {text}"));
    };
    // The line names the wait that holds the stop, the transport's, and
    // that no cell drained.
    assert!(text.contains(", held by "), "the timeout line names no hold: {text}");
    assert!(text.contains("Transport"), "the stop's hold is its transport: {text}");
    assert!(text.contains("(0 of 2 cells drained)"), "the drained cells' count: {text}");
}

/// One stop of a node whose `inf-control` thread is held: exit 1. Returns its
/// standard error.
#[cfg(target_os = "linux")]
fn stop_with_a_held_control_thread() -> String {
    let dir = data_root("held-control");
    let node_pid = std::sync::Arc::new(AtomicU32::new(0));
    let _watchdog = Watchdog::arm(std::sync::Arc::clone(&node_pid));
    let mut server = Server::spawn_at_default_stop(&dir, "2", &["--shutdown-checkpoint", "off"]);
    node_pid.store(server.child.id(), Ordering::Relaxed);
    let mut c = Client::connect(server.port);
    c.ok(&[b"INF.NS", b"CREATE", b"held", b"MODE", b"durable", b"FSYNC", b"everysec"]);
    drop(c);
    let mut held = HeldThreads::seize(&mut server, &["inf-control"]);
    let status = held.sigterm_and_wait().unwrap_or_else(|| {
        let text = held.server.text();
        panic!("HELD_NODE_NO_EXIT: still running with its control thread held: {text}")
    });
    drop(held);
    let text = server.text();
    assert_eq!(status.code(), Some(1), "HELD_NODE_EXIT: {status}, not 1 — {text}");
    text
}

/// One stop of a node whose named cells' threads are stopped alone: 64
/// `always` writes acknowledged, the threads held, `SIGTERM`. The node exits 1
/// and the next boot has every write. Returns its standard error.
#[cfg(target_os = "linux")]
fn stop_with_held_cells(cells: &str, held: &[&str]) -> String {
    let dir = data_root("held-cells");
    let key = |i: usize| format!("k{i}").into_bytes();
    let mut server = Server::spawn_at_default_stop(&dir, cells, &[]);
    let mut c = Client::connect(server.port);
    c.ok(&[b"INF.NS", b"CREATE", b"acked", b"MODE", b"durable", b"FSYNC", b"always"]);
    c.ok(&[b"INF.NS", b"USE", b"acked"]);
    // One pipeline: the writes share their syncs.
    let sets: Vec<u8> = (0..64).flat_map(|i| resp(&[b"SET", &key(i), &key(i)])).collect();
    c.0.write_all(&sets).expect("pipeline");
    for _ in 0..64 {
        assert_eq!(c.read_reply(), b"+OK\r\n");
    }
    drop(c);
    let mut threads = HeldThreads::seize(&mut server, held);
    let status = threads.sigterm_and_wait().unwrap_or_else(|| {
        let text = threads.server.text();
        panic!("HELD_CELL_NO_EXIT: still running, {held:?} of {cells} held: {text}")
    });
    drop(threads);
    let text = server.text();
    assert_eq!(status.code(), Some(1), "HELD_CELL_EXIT: {status}, not 1, {held:?} held: {text}");
    assert!(!text.contains("clean stop"), "HELD_CELL_EXIT: a clean stop's line: {text}");
    drop(server);

    let server = Server::spawn(&dir, cells, &[]);
    let mut c = Client::connect(server.port);
    c.ok(&[b"INF.NS", b"USE", b"acked"]);
    for i in 0..64 {
        let value = key(i);
        let whole = format!("${}\r\n{}\r\n", value.len(), String::from_utf8_lossy(&value));
        assert_eq!(c.call(&[b"GET", &value]), whole.as_bytes(), "an acked write lost: k{i}");
    }
    text
}

/// A cell blocked outside its loop reads no deadline, and with every cell so
/// the node's own bound alone ends the stop: `main` holds it, 5 s past
/// `--shutdown-timeout-ms` (ADR-0231 D3). A held thread stays held however long the
/// box takes, so the status is an order and no time. `main`'s line, which
/// names each held cell, is a write it waits 1 s for: load can cost a stop
/// its line, so it is asked over repeated stops.
/// The control holds one cell of two: its sibling's deadline ends that node
/// with no bound of `main`'s, and whichever of the two speaks first.
// nextest-long: 49 s
#[test]
#[cfg(target_os = "linux")]
fn a_held_cell_ends_the_stop_at_the_nodes_bound() {
    let _one_at_a_time = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for (cells, held) in [("1", &["cell-0"][..]), ("2", &["cell-0", "cell-1"][..])] {
        let deadline = hang::Deadline::hang("a stop whose line names each held cell");
        loop {
            let text = stop_with_held_cells(cells, held);
            assert!(
                !text.contains("stop drain timed out"),
                "a held cell read its deadline: {text}"
            );
            let names = |line: &str| {
                (0..held.len()).all(|n| line.contains(&format!("cell {n} (has not read the stop)")))
            };
            if text.lines().any(|line| line.contains("stop bound passed") && names(line)) {
                break;
            }
            deadline.check(|| format!("HELD_CELL_LINE: no line names {held:?}: {text}"));
        }
    }
    stop_with_held_cells("2", &["cell-1"]);
}

/// The node's standard error is a pipe nobody reads, filled after its boot.
/// Cell 0 blocks in its `stop requested` line before it sets its deadline,
/// holding std's lock, and its peer's deadline line blocks on that lock: no
/// cell ends the node. `main`'s bound does, its own line given up (ADR-0231 D3). A full
/// pipe stays full however long the box takes, so the status is an order.
// nextest-long: 17 s
#[test]
#[cfg(target_os = "linux")]
fn a_full_stderr_pipe_does_not_hold_the_stop() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let _one_at_a_time = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = data_root("full-stderr");
    let (pipe, node_end) = std::io::pipe().expect("a pipe");
    let command = Server::command(&dir, "2", &[], true).stderr(node_end);
    // Opens of the pipe's own, so `O_NONBLOCK` is theirs alone: a duplicate
    // would share the flag with the node, whose prints would fail, not block.
    let path = format!("/proc/self/fd/{}", pipe.as_raw_fd());
    let open = |options: &mut std::fs::OpenOptions| {
        options.custom_flags(libc::O_NONBLOCK).open(&path).expect("the pipe opens again")
    };
    let mut reads = open(std::fs::OpenOptions::new().read(true));
    let mut fills = open(std::fs::OpenOptions::new().write(true));
    let mut node = command.spawn_at_default_stop().expect("spawn infinityd");

    let boot = hang::Deadline::hang("the node's boot");
    let mut said = Vec::new();
    let mut read_all = |said: &mut Vec<u8>| match reads.read_to_end(said) {
        Ok(_) => {}
        Err(empty) if empty.kind() == std::io::ErrorKind::WouldBlock => {}
        Err(error) => panic!("the node's standard error: {error}"),
    };
    let port = loop {
        read_all(&mut said);
        let text = String::from_utf8_lossy(&said);
        let listening = text.split_once("infinityd: listening on ").and_then(|(_, rest)| {
            rest.split_once('\n').and_then(|(port, _)| port.trim().parse::<u16>().ok())
        });
        if let Some(port) = listening {
            break port;
        }
        assert!(node.try_wait().expect("try_wait").is_none(), "exited during boot: {text}");
        boot.check(|| format!("infinityd never came up: {text}"));
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(Client::connect(port).call(&[b"PING"]), b"+PONG\r\n");
    read_all(&mut said);

    // A byte a write, so no page of the pipe keeps room: full is `EAGAIN`,
    // never a count of bytes.
    let full = loop {
        if let Err(error) = fills.write_all(b"#") {
            break error;
        }
    };
    assert_eq!(full.kind(), std::io::ErrorKind::WouldBlock, "the pipe's fill: {full}");
    drop(fills);
    let status = sigterm_and_wait(&mut node, || {}).unwrap_or_else(|| {
        panic!("FULL_STDERR_NO_EXIT: still running after SIGTERM, its standard error full")
    });
    let mut after = Vec::new();
    read_all(&mut after);
    let after = String::from_utf8_lossy(&after);
    assert!(!after.contains("stop requested"), "VACUOUS: the pipe took the stop's line: {after}");
    assert_eq!(status.code(), Some(1), "FULL_STDERR_EXIT: {status}, not 1");
}

/// A durable node whose every cell fails its first step after its
/// tier-file transport part arrived: a `--pin-start` past `CPU_SETSIZE`
/// refuses each cell's pinning. The node exits 1 with `cell N failed:` and
/// the pinning's text, never 101: the part is never dropped. (A port held
/// by another listener is refused by the node's port probe before any
/// cell, so a refused bind is no cell failure the node can reach.)
#[test]
#[cfg(target_os = "linux")]
fn a_cell_failure_after_its_part_arrived_exits_one() {
    let _one_at_a_time = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = data_root("cell-fails");
    std::fs::create_dir_all(&dir).expect("data dir");
    let stderr = dir.join("stderr");
    let mut child = NodeBinary::built()
        .command()
        .args(["--port", "0", "--cells", "2", "--pin-start", "4096"])
        .arg("--data-dir")
        .arg(&dir)
        .args(["--device-probe", "off"])
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")))
        .spawn()
        .expect("spawn infinityd");
    let deadline = hang::Deadline::hang("the node's exit");
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        deadline.check(|| "the node never exited with its cells unpinnable".to_owned());
        std::thread::sleep(Duration::from_millis(20));
    };
    let text = std::fs::read_to_string(&stderr).unwrap_or_default();
    assert_eq!(status.code(), Some(1), "CELL_FAILURE_EXIT: {status}, not 1 — {text}");
    assert!(text.contains("failed:"), "CELL_FAILURE_EXIT: no cell failure line: {text}");
    assert!(text.contains("CPU_SETSIZE"), "CELL_FAILURE_EXIT: no pinning text: {text}");
}
