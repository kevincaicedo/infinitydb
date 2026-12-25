#![allow(
    clippy::disallowed_methods,
    reason = "harness crate: process deadlines and run stamps, not cell code"
)]
//! Shared process plumbing and the matrix-compare loop for the compat
//! lanes: the pinned redis-server oracle (spawned from PATH, or
//! `INF_COMPAT_ORACLE_ADDR` for the dockerized CI pin) and the real
//! `infinityd` candidate (`INFINITYD_BIN` — review 2026-08-30,
//! F-L19-09: until this mode existed, every compat claim was proven
//! against one in-process `Keyspace` with no cells, no namespaces and
//! no tier).
//!
//! [`node`] starts every candidate, under the box's node lock.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::matrix::{Case, Check};
use crate::resp::{encode_command, frame_len};

// The one way a test starts `infinityd`: every node holds the box's node
// lock shared from before its first ring to its exit (ADR-0203 D1).
// Compat's tests reach it here, never by a `#[path]` of their own: its
// in-process state exists once per copy, and a nested start through a
// second copy would wait on a writer that waits on it. A plain comment: an
// outer doc comment here would make rustdoc name the module's doctests by
// this file.
#[path = "../../../bins/infinityd/tests/support/node.rs"]
pub mod node;
// The one hang bound of the workspace's tests, which `node` takes from here.
#[path = "../../../bins/infinityd/tests/support/hang.rs"]
pub mod hang;

use node::{Node, NodeBinary};

/// A spawned server's process: the oracle's own child, or a node the
/// [`node`] module started, which holds the node lock until it exits.
enum Spawned {
    Oracle(Child),
    Node(Node),
}

impl Spawned {
    fn id(&self) -> u32 {
        match self {
            Spawned::Oracle(child) => child.id(),
            Spawned::Node(node) => node.id(),
        }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        match self {
            Spawned::Oracle(child) => child.try_wait(),
            Spawned::Node(node) => node.try_wait(),
        }
    }

    fn kill(&mut self) -> std::io::Result<()> {
        match self {
            Spawned::Oracle(child) => child.kill(),
            Spawned::Node(node) => node.kill(),
        }
    }

    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        match self {
            Spawned::Oracle(child) => child.wait(),
            Spawned::Node(node) => node.wait(),
        }
    }
}

/// A spawned server process killed on drop. The scratch directory goes
/// with it — unless the dropping thread is panicking and the process
/// wrote a log there: a failing test keeps the directory and prints the
/// log tail (batch 59: two flakes in batches 57/58 left no evidence
/// because the node died mid-test and this `rm` took `infinityd.log`).
pub struct ProcessGuard {
    process: Spawned,
    scratch: Option<PathBuf>,
    /// The process's stderr file inside `scratch`, when it has one.
    log: Option<PathBuf>,
}

/// Bytes of the kept log printed on failure.
const LOG_TAIL_BYTES: usize = 16 * 1024;

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        // Whether the process ended on its own before the test did — a
        // node that died mid-test is the evidence this guard used to erase.
        let exited = self.process.try_wait().ok().flatten();
        let _ = self.process.kill();
        let _ = self.process.wait();
        let Some(dir) = self.scratch.take() else { return };
        if std::thread::panicking()
            && let Some(log) = &self.log
        {
            let bytes = std::fs::read(log).unwrap_or_default();
            let tail = &bytes[bytes.len().saturating_sub(LOG_TAIL_BYTES)..];
            let state = match exited {
                Some(status) => format!("exited before the test ended: {status}"),
                None => "still running at teardown (killed)".to_string(),
            };
            eprintln!(
                "--- kept {} (test failed; process {state}); log tail:\n{}--- end of log tail",
                dir.display(),
                String::from_utf8_lossy(tail)
            );
            return;
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}

impl ProcessGuard {
    /// The scratch directory (kept on failure — see the type doc).
    pub fn scratch_dir(&self) -> Option<&Path> {
        self.scratch.as_deref()
    }

    /// The spawned process's pid (what `INFO server:process_id` must name).
    pub fn pid(&self) -> u32 {
        self.process.id()
    }

    /// The port the node was started on, which its start picked or its test named.
    fn node_port(&self) -> u16 {
        match &self.process {
            Spawned::Node(node) => node.port(),
            Spawned::Oracle(_) => panic!("an oracle's port is its caller's"),
        }
    }

