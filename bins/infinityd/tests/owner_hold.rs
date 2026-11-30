#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and stamps, not cell code"
)]
//! How a node owns its data directory (ADR-0222), at the binary: every ring
//! of a node keeps the directory, a boot that waits serves a stop and refuses
//! a path that names another directory, and a living owner is refused at
//! once. The test holds the directory's lock as a dead life's ring would.
#![cfg(target_os = "linux")]

#[path = "support/node.rs"]
mod node;

use node::{Node, NodeBinary};

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};

const WAITING: &str = "infinityd: waiting for the data directory's last owner";
const HANG_BOUND: Duration = Duration::from_secs(60);

fn scratch(tag: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-owner-hold")
        .join(format!("{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).expect("scratch");
    dir
}

struct Boot {
    node: Node,
    stderr: PathBuf,
}

impl Boot {
    /// A node of `cells` over `data_dir`, its standard error beside it.
    fn of(data_dir: &Path, cells: u16, log: &str) -> Boot {
        let stderr = data_dir.parent().expect("a parent").join(log);
        let node = NodeBinary::built()
            .command()
            .args(["--port", "0", "--device-probe", "off"])
            .args(["--cells", &cells.to_string(), "--data-dir"])
            .arg(data_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::from(File::create(&stderr).expect("stderr file")))
            .spawn()
            .expect("spawn infinityd");
        Boot { node, stderr }
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    fn says(&mut self, wanted: &str) {
        let deadline = Instant::now() + HANG_BOUND;
        while !self.text().contains(wanted) {
            let exited = self.node.try_wait().expect("try_wait");
            assert!(exited.is_none(), "exited {exited:?} before {wanted:?}: {}", self.text());
            assert!(Instant::now() < deadline, "never said {wanted:?}: {}", self.text());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Its exit code, and all it said.
    fn exits(mut self) -> (Option<i32>, String) {
        let deadline = Instant::now() + HANG_BOUND;
        loop {
            if let Some(status) = self.node.try_wait().expect("try_wait") {
                return (status.code(), self.text());
            }
            assert!(Instant::now() < deadline, "never exited: {}", self.text());
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The directory, locked by this test.
fn dead_ring(dir: &Path) -> File {
    let held = File::open(dir).expect("open");
    let deadline = Instant::now() + HANG_BOUND;
    while held.try_lock().is_err() {
        assert!(Instant::now() < deadline, "the last life's rings never left");
        std::thread::sleep(Duration::from_millis(2));
    }
    held
}

/// Every name under `dir`, with its length and time.
fn image(dir: &Path) -> Vec<(PathBuf, u64, SystemTime)> {
    let mut image = Vec::new();
    let mut left = vec![dir.to_path_buf()];
    while let Some(at) = left.pop() {
        for entry in std::fs::read_dir(&at).expect("read") {
            let entry = entry.expect("entry");
            let meta = entry.metadata().expect("metadata");
            if meta.is_dir() {
                left.push(entry.path());
            }
            image.push((entry.path(), meta.len(), meta.modified().expect("time")));
        }
    }
    image.sort();
    image
}

/// A data directory a node of one cell has served, and stopped on.
fn served(tag: &str) -> PathBuf {
    let dir = scratch(tag).join("data");
    let mut boot = Boot::of(&dir, 1, "stderr-first");
    boot.says("listening on");
    drop(boot);
    dir
}

/// What each ring of process `pid` holds registered: the count its `fdinfo`
/// shows, and the one entry's path. A reader that finds a ring's lock taken
/// prints no entry: none is answered then.
fn ring_files(pid: u32) -> Option<Vec<(u32, String)>> {
    let fds = PathBuf::from(format!("/proc/{pid}/fd"));
    let mut rings = Vec::new();
    for entry in std::fs::read_dir(&fds).expect("fd") {
        let entry = entry.expect("entry");
        let is_ring = std::fs::read_link(entry.path())
            .is_ok_and(|link| link.to_string_lossy().contains("[io_uring]"));
        if !is_ring {
            continue;
        }
        let info = PathBuf::from(format!("/proc/{pid}/fdinfo")).join(entry.file_name());
        let info = std::fs::read_to_string(info).expect("fdinfo");
        let mut lines = info.lines().skip_while(|line| !line.starts_with("UserFiles:"));
        let count = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
        let entry = if count == 0 { "" } else { lines.next()?.split_once(": ")?.1 };
        rings.push((count, entry.trim().to_owned()));
    }
    Some(rings)
}

#[test]
fn every_ring_of_a_node_holds_its_data_directory() {
    let dir = scratch("rings").join("data");
    let mut boot = Boot::of(&dir, 4, "stderr");
    boot.says("listening on");
    let path = std::fs::canonicalize(&dir).expect("path").to_string_lossy().into_owned();
    let pid = boot.node.id();
    let deadline = Instant::now() + HANG_BOUND;
    let rings = loop {
        match ring_files(pid) {
            Some(rings) if rings.len() == 4 => break rings,
            rings => assert!(Instant::now() < deadline, "four rings, read whole: {rings:?}"),
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(rings, vec![(1, path); 4]);
}

#[test]
fn a_living_owner_is_refused_at_once() {
    let dir = scratch("living").join("data");
    let mut owner = Boot::of(&dir, 1, "stderr-owner");
    owner.says("listening on");
    let (code, text) = Boot::of(&dir, 1, "stderr-second").exits();
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("held by another process"), "{text}");
    assert!(!text.contains(WAITING), "a living owner is not waited for: {text}");
}

#[test]
fn a_stop_in_the_wait_exits_zero_and_changes_nothing() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let dir = served("stop");
        let ring = dead_ring(&dir);
        let before = image(&dir);
        let mut boot = Boot::of(&dir, 1, "stderr-second");
        boot.says(WAITING);
        let pid = i32::try_from(boot.node.id()).expect("pid");
        // SAFETY: kill(2) of this test's own child, which it has not reaped.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        let (code, text) = boot.exits();
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("stop requested while waiting"), "{text}");
        assert_eq!(image(&dir), before);
        drop(ring);
        Boot::of(&dir, 1, "stderr-third").says("listening on");
    }
}

#[test]
fn a_directory_replaced_in_the_wait_is_refused_and_neither_is_touched() {
    let dir = served("replaced");
    let ring = dead_ring(&dir);
    let mut boot = Boot::of(&dir, 1, "stderr-second");
    boot.says(WAITING);
    let moved = dir.with_extension("moved");
    std::fs::rename(&dir, &moved).expect("rename");
    std::fs::create_dir(&dir).expect("another directory");
    let before = image(&moved);
    drop(ring);
    let (code, text) = boot.exits();
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("names another directory"), "{text}");
    assert!(!text.contains("key-hash secret"), "nothing of it was read: {text}");
    assert_eq!(image(&moved), before);
    assert_eq!(image(&dir), Vec::new());
}

#[test]
fn a_directory_renamed_in_the_wait_is_its_new_paths() {
    let dir = served("renamed");
    let ring = dead_ring(&dir);
    let moved = dir.with_extension("moved");
    std::fs::rename(&dir, &moved).expect("rename");
    let mut boot = Boot::of(&moved, 1, "stderr-second");
    boot.says(WAITING);
    drop(ring);
    boot.says("listening on");
}
