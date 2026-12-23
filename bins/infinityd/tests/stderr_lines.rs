//! A line that cannot be written costs the node that line: whatever standard
//! error is, the node boots, serves, stops with its status and fails with its
//! status. Each test runs over four standard errors: a pipe that is read (the
//! control), a pipe whose reader is gone, `/dev/full`, and a full pipe that
//! nobody reads.
//!
//! Three of the four carry no line, so no test learns the node's port from
//! one. `--port 0` gives each cell a port of its own that no other process can
//! hold, and the test reads the two from the sockets the child listens on
//! (`/proc/<pid>/net/tcp`). Every verdict is read from outside the process: its
//! exit status, its answers, the next boot's replay count, and
//! `/proc/<pid>/task/*/syscall`, which names the thread in `write(2, …)`. A
//! pipe stays full or closed however long the box takes, so each verdict is an
//! order and no time.
#![cfg(target_os = "linux")]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // harness process, not cell code

#[path = "support/full_pipe.rs"]
mod full_pipe;
#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;
#[path = "support/resp_client.rs"]
mod resp_client;

use std::io::{PipeReader, Read as _, Write as _};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use node::{Node, NodeBinary};
use resp_client::{Client, resp};

/// The writer of standard error, by its thread's name.
const WRITER: &str = "inf-lines";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StandardError {
    /// The control: a pipe the harness reads from the start.
    PipeRead,
    /// A pipe whose read end is dropped: `EPIPE`.
    PipeClosed,
    /// `/dev/full`: `ENOSPC` from the first line.
    DevFull,
    /// A pipe filled to `EAGAIN` that nobody reads: a write of it waits.
    PipeFull,
}

const EACH: [StandardError; 4] = [
    StandardError::PipeRead,
    StandardError::PipeClosed,
    StandardError::DevFull,
    StandardError::PipeFull,
];

/// The cells of every node here: a line one of them waits on is seen by the
/// other's `DBSIZE`, which asks both.
const CELLS: usize = 2;

/// A node and what holds its standard error.
struct Server {
    node: Node,
    /// A port a cell, once it serves.
    ports: Vec<u16>,
    kind: StandardError,
    /// The read end the harness holds and never reads. A boot's lines are far
    /// under the pipe's capacity, so an unbroken one takes them all.
    pipe: Option<PipeReader>,
}

impl Server {
    /// A node that serves; its standard error is broken once it does.
    fn boot(dir: &Path, kind: StandardError) -> Server {
        let mut server = Server::spawn(dir, kind, false);
        server.serves();
        server.pipe = broken(kind, server.pipe.take());
        server
    }

    /// Two cells over `dir`. `broken_first` breaks the pipe before the node
    /// has it, so that its first line meets it.
    fn spawn(dir: &Path, kind: StandardError, broken_first: bool) -> Server {
        std::fs::create_dir_all(dir).expect("data dir");
        let (stderr, mut pipe) = match kind {
            StandardError::PipeRead => (Stdio::piped(), None),
            StandardError::DevFull => {
                let full = std::fs::OpenOptions::new().write(true).open("/dev/full");
                (Stdio::from(full.expect("/dev/full")), None)
            }
            StandardError::PipeClosed | StandardError::PipeFull => {
                let (reads, writes) = std::io::pipe().expect("a pipe");
                (Stdio::from(writes), Some(reads))
            }
        };
        if broken_first {
            pipe = broken(kind, pipe);
        }
        let node = NodeBinary::built()
            .command()
            .args(["--port", "0", "--cells", &CELLS.to_string(), "--buffers", "64"])
            .args(["--device-probe", "off", "--data-dir"])
            .arg(dir)
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .expect("spawn infinityd");
        Server { node, ports: Vec::new(), kind, pipe }
    }