    /// Waits up to the hang bound for the process to exit on its own; `None`
    /// when it is still running (a refusal a test asserts on must exit).
    pub fn wait_exit(&mut self) -> Option<ExitStatus> {
        let deadline = hang::Deadline::hang("the process's exit");
        loop {
            if let Ok(Some(status)) = self.process.try_wait() {
                return Some(status);
            }
            if deadline.passed() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The process's log so far (empty when it has none).
    pub fn log_text(&self) -> String {
        self.log
            .as_ref()
            .map(|p| std::fs::read_to_string(p).unwrap_or_default())
            .unwrap_or_default()
    }
}

/// A port for one spawned oracle, never repeated within this process (a
/// node's port is its start's to pick: [`node::NodeCommand::on_free_port`])
/// (batch 59). The old `bind(0)`-then-drop probe released the port before
/// the node bound it, and the kernel's ephemeral pick repeats within a few
/// hundred draws — in the full lane two spawning tests took one port and
/// the second `infinityd` *joined* the first's `SO_REUSEPORT` group (the
/// batch-57 "eight PONGs" and the batch-58 reset). Now: a process-wide
/// counter from a per-process base, each candidate confirmed free by a
/// plain bind (which a foreign reuseport group also refuses), so two
/// callers here never share a port and a foreign owner is skipped.
///
/// The range sits below the kernel's ephemeral floor (`ip_local_port_range`
/// starts at 32768 by default; batch 61): a process that took its port
/// from `bind(0)` — every probe script, a leftover measurement node —
/// can never land on a harness port, and only a hand-chosen `--port`
/// remains, which readiness's identity check names.
pub fn reserve_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    // The base is per process (pid-derived) so two harness processes on
    // one box start from different points of the range.
    static NEXT: AtomicU16 = AtomicU16::new(0);
    const LOW: u16 = 20_000;
    const SPAN: u16 = 12_768;
    if NEXT.load(Ordering::Relaxed) == 0 {
        let base = LOW + u16::try_from(std::process::id() % u32::from(SPAN)).expect("< SPAN");
        let _ = NEXT.compare_exchange(0, base, Ordering::Relaxed, Ordering::Relaxed);
    }
    for _ in 0..SPAN {
        let mut port = NEXT.fetch_add(1, Ordering::Relaxed);
        if !(LOW..LOW + SPAN).contains(&port) {
            port = LOW;
            NEXT.store(LOW + 1, Ordering::Relaxed);
        }
        // Bind-only (batch 61): a listening probe copied into a sibling
        // test's spawning child (posix_spawn keeps the fd table until the
        // exec) answered the readiness `PING` and reset it at the exec.
        let addr = std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, port);
        if inf_server::probe_addr_unowned(addr).is_ok() {
            return port;
        }
    }
    panic!("no free port in {LOW}..{}", LOW + SPAN);
}

/// A new connection to `addr` and its `INFO` of the server and of what it has
/// on disk, or the line that refused it.
fn info_of(addr: &str) -> std::io::Result<(TcpStream, String)> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(hang::HANG))?;
    stream.write_all(&command(&["INFO", "server", "persistence"]))?;
    let (mut reply, mut chunk) = (Vec::new(), [0; 4096]);
    while frame_len(&reply).is_ok_and(|whole| whole.is_none()) {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        reply.extend_from_slice(&chunk[..read]);
    }
    Ok((stream, String::from_utf8_lossy(&reply).into_owned()))
}

