//! One `infinityd` over a directory, booted and ended by a test: what the
//! node tests that restart a node over its data share. Included by `#[path]`
//! beside `hang.rs` and `node.rs`; never copied.
#![allow(dead_code, reason = "a target that includes the helper uses a part of it")]
#![allow(clippy::disallowed_methods, reason = "test-only: a wait's pause between two looks")]

use crate::hang;
use crate::node::{Node, NodeBinary, Ulimit};

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// A fresh directory for one node, under the build's `target`.
pub fn data_root(tag: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let nth = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-server")
        .join(format!("{tag}-{}-{nth}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("data root");
    root
}

/// How a life ends: `SIGKILL`, or `SIGTERM` and its checkpoint.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum End {
    Cut,
    Stop,
}

/// One node of one cell unless its flags say otherwise.
pub struct Server {
    child: Node,
    pub port: u16,
    stderr: PathBuf,
}

impl Server {
    /// The node over `dir`, recovered; or what its end printed.
    pub fn boot(dir: &Path, flags: &[&str]) -> Result<Server, String> {
        Server::boot_under(dir, flags, None)
    }

    /// The same under a limit of the shell's.
    pub fn boot_under(dir: &Path, flags: &[&str], limit: Option<Ulimit>) -> Result<Server, String> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let nth = NEXT.fetch_add(1, Ordering::Relaxed);
        let stderr = dir.join(format!("stderr-{}-{nth}", std::process::id()));
        // One cell and small segments, which a boot reads whole, unless a row
        // says otherwise.
        let defaults = [["--cells", "1"], ["--segment-bytes", "16777216"]];
        let unsaid = defaults.iter().filter(|pair| !flags.contains(&pair[0])).flatten();
        let command = NodeBinary::built().command();
        let command = match limit {
            Some(limit) => command.ulimit(limit),
            None => command,
        };
        let child = command
            .on_free_port()
            .args(unsaid)
            .args(["--device-probe", "off"])
            .args(["--shutdown-timeout-ms", &hang::STOP_DEADLINE_MS.to_string()])
            .args(flags)
            .arg("--data-dir")
            .arg(dir)
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")))
            .spawn()
            .expect("spawn infinityd");
        let mut server = Server { child, port: 0, stderr };
        let deadline = hang::Deadline::hang("the node's boot");
        loop {
            let ended = server.child.try_wait().expect("try_wait");
            let text = server.text();
            if let Some(status) = ended {
                return Err(format!("{status}: {text}"));
            }
            let port = text
                .lines()
                .find_map(|line| line.strip_prefix("infinityd: listening on "))
                .and_then(|port| port.trim().parse().ok());
            if let Some(port) = port
                && text.contains("control: recovery complete")
                && TcpStream::connect(("127.0.0.1", port)).is_ok()
            {
                server.port = port;
                return Ok(server);
            }
            deadline.check(|| format!("infinityd never came up: {text}"));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn text(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    /// Descriptors the node holds now.
    pub fn open_descriptors(&self) -> usize {
        std::fs::read_dir(format!("/proc/{}/fd", self.child.id()))
            .expect("the node's descriptor table")
            .count()
    }

    pub fn end(mut self, end: End) {
        let signal = match end {
            End::Cut => "-KILL",
            End::Stop => "-TERM",
        };
        let sent = Command::new("kill")
            .args([signal, &self.child.id().to_string()])
            .status()
            .expect("kill(1)");
        assert!(sent.success(), "kill {signal} failed");
        let deadline = hang::Deadline::hang("the node's exit");
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                assert!(end == End::Cut || status.success(), "{status}: {}", self.text());
                return;
            }
            deadline.check(|| format!("still running: {}", self.text()));
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