    /// Waits until this node answers: each cell listens, and `DBSIZE`, which
    /// asks every cell, is not refused as loading.
    fn serves(&mut self) {
        let deadline = hang::Deadline::hang("the node's boot");
        while self.ports.len() < CELLS {
            if let Some(status) = self.node.try_wait().expect("try_wait") {
                panic!("the node ended at its boot: {status}: {}", self.said());
            }
            self.ports = listening(self.node.id());
            deadline.check(|| "a cell of the node never listened".to_owned());
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut client = self.connect();
        assert_eq!(client.call(&[b"PING"]), b"+PONG\r\n");
        let dbsize = client.call(&[b"DBSIZE"]);
        assert!(dbsize.starts_with(b":"), "DBSIZE: {}", String::from_utf8_lossy(&dbsize));
    }

    /// A connection to one of the cells, the same one each time.
    fn connect(&self) -> Client {
        Client::connect(self.ports[0])
    }

    /// `name` in each cell's own `INFO`.
    fn info(&self, name: &str) -> Vec<u64> {
        self.ports.iter().map(|&port| info(port, name)).collect()
    }

    /// What the ended node said on a pipe, for a red's text.
    fn said(&mut self) -> String {
        let mut said = self.node.end_with_stderr().unwrap_or_default();
        if let Some(mut pipe) = self.pipe.take() {
            let _ = pipe.read_to_string(&mut said);
        }
        said.trim_start_matches('#').to_owned()
    }

    /// The node's exit, whoever asked for it.
    fn exit(&mut self, waited: &'static str) -> ExitStatus {
        let deadline = hang::Deadline::hang(waited);
        loop {
            if let Some(status) = self.node.try_wait().expect("try_wait") {
                return status;
            }
            deadline.check(|| format!("still running, {:?}", self.threads_in_write()));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The threads in `write` on descriptor 2 now, by name.
    fn threads_in_write(&self) -> Vec<String> {
        let tasks = std::fs::read_dir(format!("/proc/{}/task", self.node.id()));
        let Ok(tasks) = tasks else { return Vec::new() };
        let writes_line = |call: String| {
            let mut fields = call.split_whitespace();
            fields.next().and_then(|number| number.parse().ok()) == Some(libc::SYS_write)
                && fields.next() == Some("0x2")
        };
        tasks
            .flatten()
            .filter(|task| {
                std::fs::read_to_string(task.path().join("syscall")).is_ok_and(writes_line)
            })
            .filter_map(|task| std::fs::read_to_string(task.path().join("comm")).ok())
            .map(|name| name.trim().to_owned())
            .collect()
    }
}

/// The ports the process `pid` listens on.
fn listening(pid: u32) -> Vec<u16> {
    let descriptors = std::fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten();
    let links = descriptors.filter_map(|descriptor| std::fs::read_link(descriptor.path()).ok());
    let sockets: Vec<String> = links
        .filter_map(|link| {
            Some(link.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?.to_owned())
        })
        .collect();
    let table = std::fs::read_to_string(format!("/proc/{pid}/net/tcp")).unwrap_or_default();
    let port = |row: &str| {
        // sl, local_address, rem_address, st, …, uid, timeout, inode; 0A is LISTEN.
        let fields: Vec<&str> = row.split_whitespace().collect();
        let listens = fields.get(3) == Some(&"0A");
        let ours = sockets.iter().any(|socket| fields.get(9) == Some(&socket.as_str()));
        let (_, port) = fields.get(1)?.split_once(':')?;
        (listens && ours).then(|| u16::from_str_radix(port, 16).ok()).flatten()
    };
    table.lines().filter_map(port).collect()
}

/// `name` in the `INFO` of the cell that listens on `port`.
fn info(port: u16, name: &str) -> u64 {
    let mut client = Client::connect(port);
    // One command a section: every section the tests read, in one text.
    let sections: [&[u8]; 2] = [b"stats", b"persistence"];
    let text = sections
        .map(|section| String::from_utf8_lossy(&client.call(&[b"INFO", section])).into_owned())
        .concat();
    let field = text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
    let value = field.and_then(|value| value.trim().parse().ok());
    value.unwrap_or_else(|| panic!("INFO names no {name}: {text}"))
}

/// `pipe` broken as `kind` says: what of it the harness still holds.
fn broken(kind: StandardError, pipe: Option<PipeReader>) -> Option<PipeReader> {
    match (kind, pipe) {
        (StandardError::PipeFull, Some(pipe)) => {
            full_pipe::fill(&pipe);
            Some(pipe)
        }
        (StandardError::PipeClosed, pipe) => {
            drop(pipe);
            None
        }
        (_, pipe) => pipe,
    }
}

/// `test` over the four standard errors, side by side, a node and a data
/// directory each. One red names every standard error that is red and its text.
/// A green run's directory goes once its nodes are reaped, a red one's stays.
fn over_each(red: &str, tag: &str, test: fn(StandardError, &Path)) {
    let reds: Vec<String> = std::thread::scope(|scope| {
        let runs = EACH.map(|kind| {
            let dir = data_root(tag, kind);
            let run = move || {
                test(kind, &dir);
                std::fs::remove_dir_all(&dir).expect("a green run's data directory");
            };
            (kind, scope.spawn(run))
        });
        runs.into_iter()
            .filter_map(|(kind, run)| {
                let panicked = run.join().err()?;
                let text = panicked.downcast_ref::<String>().map_or("not a text", String::as_str);
                Some(format!("{kind:?}: {text}"))
            })
            .collect()
    });
    assert!(reds.is_empty(), "{red} {}", reds.join("; "));
}

fn data_root(tag: &str, kind: StandardError) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let run = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-stderr-lines")
        .join(format!("{tag}-{kind:?}-{}-{run}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    root
}

/// The boot says some fifteen lines before it listens: none of them ends the
/// node or holds it.
#[test]
fn a_node_boots_whatever_its_standard_error() {
    over_each("BROKEN_STDERR_BOOT:", "boot", |kind, dir| {
        let mut server = Server::spawn(dir, kind, true);
        server.serves();
    });
}

/// `SIGTERM` drains the node, exit 0: every acknowledged write is in the stop
/// checkpoint, so the next boot replays no record. The full pipe holds the
/// last line's write, which `main` gives up after 3 s with its status kept.
#[test]
fn a_stop_drains_whatever_its_standard_error() {
    const KEYS: usize = 200;
    over_each("BROKEN_STDERR_STOP:", "stop", |kind, dir| {
        let mut server = Server::boot(dir, kind);
        let mut client = server.connect();
        client.ok(&[b"INF.NS", b"CREATE", b"acked", b"MODE", b"durable", b"FSYNC", b"everysec"]);
        client.ok(&[b"INF.NS", b"USE", b"acked"]);
        for key in 0..KEYS {
            client.ok(&[b"SET", format!("k{key}").as_bytes(), b"v"]);
        }
        drop(client);
        let pid = server.node.id().to_string();
        let sent = Command::new("kill").args(["-TERM", &pid]).status().expect("kill(1)");
        assert!(sent.success(), "kill -TERM failed");
        let status = server.exit("the node's exit after SIGTERM");
        assert_eq!(status.code(), Some(0), "the stop ended with {status}");
        drop(server);

        let server = Server::boot(dir, StandardError::PipeRead);
        let mut client = server.connect();
        client.ok(&[b"INF.NS", b"USE", b"acked"]);
        let kept = client.call(&[b"DBSIZE"]);
        assert_eq!(kept, format!(":{KEYS}\r\n").as_bytes(), "acknowledged writes kept");
        let replayed = server.info("recover_replay_records");
        assert_eq!(replayed, [0; CELLS], "records the next boot replayed, a cell");
    });
}

/// A checkpoint that fails says a line an attempt, some 27 a second a cell,
/// and no cell waits on one or ends by one. The count of lines not written
/// tells the operator that the log is dead and the node is not; where the pipe
/// is read it comes back to 0.
#[test]
fn a_failed_checkpoint_line_costs_no_cell() {
    over_each("BROKEN_STDERR_CKPT:", "ckpt", |kind, dir| {
        let server = Server::boot(dir, kind);
        let mut client = server.connect();
        client.ok(&[b"INF.NS", b"CREATE", b"kept", b"MODE", b"durable", b"FSYNC", b"everysec"]);
        // A directory at each of the next staging names: the staging file's
        // creation fails, for root too, as a directory's mode does not.
        for shard in ["shard-0", "shard-1"] {
            let ckpt = dir.join(shard).join("ckpt");
            assert!(ckpt.is_dir(), "no checkpoint directory at {}", ckpt.display());
            for id in 0..512 {
                let _ = std::fs::create_dir(ckpt.join(format!("ckpt-{id:06}.ick.new")));
            }
        }
        let asked = client.call(&[b"BGSAVE"]);
        assert!(asked.starts_with(b"+"), "BGSAVE: {}", String::from_utf8_lossy(&asked));
        let deadline = hang::Deadline::hang("a failed checkpoint on each cell");
        while server.info("ckpts_aborted").contains(&0) {
            deadline.check(|| "VACUOUS: a cell's checkpoint never failed".to_owned());
            std::thread::sleep(Duration::from_millis(20));
        }
        let dbsize = server.connect().call(&[b"DBSIZE"]);
        assert!(dbsize.starts_with(b":"), "DBSIZE: {}", String::from_utf8_lossy(&dbsize));

        // Behind the full pipe the writer alone waits, which also shows that
        // the pipe is full; on the others a write is over at once.
        let deadline = hang::Deadline::hang("the writer in its write");
        loop {
            let writing = server.threads_in_write();
            let others = writing.iter().filter(|name| *name != WRITER).count();
            assert_eq!(others, 0, "threads in write(2) on standard error: {writing:?}");
            if server.kind != StandardError::PipeFull || !writing.is_empty() {
                break;
            }
            deadline.check(|| "VACUOUS: no thread waits on the full pipe".to_owned());
            std::thread::sleep(Duration::from_millis(5));
        }
        let read = kind == StandardError::PipeRead;
        let deadline = hang::Deadline::hang("the count of lines not written");
        loop {
            let unwritten = server.info("stderr_lines_unwritten");
            if unwritten.iter().all(|&count| (count == 0) == read) {
                break;
            }
            deadline.check(|| format!("stderr_lines_unwritten reads {unwritten:?}, a cell"));
            std::thread::sleep(Duration::from_millis(50));
        }
    });
}

/// A checkpoint removes what it does not name. A name the control thread
/// cannot remove, a directory here, costs the node a line that says which.
#[test]
fn a_file_that_cannot_be_removed_is_named() {
    const STALE: &str = "ckpt-000900.ick.new";
    let kind = StandardError::PipeRead;
    let dir = data_root("stale", kind);
    let mut server = Server::boot(&dir, kind);
    let mut client = server.connect();
    client.ok(&[b"INF.NS", b"CREATE", b"kept", b"MODE", b"durable", b"FSYNC", b"everysec"]);
    let stale = dir.join("shard-0/ckpt").join(STALE);
    std::fs::create_dir(&stale).expect("a directory at a stale name");
    client.ok(&[b"INF.CKPT", b"WAIT"]);
    // The cells apply the first one after the slice that asked for the
    // removal, and the control thread answers the second one after it.
    for name in [b"first", b"other"] {
        client.ok(&[b"INF.NS", b"CREATE", name, b"MODE", b"durable", b"FSYNC", b"everysec"]);
    }
    let deadline = hang::Deadline::hang("the lines not written");
    while server.info("stderr_lines_unwritten").iter().any(|&count| count > 0) {
        deadline.check(|| "a line is still unwritten".to_owned());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(stale.is_dir(), "VACUOUS: the stale name was removed");
    let said = server.said();
    let named = said.lines().any(|line| {
        line.starts_with("control: unlink ") && line.contains(&format!("{STALE} failed: "))
    });
    assert!(named, "no line names {STALE}: {said}");
    std::fs::remove_dir_all(&dir).expect("a green run's data directory");
}

/// A refused `META` swap is a fail-stop of the control thread: exit 3 on every
/// standard error, and its line on the one that is read.
#[test]
fn a_refused_swap_ends_the_node_whatever_its_standard_error() {
    over_each("BROKEN_STDERR_SWAP:", "swap", |kind, dir| {
        let mut server = Server::boot(dir, kind);
        // A directory where the swap stages: its creation fails for root too.
        std::fs::create_dir(dir.join("META.new")).expect("META.new");
        let mut asks = TcpStream::connect(("127.0.0.1", server.ports[0])).expect("connect");
        let create = [&b"INF.NS"[..], b"CREATE", b"refused", b"MODE", b"durable"];
        asks.write_all(&resp(&create)).expect("the CREATE");
        let status = server.exit("the node's exit after a refused META swap");
        assert_eq!(status.code(), Some(3), "the fail-stop ended with {status}");
        if let Some(text) = server.node.end_with_stderr() {
            let said = text.contains("FATAL: catalog META swap failed");
            assert!(said, "FAILSTOP_LINE_LOST: the node ended with no fatal line: {text}");
        }
    });
}