/// Takes the pinned server at `addr` as a spawned one starts, whatever the
/// test before left in it, one that panicked or was cut included: the server
/// starts itself again (`DEBUG CRASH-AND-RECOVER`: the same process, on its
/// own command line), so no setting, counter, client, script or ACL user
/// outlives its test and nothing here lists them. Its `dump.rdb`, which
/// `BGSAVE` writes, gives keys and functions back: those are flushed.
///
/// # Errors
/// The server is another version, never starts again within the hang bound, or
/// runs on another setting than a spawned one ([`oracle_settings`]), named.
pub fn take_pinned(addr: &str) -> Result<TcpStream, String> {
    let deadline = hang::Deadline::hang("the pinned oracle's start");
    let mut left = None;
    let mut stream = loop {
        // Refused while it starts, and while the last test's clients still
        // fill the `maxclients` that test left.
        let last = match info_of(addr) {
            Ok((mut stream, info)) if info.contains("\r\nloading:0\r\n") => {
                let field = |name| info.lines().find_map(|line| line.strip_prefix(name));
                let version = field("redis_version:").unwrap_or_default();
                if version != ORACLE_VERSION {
                    return Err(format!(
                        "INF_COMPAT_ORACLE_ADDR={addr} is redis {version:?}; the matrix is \
                         pinned to {ORACLE_VERSION}"
                    ));
                }
                let run = field("run_id:").map(str::to_owned);
                if left.is_some() && left != run {
                    break stream;
                }
                left = run;
                stream.write_all(&command(&["DEBUG", "CRASH-AND-RECOVER"])).ok();
                // It answers a refusal only: its start closes every connection.
                let mut refusal = [0; 256];
                let length = stream.read(&mut refusal).unwrap_or(0);
                if length > 0 {
                    return Err(format!(
                        "the pinned oracle {addr} does not start again: {:?}; run redis-server \
                         by its absolute path with --enable-debug-command yes",
                        String::from_utf8_lossy(&refusal[..length])
                    ));
                }
                "the same run after DEBUG CRASH-AND-RECOVER".to_owned()
            }
            Ok((_, refused)) => refused.lines().next().unwrap_or_default().to_owned(),
            Err(error) => error.to_string(),
        };
        if deadline.passed() {
            return Err(format!("the pinned oracle {addr} never took a client: {last}"));
        }
        // Test orchestration thread, not cell code.
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut ask = |argv: &[&str]| {
        stream.write_all(&command(argv)).expect("oracle write");
        read_frames(&mut stream, &mut Vec::new(), 1)
    };
    for flush in [&["FLUSHALL"][..], &["FUNCTION", "FLUSH"]] {
        assert_eq!(ask(flush), b"+OK\r\n", "{flush:?} on the pinned oracle");
    }
    for (name, wanted) in oracle_settings() {
        let pair = parse_bulk_array(&ask(&["CONFIG", "GET", name])).expect("CONFIG GET's pair");
        let runs = pair.get(1).map(|value| String::from_utf8_lossy(value));
        if runs.as_deref() != Some(wanted.as_str()) {
            return Err(format!(
                "the pinned oracle {addr} runs with {name} {runs:?}, a spawned one with {wanted:?}"
            ));
        }
    }
    Ok(stream)
}

/// `argv` on the wire.
fn command(argv: &[&str]) -> Vec<u8> {
    encode_command(&argv.iter().map(ToString::to_string).collect::<Vec<_>>())
}

/// The connection capacity both engines boot with: `redis-server
/// --maxclients` and `infinityd --maxclients`, and the in-process
/// candidate's boot capacity (ADR-0123 A1), so the corpus's raises within
/// it compare byte for byte and a raise past it is the documented
/// deviation.
pub const BOOT_MAXCLIENTS: u32 = 20_000;

/// The settings every oracle runs on: a spawned one is given them, a pinned
/// one is asked for them.
fn oracle_settings() -> [(&'static str, String); 4] {
    [
        ("save", String::new()),
        ("appendonly", "no".to_owned()),
        ("maxclients", BOOT_MAXCLIENTS.to_string()),
        ("enable-debug-command", "yes".to_owned()),
    ]
}

/// The `redis-server` on PATH by its absolute path, without which it cannot
/// start itself again; the bare name when there is none, for the spawn to say.
fn redis_on_path() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter_map(|dir| std::path::absolute(dir.join("redis-server")).ok())
        .find(|file| file.is_file())
        .unwrap_or_else(|| PathBuf::from("redis-server"))
}

fn spawn_redis() -> (ProcessGuard, TcpStream) {
    let port = reserve_port();
    // A scratch working directory per oracle (found 2026-09-01 while
    // building the node lane): the matrix's `BGSAVE` case makes the
    // oracle write `dump.rdb` into its cwd — the package directory —
    // and the *next* spawned oracle loads it at boot, so one leftover
    // key (`oomk`) shifted every later DBSIZE by one. An oracle must
    // not be able to leave state for its successor.
    let dir = std::env::temp_dir().join(format!("inf-compat-oracle-{port}"));
    std::fs::create_dir_all(&dir).expect("create Redis oracle scratch directory");
    let child = Command::new(redis_on_path())
        .args(["--port", &port.to_string(), "--bind", "127.0.0.1"])
        .args(oracle_settings().into_iter().flat_map(|(name, value)| [format!("--{name}"), value]))
        .current_dir(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|error| {
            let _ = std::fs::remove_dir_all(&dir);
            panic!(
                "cannot start redis-server: {error}; compat requires Redis {ORACLE_VERSION} \
                 on PATH or INF_COMPAT_ORACLE_ADDR pointing to that version"
            );
        });
    let mut guard = ProcessGuard { process: Spawned::Oracle(child), scratch: Some(dir), log: None };
    let deadline = hang::Deadline::hang("a connection");
    let stream = loop {
        if let Some(status) = guard.process.try_wait().expect("poll Redis oracle") {
            panic!("redis-server exited before readiness: {status}");
        }
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) if !deadline.passed() => {
                // Test orchestration thread waiting on a child process —
                // not cell code (the deny-list protects the data plane).
                #[allow(clippy::disallowed_methods)]
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("redis-server never came up on {port}: {e}"),
        }
    };
    stream.set_read_timeout(Some(hang::HANG)).expect("timeout");
    (guard, stream)
}

/// The Redis the matrix is pinned to (`diff.rs`, matrixgen): every
/// oracle-measured row was recorded against this version, so any other
/// oracle measures the oracle, not the node (batch 69: 8.6.2 on the
/// macOS box produced 11 mismatches that were all Redis's own changes).
pub const ORACLE_VERSION: &str = "8.0.5";

/// Serializes every test in a process on the one pinned
/// `INF_COMPAT_ORACLE_ADDR` server. Tests in a binary run in parallel,
/// and the scripts write, flush and count one shared keyspace: unlocked,
/// one test's `FLUSHALL` lands mid-way through another's matrix. Under
/// nextest each test is a process of its own, which this lock cannot reach:
/// the `compat-oracle` group of one thread keeps the package's tests apart.
/// It holds why the server could not be taken, once it could not.
// nextest-group: compat-oracle
static SHARED_ORACLE: Mutex<Option<String>> = Mutex::new(None);

/// Keeps an oracle to its test: a spawned server dies with the guard; the
/// pinned server stays locked to this test until the guard drops.
pub struct OracleGuard {
    process: Option<ProcessGuard>,
    _shared: Option<MutexGuard<'static, Option<String>>>,
}

impl OracleGuard {
    /// The spawned oracle's pid; `None` for a pinned server, whose process
    /// is not this test's to signal (CI runs it in a container).
    pub fn pid(&self) -> Option<u32> {
        self.process.as_ref().map(ProcessGuard::pid)
    }
}

/// The redis oracle: `INF_COMPAT_ORACLE_ADDR` when pinned (CI), else a
/// throwaway spawn from PATH. Every caller requires a valid oracle;
/// missing or wrong-version Redis must never produce a passing test.
/// Either way the caller owns a server that has just started, until the guard
/// drops, so a test puts back nothing it set.
///
/// # Panics
/// Redis is unavailable, its version differs, or the address is invalid.
pub fn oracle() -> (OracleGuard, TcpStream) {
    match std::env::var("INF_COMPAT_ORACLE_ADDR") {
        Ok(addr) => {
            // Poisoned by a test that panicked holding it: the server is
            // taken fresh all the same.
            let mut shared = SHARED_ORACLE.lock().unwrap_or_else(PoisonError::into_inner);
            // Asked once: every test after the first would wait its bound out.
            let taken = shared.take().map_or_else(|| take_pinned(&addr), Err);
            let stream = taken.unwrap_or_else(|refused| {
                *shared = Some(refused.clone());
                panic!("{refused}")
            });
            (OracleGuard { process: None, _shared: Some(shared) }, stream)
        }
        Err(std::env::VarError::NotPresent) => {
            let (guard, mut stream) = spawn_redis();
            let version = redis_version(&mut stream).unwrap_or_default();
            assert!(
                version == ORACLE_VERSION,
                "redis-server on PATH is {version:?}; compat requires Redis {ORACLE_VERSION}; \
                 point INF_COMPAT_ORACLE_ADDR at that version"
            );
            (OracleGuard { process: Some(guard), _shared: None }, stream)
        }
        Err(error) => panic!("invalid INF_COMPAT_ORACLE_ADDR: {error}"),
    }
}

/// `INFO server:redis_version` over `stream` (`None` when absent).
fn redis_version(stream: &mut TcpStream) -> Option<String> {
    stream.write_all(b"*2\r\n$4\r\nINFO\r\n$6\r\nserver\r\n").ok()?;
    let mut buf = Vec::new();
    let reply = read_frames(stream, &mut buf, 1);
    let text = String::from_utf8_lossy(&reply);
    text.lines().find_map(|l| l.strip_prefix("redis_version:")).map(|v| v.trim().to_string())
}

/// The real-node candidate (F-L19-09): spawns `$INFINITYD_BIN` with
/// `cells` cells and a fresh durable root under `scratch_base`, waits
/// for readiness (`PING` → `+PONG`; `-LOADING` retries), and returns a
/// connected stream. `None` when optional and `INFINITYD_BIN` is unset, empty or not Unicode.
/// `INF_COMPAT_REQUIRE_BINARY=1` forbids skipping. A broken binary panics: an
/// asked-for candidate must not silently skip (the F-L19-11 principle).
pub fn infinityd(cells: u16, scratch_base: &Path) -> Option<(ProcessGuard, TcpStream)> {
    let bin = candidate_binary()?;
    match infinityd_at(&bin, cells, None, scratch_base) {
        Ok(ready) => Some(ready),
        Err(refused) => panic!("{refused}"),
    }
}

/// The candidate binary when the lane is on (`None` = skip).
pub fn candidate() -> Option<NodeBinary> {
    candidate_binary()
}

/// Spawns `bin` on a port its start picks, or on the taken port a test
/// names, and waits for readiness. `Err`
/// carries the story when the process exits before answering `PING`
/// (its status and log tail); a process that neither answers nor exits
/// within the hang bound panics with the log tail. A `PONG` is only readiness when
/// `INFO server:process_id` names the spawned child (batch 61): a foreign
/// node already on the port answers first, before the child reaches its
/// owned-port refusal, and pre-fix the test was silently paired with it.
/// A test for the owned-port refusal spawns with [`spawn_infinityd_at`]
/// and waits for the exit instead.
///
/// # Errors
/// The process exited before readiness (the message names the exit
/// status and quotes the log tail), or another process answered on the
/// port (the message names its pid and command line).
pub fn infinityd_at(
    bin: &NodeBinary,
    cells: u16,
    taken: Option<u16>,
    scratch_base: &Path,
) -> Result<(ProcessGuard, TcpStream), String> {
    let mut guard = spawn_infinityd_at(bin, cells, taken, scratch_base);
    let port = guard.node_port();
    let dir = guard.scratch.clone().expect("spawned node has a scratch dir");
    let deadline = hang::Deadline::hang("the node's boot");
    let stream = loop {
        if let Ok(Some(status)) = guard.process.try_wait() {
            let log = std::fs::read_to_string(dir.join("infinityd.log")).unwrap_or_default();
            return Err(format!(
                "infinityd exited before answering PING on {port}: {status}; log tail:\n{log}"
            ));
        }
        if deadline.passed() {
            let log = std::fs::read_to_string(dir.join("infinityd.log")).unwrap_or_default();
            panic!("infinityd never answered PING on {port}; log tail:\n{log}");
        }
        if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) {
            s.set_read_timeout(Some(hang::HANG)).expect("timeout");
            if s.write_all(b"*1\r\n$4\r\nPING\r\n").is_ok() {
                let mut buf = Vec::new();
                // A reset or EOF here is a foreign socket on the port or a
                // dying node — name what the node was doing (batch 61).
                let mut probe = [0u8; 64];
                let first = s.read(&mut probe).and_then(|n| {
                    if n == 0 { Err(std::io::Error::other("EOF before any reply")) } else { Ok(n) }
                });
                match first {
                    Ok(n) => buf.extend_from_slice(&probe[..n]),
                    Err(e) => {
                        // Test orchestration thread — not cell code.
                        #[allow(clippy::disallowed_methods)]
                        std::thread::sleep(Duration::from_millis(300));
                        let exit = guard.process.try_wait().ok().flatten();
                        let log =
                            std::fs::read_to_string(dir.join("infinityd.log")).unwrap_or_default();
                        return Err(format!(
                            "readiness read on port {port} failed: {e} (spawned infinityd pid {} \
                             300 ms later: {exit:?}); its log:\n{log}",
                            guard.process.id()
                        ));
                    }
                }
                let reply = read_frames(&mut s, &mut buf, 1);
                if reply == b"+PONG\r\n" {
                    let child = guard.process.id();
                    match info_process_id(&mut s, &mut buf) {
                        Some(pid) if pid == child => break s,
                        Some(pid) => {
                            return Err(format!(
                                "port {port} is answered by pid {pid} ({}), not the spawned \
                                 infinityd (pid {child}) — a foreign node owns the port",
                                cmdline_of(pid)
                            ));
                        }
                        None => {
                            return Err(format!("port {port}: INFO server names no process_id"));
                        }
                    }
                }
                // `-LOADING …` while recovery replays: retry below.
            }
        }
        // Test orchestration thread — not cell code.
        #[allow(clippy::disallowed_methods)]
        std::thread::sleep(Duration::from_millis(50));
    };
    Ok((guard, stream))
}

/// `INFO server:process_id` over `stream` (`None` when absent).
fn info_process_id(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<u32> {
    stream.write_all(b"*2\r\n$4\r\nINFO\r\n$6\r\nserver\r\n").ok()?;
    let reply = read_frames(stream, buf, 1);
    let text = String::from_utf8_lossy(&reply);
    text.lines().find_map(|l| l.strip_prefix("process_id:")).and_then(|v| v.trim().parse().ok())
}

/// A pid's command line for the refusal message (Linux; empty elsewhere).
fn cmdline_of(pid: u32) -> String {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .split('\0')
                .filter(|a| !a.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

/// Starts `bin` with a fresh scratch dir and its stderr in `infinityd.log`
/// there, no readiness wait: on a port the start picks once it holds the
/// node lock, or on `taken`, one another process listens on, for a test of
/// what the node or this harness then does. The start takes the box's
/// node lock shared, which the node holds until it exits (ADR-0203 D1); a
/// start the lock refuses past its deadline panics, naming the lock.
pub fn spawn_infinityd_at(
    bin: &NodeBinary,
    cells: u16,
    taken: Option<u16>,
    scratch_base: &Path,
) -> ProcessGuard {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = scratch_base.join(format!(
        "inf-compat-node-{}-{}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create node scratch dir");
    let log_path = dir.join("infinityd.log");
    let log = std::fs::File::create(&log_path).expect("create node log");
    let command = bin.command();
    let command = match taken {
        None => command.on_free_port(),
        Some(port) => command.on_taken_port(port),
    };
    let node = command
        .args([
            "--cells",
            &cells.to_string(),
            "--data-dir",
            dir.to_str().expect("utf-8 scratch path"),
            "--device-probe",
            "off",
            "--maxclients",
            &BOOT_MAXCLIENTS.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .unwrap_or_else(|error| panic!("INFINITYD_BIN's node: {error}"));
    ProcessGuard { process: Spawned::Node(node), scratch: Some(dir), log: Some(log_path) }
}

/// The binary `INFINITYD_BIN` names when the lane is on. An unset, empty or
/// non-Unicode value skips the lane, or is red under
/// `INF_COMPAT_REQUIRE_BINARY=1`, which `just compat` and CI set.
fn candidate_binary() -> Option<NodeBinary> {
    let required = match std::env::var("INF_COMPAT_REQUIRE_BINARY") {
        Err(std::env::VarError::NotPresent) => false,
        Ok(value) if value == "1" => true,
        _ => panic!("INF_COMPAT_REQUIRE_BINARY must be unset or 1"),
    };
    let binary = NodeBinary::from_infinityd_bin();
    if required {
        assert!(
            binary.is_some(),
            "INF_COMPAT_REQUIRE_BINARY=1 requires INFINITYD_BIN, a non-empty Unicode path"
        );
    }
    binary
}

/// Reads exactly `n` complete RESP frames from `stream`, buffering
/// across reads in `buf`, and returns their concatenated bytes.
pub fn read_frames(stream: &mut TcpStream, buf: &mut Vec<u8>, n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for _ in 0..n {
        loop {
            if let Some(len) = frame_len(buf).expect("server sent invalid RESP") {
                out.extend_from_slice(&buf[..len]);
                buf.drain(..len);
                break;
            }
            let mut chunk = [0u8; 4096];
            let read = match stream.read(&mut chunk) {
                // A signal or a freeze of this process can end a read that
                // has a timeout with nothing read: no answer of the server's.
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                read => read.expect("server read"),
            };
            assert!(read > 0, "server closed the connection mid-script");
            buf.extend_from_slice(&chunk[..read]);
        }
    }
    out
}

/// Parses `*N` of `$len` bulks into the element list.
pub fn parse_bulk_array(reply: &[u8]) -> Option<Vec<Vec<u8>>> {
    if reply.first() != Some(&b'*') {
        return None;
    }
    let header_end = reply.windows(2).position(|w| w == b"\r\n")? + 2;
    let count: usize = std::str::from_utf8(reply.get(1..header_end - 2)?).ok()?.parse().ok()?;
    let mut at = header_end;
    let mut items = Vec::with_capacity(count.min(1 << 16));
    for _ in 0..count {
        let rest = reply.get(at..)?;
        if rest.first() != Some(&b'$') {
            return None;
        }
        let len_end = rest.windows(2).position(|w| w == b"\r\n")? + 2;
        let len: usize = std::str::from_utf8(rest.get(1..len_end - 2)?).ok()?.parse().ok()?;
        items.push(rest.get(len_end..len_end + len)?.to_vec());
        at += len_end + len + 2;
    }
    (at == reply.len()).then_some(items)
}

/// Parses a `SCAN` reply — `*2` of (cursor bulk, key array).
pub fn parse_scan(reply: &[u8]) -> Option<(Vec<u8>, Vec<Vec<u8>>)> {
    let rest = reply.strip_prefix(b"*2\r\n")?;
    if rest.first() != Some(&b'$') {
        return None;
    }
    let len_end = rest.windows(2).position(|w| w == b"\r\n")? + 2;
    let len: usize = std::str::from_utf8(rest.get(1..len_end - 2)?).ok()?.parse().ok()?;
    let cursor = rest.get(len_end..len_end + len)?.to_vec();
    let keys = parse_bulk_array(rest.get(len_end + len + 2..)?)?;
    Some((cursor, keys))
}

/// A bulk reply's payload (`$len\r\n…\r\n`); `None` for nil or any other shape.
pub fn parse_bulk(reply: &[u8]) -> Option<Vec<u8>> {
    parse_bulk_array(&[b"*1\r\n", reply].concat())?.into_iter().next()
}

/// Follows one engine's cursor from `first` (the case's argv, cursor at
/// position 1) until it answers `0`, unioning every page. `page` runs one
/// page's argv on that engine and returns the raw reply.
pub fn scan_walk(
    first: &[String],
    mut page: impl FnMut(&[String]) -> Vec<u8>,
) -> Result<BTreeSet<Vec<u8>>, String> {
    let mut argv = first.to_vec();
    let mut keys = BTreeSet::new();
    for _ in 0..10_000 {
        let reply = page(&argv);
        let (next, items) = parse_scan(&reply)
            .ok_or_else(|| format!("malformed SCAN page: {:?}", String::from_utf8_lossy(&reply)))?;
        keys.extend(items);
        if next == b"0" {
            return Ok(keys);
        }
        argv[1] = String::from_utf8(next).map_err(|_| "non-ASCII cursor".to_string())?;
    }
    Err("SCAN never terminated (10 000 pages)".into())
}

fn show_set(set: &BTreeSet<Vec<u8>>) -> String {
    let items: Vec<String> = set.iter().map(|k| String::from_utf8_lossy(k).into_owned()).collect();
    format!("{{{}}}", items.join(", "))
}

/// Parses `:N\r\n`.
pub fn parse_int_reply(reply: &[u8]) -> Option<i64> {
    let text = reply.strip_prefix(b":")?.strip_suffix(b"\r\n")?;
    std::str::from_utf8(text).ok()?.parse().ok()
}

/// How many complete RESP frames exactly cover `buf` (`None` when the
/// bytes are not whole frames).
pub fn count_frames(buf: &[u8]) -> Option<usize> {
    let mut at = 0;
    let mut frames = 0;
    while at < buf.len() {
        match frame_len(&buf[at..]).ok()? {
            Some(n) => {
                at += n;
                frames += 1;
            }
            None => return None,
        }
    }
    Some(frames)
}

/// One expected candidate-topology divergence (the node lanes): consulted
/// only when the default compare FAILS, so a case that matches the oracle
/// (e.g. the mid-script `FLUSHALL` before any durable namespace exists)
/// is never excused by an override on the same argv. The expectation pins
/// exact bytes or an exact shape — drift in a deviation is itself a
/// finding.
pub struct CaseOverride {
    pub argv: &'static [&'static str],
    pub expect: Expect,
    pub why: &'static str,
}

pub enum Expect {
    /// The candidate must answer exactly these bytes (a declared typed
    /// refusal, e.g. ADR-0015's M2 cut lines).
    CandidateExact(&'static [u8]),
    /// The candidate's frames are a permutation of the oracle's frames
    /// (frame *content* byte-exact, order divergent — a filed ordering
    /// finding, never a silent pass).
    FramePermutation,
}

fn split_frames(buf: &[u8]) -> Option<Vec<&[u8]>> {
    let mut at = 0;
    let mut frames = Vec::new();
    while at < buf.len() {
        let n = frame_len(&buf[at..]).ok()??;
        frames.push(&buf[at..at + n]);
        at += n;
    }
    Some(frames)
}

/// Whether a failing case is an expected, pinned divergence.
fn overridden(
    overrides: &[CaseOverride],
    case: &Case,
    oracle_reply: &[u8],
    candidate_reply: &[u8],
) -> Option<&'static str> {
    let o = overrides.iter().find(|o| o.argv == case.argv)?;
    let holds = match o.expect {
        Expect::CandidateExact(bytes) => candidate_reply == bytes,
        Expect::FramePermutation => {
            let (Some(mut a), Some(mut b)) =
                (split_frames(oracle_reply), split_frames(candidate_reply))
            else {
                return None;
            };
            a.sort_unstable();
            b.sort_unstable();
            a == b
        }
    };
    holds.then_some(o.why)
}

/// Outcome of one scripted-matrix run against one candidate.
pub struct MatrixReport {
    pub compared: usize,
    pub skipped: usize,
    pub failures: Vec<String>,
    /// Cases rescued by a [`CaseOverride`] — printed, never silent.
    pub deviations: Vec<String>,
}

/// Runs the scripted `matrix` against the oracle stream and one
/// candidate, diffing per the case's `Check` mode. `exec` executes one
/// encoded command on the candidate and returns its raw reply bytes;
/// its second argument is the frame count this case produces (1 except
/// `Check::Frames(n)`) — the TCP candidate must read exactly that many,
/// the in-process candidate may ignore it (its executor returns every
/// frame the command emitted).
pub fn run_matrix(
    matrix: &[Case],
    oracle: &mut TcpStream,
    overrides: &[CaseOverride],
    mut exec: impl FnMut(&[u8], usize) -> Vec<u8>,
) -> MatrixReport {
    let mut oracle_buf = Vec::new();
    let mut failures = Vec::new();
    let mut deviations = Vec::new();
    let mut skipped = 0;

    for (i, case) in matrix.iter().enumerate() {
        let argv: Vec<String> = case.argv.iter().map(|s| (*s).to_string()).collect();
        let wire = encode_command(&argv);
        let frames = match case.check {
            Check::Frames(n) => n,
            _ => 1,
        };

        oracle.write_all(&wire).expect("oracle write");
        let oracle_reply = read_frames(oracle, &mut oracle_buf, frames);
        let candidate_reply = exec(&wire, frames);

        match case.check {
            Check::ByteExact => {
                // One command, one reply — asserted structurally, not just
                // by the byte compare below: a candidate reply that splits
                // into two frames desynchronises the connection even when
                // its first frame matches (review 2026-08-30, C6).
                if count_frames(&candidate_reply) != Some(1) {
                    failures.push(format!(
                        "case {i} {:?}: candidate answered {:?} frames, not 1:\n  {:?}",
                        case.argv,
                        count_frames(&candidate_reply),
                        String::from_utf8_lossy(&candidate_reply),
                    ));
                }
                if oracle_reply != candidate_reply {
                    if let Some(why) = overridden(overrides, case, &oracle_reply, &candidate_reply)
                    {
                        deviations.push(format!("case {i} {:?}: {why}", case.argv));
                    } else {
                        failures.push(format!(
                            "case {i} {:?}:\n  oracle    {:?}\n  candidate {:?}",
                            case.argv,
                            String::from_utf8_lossy(&oracle_reply),
                            String::from_utf8_lossy(&candidate_reply),
                        ));
                    }
                }
            }
            Check::Frames(n) => {
                // One command, N frames (pub/sub confirmations/deliveries):
                // the concatenation is compared byte-exact.
                let candidate_frames = count_frames(&candidate_reply);
                if oracle_reply != candidate_reply || candidate_frames != Some(n) {
                    if candidate_frames == Some(n)
                        && let Some(why) =
                            overridden(overrides, case, &oracle_reply, &candidate_reply)
                    {
                        deviations.push(format!("case {i} {:?}: {why}", case.argv));
                    } else {
                        failures.push(format!(
                            "case {i} {:?} ({n} frames, candidate has {candidate_frames:?}):\n  \
                                 oracle    {:?}\n  candidate {:?}",
                            case.argv,
                            String::from_utf8_lossy(&oracle_reply),
                            String::from_utf8_lossy(&candidate_reply),
                        ));
                    }
                }
            }
            Check::IntWithin(tolerance) => {
                let (Some(a), Some(b)) =
                    (parse_int_reply(&oracle_reply), parse_int_reply(&candidate_reply))
                else {
                    failures.push(format!(
                        "case {i} {:?}: non-integer replies (oracle {:?}, candidate {:?})",
                        case.argv,
                        String::from_utf8_lossy(&oracle_reply),
                        String::from_utf8_lossy(&candidate_reply),
                    ));
                    continue;
                };
                if (a - b).abs() > tolerance {
                    failures
                        .push(format!("case {i} {:?}: {a} vs {b} exceeds ±{tolerance}", case.argv));
                }
            }
            Check::SetEqual => {
                match (parse_bulk_array(&oracle_reply), parse_bulk_array(&candidate_reply)) {
                    (Some(a), Some(b)) => {
                        let (a, b): (BTreeSet<Vec<u8>>, BTreeSet<Vec<u8>>) =
                            (a.into_iter().collect(), b.into_iter().collect());
                        if a != b {
                            failures.push(format!(
                                "case {i} {:?}: array sets differ:\n  oracle    {}\n  candidate {}",
                                case.argv,
                                show_set(&a),
                                show_set(&b)
                            ));
                        }
                    }
                    _ => failures.push(format!(
                        "case {i} {:?}: not two bulk arrays (oracle {:?}, candidate {:?})",
                        case.argv,
                        String::from_utf8_lossy(&oracle_reply),
                        String::from_utf8_lossy(&candidate_reply),
                    )),
                }
            }
            Check::ScanWalk => {
                // Page one was read above on both engines; each walk
                // restarts from the case's cursor and follows its own
                // (both engines are quiescent, so a walk is repeatable).
                let oracle_walk = scan_walk(&argv, |page| {
                    oracle.write_all(&encode_command(page)).expect("oracle write");
                    read_frames(oracle, &mut oracle_buf, 1)
                });
                let candidate_walk = scan_walk(&argv, |page| exec(&encode_command(page), 1));
                match (oracle_walk, candidate_walk) {
                    (Ok(a), Ok(b)) if a == b => {}
                    (Ok(a), Ok(b)) => failures.push(format!(
                        "case {i} {:?}: SCAN walks enumerate different sets:\n  oracle    {}\n  \
                         candidate {}",
                        case.argv,
                        show_set(&a),
                        show_set(&b)
                    )),
                    (a, b) => failures.push(format!(
                        "case {i} {:?}: SCAN walk failed (oracle {:?}, candidate {:?})",
                        case.argv,
                        a.err(),
                        b.err()
                    )),
                }
            }
            Check::MemberOfKeys => {
                let nil = |r: &[u8]| r == b"$-1\r\n" || r == b"_\r\n";
                match (parse_bulk(&oracle_reply), parse_bulk(&candidate_reply)) {
                    (None, None) if nil(&oracle_reply) && nil(&candidate_reply) => {}
                    (Some(_), Some(key)) => {
                        let keys_all = encode_command(&["KEYS".to_string(), "*".to_string()]);
                        oracle.write_all(&keys_all).expect("oracle write");
                        let keys = read_frames(oracle, &mut oracle_buf, 1);
                        let live = parse_bulk_array(&keys).unwrap_or_default();
                        if !live.contains(&key) {
                            failures.push(format!(
                                "case {i} {:?}: candidate drew {:?}, not a live key of the oracle \
                                 ({} keys)",
                                case.argv,
                                String::from_utf8_lossy(&key),
                                live.len()
                            ));
                        }
                    }
                    _ => failures.push(format!(
                        "case {i} {:?}: one engine drew a key and the other did not (oracle {:?}, \
                         candidate {:?})",
                        case.argv,
                        String::from_utf8_lossy(&oracle_reply),
                        String::from_utf8_lossy(&candidate_reply),
                    )),
                }
            }
            Check::SkipDiff(why) => {
                skipped += 1;
                // The candidate reply must still be complete RESP frames.
                assert!(
                    count_frames(&candidate_reply).is_some_and(|n| n >= 1),
                    "case {i} {:?} ({why}): candidate reply is not complete frames",
                    case.argv
                );
            }
        }
    }

    MatrixReport { compared: matrix.len() - skipped, skipped, failures, deviations }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Batch 59: the allocator never hands one port to two callers of the
    /// same process, however briefly the first holds it. The old probe
    /// (`bind(0)`, then drop) released the port before the node bound it,
    /// and the kernel's random ephemeral pick repeats within a few
    /// thousand draws (birthday bound) — in the full lane two spawning
    /// tests took one port, and the second node *joined* the first's
    /// reuseport group (batch 57's "eight PONGs", batch 58's reset).
    /// Batch 61 — the compat flake's mechanism: `posix_spawn` copies the
    /// parent's fd table until the child execs, so a *listening* probe
    /// socket alive in one thread at the instant another thread spawns a
    /// node lives on in that child for the exec's duration (milliseconds
    /// for a debug `infinityd` under load) — accepting the readiness
    /// `PING` on the just-reserved port and resetting it at exec. The
    /// probe must never listen: a bound, non-listening socket refuses.
    #[test]
    fn a_reserved_port_is_never_answered_by_a_ghost_listener() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let spawners: Vec<_> = (0..3)
            .map(|_| {
                let stop = std::sync::Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        if let Ok(mut c) = Command::new("/bin/true").spawn() {
                            let _ = c.wait();
                        }
                    }
                })
            })
            .collect();
        let mut ghosts = Vec::new();
        for _ in 0..4000 {
            let port = reserve_port();
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(_) => ghosts.push(port),
                Err(e) => {
                    assert_eq!(e.kind(), std::io::ErrorKind::ConnectionRefused, "{port}: {e}")
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
        for t in spawners {
            t.join().expect("spawner");
        }
        assert!(ghosts.is_empty(), "a spawned child answered on reserved ports {ghosts:?}");
    }

    #[test]
    fn reserved_ports_never_repeat_within_a_process() {
        let mut seen = std::collections::HashSet::new();
        for i in 0..2000 {
            let port = reserve_port();
            assert!(seen.insert(port), "port {port} handed out twice (draw {i})");
            // Batch 61: below the kernel's ephemeral floor, so no
            // `bind(0)` process can ever be on a harness port.
            assert!((20_000..32_768).contains(&port), "port {port} inside the ephemeral range");
        }
    }
}
