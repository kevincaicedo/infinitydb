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

#[path = "support/full_pipe.rs"]
mod full_pipe;
#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;
#[path = "support/resp_client.rs"]
mod resp_client;

use node::{Node, NodeBinary};
use resp_client::Client;

use std::fs::File;
use std::hash::{DefaultHasher, Hasher};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};

const WAITING: &str = "infinityd: waiting for the data directory's last owner";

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
        Boot::probing(data_dir, cells, log, "off")
    }

    /// The same, under `--device-probe probe`.
    fn probing(data_dir: &Path, cells: u16, log: &str, probe: &str) -> Boot {
        Boot::saying(data_dir, cells, log, probe, None)
    }

    /// The same, its standard error `said` where one is given, which the test
    /// copies to the file.
    fn saying(data_dir: &Path, cells: u16, log: &str, probe: &str, said: Option<Stdio>) -> Boot {
        let stderr = data_dir.parent().expect("a parent").join(log);
        let file = File::create(&stderr).expect("stderr file");
        let node = NodeBinary::built()
            .command()
            .args(["--port", "0", "--device-probe", probe, "--segment-bytes", "16777216"])
            .args(["--cells", &cells.to_string(), "--data-dir"])
            .arg(data_dir)
            .stdout(Stdio::null())
            .stderr(said.unwrap_or_else(|| Stdio::from(file)))
            .spawn()
            .expect("spawn infinityd");
        Boot { node, stderr }
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    fn says(&mut self, wanted: &str) {
        self.says_one_of(&[wanted]);
    }

    fn says_one_of(&mut self, wanted: &[&str]) {
        let says = |text: &str| wanted.iter().any(|wanted| text.contains(wanted));
        self.until(&format!("{wanted:?}"), says);
    }

    /// Waits until its text is `wanted`, `what` in words.
    fn until(&mut self, what: &str, wanted: impl Fn(&str) -> bool) {
        let deadline = hang::Deadline::hang("the node's words");
        while !wanted(&self.text()) {
            let exited = self.node.try_wait().expect("try_wait");
            assert!(exited.is_none(), "exited {exited:?} before {what}: {}", self.text());
            deadline.check(|| format!("never said {what}: {}", self.text()));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Its exit code, and all it said.
    fn exits(mut self) -> (Option<i32>, String) {
        let status = self.reaped();
        (status.code(), self.text())
    }

    /// Reaps it, as soon as it has exited.
    fn reaped(&mut self) -> ExitStatus {
        let deadline = hang::Deadline::hang("the node's exit");
        loop {
            if let Some(status) = self.node.try_wait().expect("try_wait") {
                return status;
            }
            deadline.check(|| format!("never exited: {}", self.text()));
            std::thread::sleep(Duration::from_micros(100));
        }
    }

    fn signal(&self, signal: i32) {
        let pid = i32::try_from(self.node.id()).expect("pid");
        // SAFETY: kill(2) of this test's own child, which it has not reaped.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }

    /// Waits until it has exited or serves.
    fn exits_or_serves(&mut self) {
        let deadline = hang::Deadline::hang("the node's exit or its serving");
        while self.node.try_wait().expect("try_wait").is_none() && !self.serves() {
            deadline.check(|| format!("neither exits nor serves: {}", self.text()));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A key's read is answered: every cell has recovered.
    fn serves(&self) -> bool {
        let Some(port) = self.port() else { return false };
        let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
            return false;
        };
        stream.set_read_timeout(Some(hang::HANG)).expect("timeout");
        let mut reply = [0u8; 1];
        stream.write_all(b"*1\r\n$6\r\nDBSIZE\r\n").is_ok()
            && stream.read_exact(&mut reply).is_ok()
            && &reply == b":"
    }

    fn port(&self) -> Option<u16> {
        announced_port(&self.text())
    }

    /// A client reads back what [`served`] wrote: "listening on" is said
    /// before the cells have recovered.
    fn serves_the_value(&mut self) {
        let mut client = self.client();
        client.ok(&[b"INF.NS", b"USE", b"al"]);
        assert_eq!(client.get(b"key"), "$5\r\nvalue\r\n", "{}", self.text());
    }

    /// A connection to it, out of its loading window.
    fn client(&mut self) -> Client {
        // The line is several writes of the node's: its text may lack the port.
        self.until("its port", |text| announced_port(text).is_some());
        let mut client = Client::connect(self.port().expect("a port"));
        let reply = client.call(&[b"DBSIZE"]);
        assert!(reply.starts_with(b":"), "{}", String::from_utf8_lossy(&reply));
        client
    }
}

fn announced_port(text: &str) -> Option<u16> {
    let port = text.lines().find_map(|line| line.strip_prefix("infinityd: listening on "));
    port.and_then(|port| port.trim().parse().ok())
}

/// The directory, locked by this test.
fn dead_ring(dir: &Path) -> File {
    let held = File::open(dir).expect("open");
    let deadline = hang::Deadline::hang("the last life's rings");
    while held.try_lock().is_err() {
        deadline.check(|| "the last life's rings never left".to_owned());
        std::thread::sleep(Duration::from_millis(2));
    }
    held
}

/// Every name under `dir`, with its length, its time and its bytes' hash.
fn image(dir: &Path) -> Vec<(PathBuf, u64, SystemTime, u64)> {
    let mut image = Vec::new();
    let mut left = vec![dir.to_path_buf()];
    while let Some(at) = left.pop() {
        for entry in std::fs::read_dir(&at).expect("read") {
            let entry = entry.expect("entry");
            let meta = entry.metadata().expect("metadata");
            let mut bytes = DefaultHasher::new();
            if meta.is_dir() {
                left.push(entry.path());
            } else {
                bytes.write(&std::fs::read(entry.path()).expect("bytes"));
            }
            let time = meta.modified().expect("time");
            image.push((entry.path(), meta.len(), time, bytes.finish()));
        }
    }
    image.sort();
    image
}

/// A data directory a node of one cell has acknowledged a value in, and been
/// killed on: "as before" is said of a log.
fn served(tag: &str) -> PathBuf {
    let dir = scratch(tag).join("data");
    let mut boot = Boot::of(&dir, 1, "stderr-first");
    let mut client = boot.client();
    client.ok(&[b"INF.NS", b"CREATE", b"al", b"MODE", b"durable", b"FSYNC", b"always"]);
    client.ok(&[b"INF.NS", b"USE", b"al"]);
    client.ok(&[b"SET", b"key", b"value"]);
    drop(boot);
    log_image(&dir);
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
    let deadline = hang::Deadline::hang("four rings, read whole");
    let rings = loop {
        match ring_files(pid) {
            Some(rings) if rings.len() == 4 => break rings,
            rings => deadline.check(|| format!("four rings, read whole: {rings:?}")),
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(rings, vec![(1, path); 4], "every ring of the node holds its directory");
}

/// Each ring descriptor of process `pid`, copied into this test.
fn copied_rings(pid: u32) -> Vec<OwnedFd> {
    let pid_of = libc::pid_t::try_from(pid).expect("pid");
    // SAFETY: no pointer; `pid` is this test's own child, not reaped.
    let process = unsafe { libc::syscall(libc::SYS_pidfd_open, pid_of, 0) };
    assert!(process >= 0, "pidfd_open: {}", std::io::Error::last_os_error());
    let owned = |fd: libc::c_long| {
        let fd = RawFd::try_from(fd).expect("a descriptor");
        // SAFETY: the kernel answered a descriptor no one else owns.
        unsafe { OwnedFd::from_raw_fd(fd) }
    };
    let process = owned(process);
    let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).expect("fd");
    let mut rings = Vec::new();
    for entry in fds {
        let entry = entry.expect("entry");
        let is_ring = std::fs::read_link(entry.path())
            .is_ok_and(|link| link.to_string_lossy().contains("[io_uring]"));
        if !is_ring {
            continue;
        }
        let fd: RawFd = entry.file_name().to_string_lossy().parse().expect("a number");
        // SAFETY: no pointer; `process` is open for the call.
        let copy = unsafe { libc::syscall(libc::SYS_pidfd_getfd, process.as_raw_fd(), fd, 0) };
        assert!(copy >= 0, "pidfd_getfd: {}", std::io::Error::last_os_error());
        rings.push(owned(copy));
    }
    rings
}

/// Waits until process `pid` has ended, and leaves it unreaped.
fn ended_unreaped(pid: u32) {
    const ENDED: libc::c_int = libc::WEXITED | libc::WNOWAIT;
    // SAFETY: an all-zero `siginfo_t` is a valid value of a plain C struct,
    // and it is live and writable for the call.
    let waited = unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        libc::waitid(libc::P_PID, pid, &raw mut info, ENDED)
    };
    assert_eq!(waited, 0, "waitid: {}", std::io::Error::last_os_error());
}

/// The node's own hold reaches its rings: killed, its directory stays locked
/// while one ring is left, whatever the others do. A copy of each ring's
/// descriptor keeps it, as a request still with the kernel would.
#[test]
fn a_killed_nodes_directory_stays_locked_until_its_last_ring_is_gone() {
    /// A ring that does not hold the directory frees it at the reap.
    // nextest-clock: a watch's length, no bound: load only lengthens it
    const WATCHED: Duration = Duration::from_millis(200);
    let dir = scratch("ring-copies").join("data");
    let mut boot = Boot::of(&dir, 4, "stderr");
    drop(boot.client());
    let mut rings = copied_rings(boot.node.id());
    assert_eq!(rings.len(), 4, "VACUOUS: not every ring of the node is copied");
    boot.signal(libc::SIGKILL);
    ended_unreaped(boot.node.id());
    let free = File::open(&dir).expect("open").try_lock().is_ok();
    assert!(!free, "the directory is free with {} rings left", rings.len());
    let mut second = Boot::of(&dir, 4, "stderr-second");
    second.says(WAITING);
    let named = format!("held by pid {} (infinityd), ended and not reaped", boot.node.id());
    assert!(second.text().contains(&named), "{}", second.text());
    second.signal(libc::SIGTERM);
    assert_eq!(second.exits().0, Some(0));
    boot.reaped();
    let next = File::open(&dir).expect("open");
    while let Some(ring) = rings.pop() {
        let begun = Instant::now();
        // nextest-clock: a watch's length: load only lengthens it
        while begun.elapsed() < WATCHED {
            let held = next.try_lock().is_err();
            assert!(held, "the directory is free with {} rings left", rings.len() + 1);
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(ring);
    }
    drop(dead_ring(&dir));
}

#[test]
fn a_living_owner_is_refused_at_once() {
    let dir = scratch("living").join("data");
    let mut owner = Boot::of(&dir, 1, "stderr-owner");
    drop(owner.client());
    let (code, text) = Boot::of(&dir, 1, "stderr-second").exits();
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("held by another process"), "{text}");
    assert!(!text.contains(WAITING), "a living owner is not waited for: {text}");
}

/// A living owner whose `LOCK` was deleted is found by the directory's own
/// lock: the second boot names it and waits (its bound is the unit test's).
#[test]
fn a_living_owner_with_its_lock_file_deleted_is_named_and_waited_for() {
    let dir = scratch("deleted").join("data");
    let mut owner = Boot::of(&dir, 1, "stderr-owner");
    drop(owner.client());
    std::fs::remove_file(dir.join("LOCK")).expect("deleted");
    let mut second = Boot::of(&dir, 1, "stderr-second");
    second.says(WAITING);
    let named = format!("held by pid {} (infinityd)", owner.node.id());
    assert!(second.text().contains(&named), "{}", second.text());
    let bound = "; at most 60000 ms (";
    assert!(second.text().contains(bound), "the shipped bound is 60 s: {}", second.text());
    second.signal(libc::SIGTERM);
    let (code, text) = second.exits();
    assert_eq!(code, Some(0), "{text}");
    assert!(!text.contains("key-hash secret"), "nothing of it was read: {text}");
    assert_eq!(owner.client().call(&[b"PING"]), b"+PONG\r\n");
}

#[test]
fn a_stop_in_the_wait_exits_zero_and_changes_nothing() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let dir = served("stop");
        let ring = dead_ring(&dir);
        let before = image(&dir);
        let mut boot = Boot::of(&dir, 1, "stderr-second");
        boot.says(WAITING);
        boot.signal(signal);
        let (code, text) = boot.exits();
        assert_eq!(code, Some(0), "a stop in the wait is served: {text}");
        assert!(text.contains("stop requested while waiting"), "{text}");
        assert_eq!(image(&dir), before);
        drop(ring);
        Boot::of(&dir, 1, "stderr-third").serves_the_value();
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
fn a_link_flipped_in_the_wait_is_refused_and_neither_directory_is_touched() {
    let (dir, other) = (served("link"), served("link-other"));
    drop(dead_ring(&other));
    let (link, next) = (dir.with_extension("link"), dir.with_extension("next"));
    std::os::unix::fs::symlink(&dir, &link).expect("a link");
    std::os::unix::fs::symlink(&other, &next).expect("another");
    let ring = dead_ring(&dir);
    let mut boot = Boot::of(&link, 1, "stderr-second");
    boot.says(WAITING);
    let before = (image(&dir), image(&other));
    std::fs::rename(&next, &link).expect("the link flipped");
    drop(ring);
    let (code, text) = boot.exits();
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("names another directory"), "{text}");
    assert!(!text.contains("key-hash secret"), "nothing of either was read: {text}");
    assert_eq!((image(&dir), image(&other)), before);
}

/// The files of `dir`'s logs, and nothing else of its image.
fn log_image(dir: &Path) -> Vec<(PathBuf, u64, SystemTime, u64)> {
    let mut image = image(dir);
    image.retain(|(path, ..)| path.to_string_lossy().contains("/shard-0/log/"));
    assert!(!image.is_empty(), "VACUOUS: no log file in {}", dir.display());
    image
}

/// The path names another directory once the boot owns the first, its device
/// probe still running: no cell reads a log of either. The other is a copy, so
/// a boot that did not ask again would serve it, under the first one's locks.
#[test]
fn a_directory_replaced_in_the_device_probe_is_refused_before_its_log_is_read() {
    let dir = served("probe");
    drop(dead_ring(&dir));
    let copy = dir.with_extension("copy");
    let copied = std::process::Command::new("cp").arg("-a").args([&dir, &copy]).status();
    assert!(copied.expect("cp").success());
    let mut boot = Boot::probing(&dir, 1, "stderr-second", "auto");
    boot.says("key-hash secret");
    let scratch = probe_scratch(&mut boot, &dir, &copy);
    boot.signal(libc::SIGSTOP);
    for name in scratch {
        std::fs::hard_link(dir.join(&name), copy.join(&name)).expect("the probe's own file");
    }
    exchange(&dir, &copy);
    boot.signal(libc::SIGCONT);
    let probing = !boot.text().contains("io-properties: ");
    assert!(probing, "VACUOUS: the probe was over before the path moved: {}", boot.text());
    let before = (log_image(&dir), log_image(&copy));
    boot.exits_or_serves();
    let text = boot.text();
    let asked = text.contains("names another directory");
    assert!(asked, "the path is asked again before a cell reads its log: {text}");
    assert_eq!(boot.reaped().code(), Some(1), "{text}");
    assert_eq!((log_image(&dir), log_image(&copy)), before);
}

/// The names the device probe has made in `dir`, which its copy has not: it
/// opens them by path, so they are put in both, or the probe itself refuses.
fn probe_scratch(boot: &mut Boot, dir: &Path, copy: &Path) -> Vec<std::ffi::OsString> {
    boot.says("probing the device");
    let deadline = hang::Deadline::hang("the probe's file");
    loop {
        let names = std::fs::read_dir(dir).expect("read").map(|name| name.expect("name"));
        let made: Vec<_> =
            names.map(|name| name.file_name()).filter(|name| !copy.join(name).exists()).collect();
        if !made.is_empty() {
            return made;
        }
        deadline.check(|| format!("the probe made nothing: {}", boot.text()));
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Swaps what two paths name, in one step.
fn exchange(one: &Path, other: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let c = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes()).expect("a path");
    let (one, other) = (c(one), c(other));
    // SAFETY: both paths are NUL-terminated and live past the call.
    let swapped = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            one.as_ptr(),
            libc::AT_FDCWD,
            other.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    assert_eq!(swapped, 0, "{}", std::io::Error::last_os_error());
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
    boot.serves_the_value();
}

/// A clean stop gives the directory back by the node's reap, so the next boot
/// waits for nothing. The test tries the lock itself: a ring's teardown after
/// a kill is tens of milliseconds, which a boot's own start would hide. A try
/// is prompt within 5 ms of the reap; runs repeat until five were, under the
/// hang bound, and each run's try is judged.
#[test]
fn a_clean_stop_gives_the_directory_back_by_the_nodes_reap() {
    const PROMPT_RUNS: u32 = 5;
    // nextest-clock: an engagement window, reached by repetition under a Deadline
    const PROMPT: Duration = Duration::from_millis(5);
    let dir = scratch("clean-stop").join("data");
    let deadline = hang::Deadline::hang("five prompt tries after a reap");
    let (mut prompt, mut run) = (0, 0u32);
    while prompt < PROMPT_RUNS {
        let mut boot = Boot::of(&dir, 4, "stderr");
        let mut client = boot.client();
        assert!(!boot.text().contains(WAITING), "run {run} waited: {}", boot.text());
        if run == 0 {
            client.ok(&[b"INF.NS", b"CREATE", b"al", b"MODE", b"durable", b"FSYNC", b"always"]);
        }
        client.ok(&[b"INF.NS", b"USE", b"al"]);
        client.ok(&[b"SET", b"key", run.to_string().as_bytes()]);
        drop(client);
        let next = File::open(&dir).expect("open");
        boot.signal(libc::SIGTERM);
        let status = boot.reaped();
        let reaped = Instant::now();
        let tried = next.try_lock();
        // nextest-clock: an engagement window, reached by repetition under a Deadline
        prompt += u32::from(reaped.elapsed() < PROMPT);
        assert_eq!(status.code(), Some(0), "{}", boot.text());
        assert!(boot.text().contains("clean stop"), "{}", boot.text());
        assert!(tried.is_ok(), "run {run}: the directory is still held at the reap");
        run += 1;
        deadline
            .check(|| format!("VACUOUS: {prompt} of {run} tries within {PROMPT:?} of the reap"));
    }
}

/// A node's thread, held as it begins to exit: no descriptor of the node's that
/// its threads had open is closed yet by its exit. The thread that asked is its
/// tracer; dropped, the exit goes on.
struct AtExit {
    node: u32,
    thread: libc::pid_t,
}

impl AtExit {
    /// Asks it of a serving node's main thread, whose exit is its last thread's
    /// where the others have ended.
    fn asked(boot: &Boot) -> AtExit {
        AtExit::of(boot, boot.node.id())
    }

    /// Asks it of a serving node's thread, by its name.
    fn asked_of(boot: &Boot, name: &str) -> AtExit {
        let threads = format!("/proc/{}/task", boot.node.id());
        let named = std::fs::read_dir(threads).expect("threads").find_map(|entry| {
            let path = entry.expect("a thread").path();
            let comm = std::fs::read_to_string(path.join("comm")).unwrap_or_default();
            let tid = path.file_name()?.to_str()?.parse().ok()?;
            (comm.trim_end() == name).then_some(tid)
        });
        AtExit::of(boot, named.unwrap_or_else(|| panic!("no thread {name}")))
    }

    fn of(boot: &Boot, thread: u32) -> AtExit {
        let thread = libc::pid_t::try_from(thread).expect("a thread's number");
        // SAFETY: a ptrace request of this test's own child; neither of its
        // arguments is a pointer the kernel follows.
        let seized = unsafe {
            libc::ptrace(
                libc::PTRACE_SEIZE,
                thread,
                std::ptr::null_mut::<libc::c_void>(),
                libc::PTRACE_O_TRACEEXIT as usize as *mut libc::c_void,
            )
        };
        assert_eq!(seized, 0, "PTRACE_SEIZE: {}", std::io::Error::last_os_error());
        AtExit { node: boot.node.id(), thread }
    }

    /// What the node's descriptors name at that moment.
    fn open_files(&self) -> Vec<String> {
        let descriptors = format!("/proc/{}/task/{}/fd", self.node, self.thread);
        let names = std::fs::read_dir(descriptors).expect("descriptors");
        let name = |entry: std::io::Result<std::fs::DirEntry>| {
            let path = std::fs::read_link(entry.expect("a descriptor").path()).expect("its name");
            path.to_string_lossy().into_owned()
        };
        names.map(name).collect()
    }

    /// Waits until it has begun to exit; each signal on the way is its own.
    fn reached(&self) {
        let deadline = hang::Deadline::hang("the node's exit's start");
        loop {
            let mut status = 0;
            // SAFETY: `status` is live and writable for the call.
            let found = unsafe {
                libc::waitpid(self.thread, &raw mut status, libc::__WALL | libc::WNOHANG)
            };
            assert!(found >= 0, "waitpid: {}", std::io::Error::last_os_error());
            if found == 0 {
                deadline.check(|| "the node never began to exit".to_owned());
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            assert!(libc::WIFSTOPPED(status), "VACUOUS: it ended unheld: {status:#x}");
            if status >> 16 == libc::PTRACE_EVENT_EXIT {
                return;
            }
            let signal = if status >> 16 == 0 { libc::WSTOPSIG(status) } else { 0 };
            self.goes_on(libc::PTRACE_CONT, signal);
        }
    }

    fn goes_on(&self, request: libc::c_uint, signal: libc::c_int) {
        let signal = signal as usize as *mut libc::c_void;
        // SAFETY: a ptrace request of a child this thread traces; the last
        // argument is a signal's number, not a pointer.
        unsafe {
            libc::ptrace(request, self.thread, std::ptr::null_mut::<libc::c_void>(), signal);
        }
    }
}

impl Drop for AtExit {
    fn drop(&mut self) {
        self.goes_on(libc::PTRACE_DETACH, 0);
    }
}

/// Both locks are the process's, not its main function's: a node that has
/// stopped gives neither back while it has a thread.
#[test]
fn a_stopped_nodes_directory_is_its_own_until_its_last_thread_ends() {
    let dir = scratch("last-thread").join("data");
    let mut boot = Boot::of(&dir, 1, "stderr");
    drop(boot.client());
    let exiting = AtExit::asked(&boot);
    boot.signal(libc::SIGTERM);
    exiting.reached();
    assert!(boot.text().contains("clean stop"), "VACUOUS: no clean stop: {}", boot.text());
    let freed = File::open(&dir).expect("open").try_lock().is_ok();
    assert!(!freed, "the directory's own lock is free while its node has a thread");
    let mut second = Boot::of(&dir, 1, "stderr-second");
    let refused = "held by another process";
    second.says_one_of(&[refused, WAITING, "listening on"]);
    let text = second.text();
    assert!(text.contains(refused), "`LOCK` is free while its node has a thread: {text}");
    assert_eq!(second.reaped().code(), Some(1), "{}", second.text());
    drop(exiting);
    assert_eq!(boot.reaped().code(), Some(0), "{}", boot.text());
    let mut third = Boot::of(&dir, 1, "stderr-third");
    drop(third.client());
    assert!(!third.text().contains(WAITING), "{}", third.text());
}

/// Waits until `descriptor` is ready for `events`, and answers which it is.
fn polled(descriptor: &impl AsRawFd, events: libc::c_short) -> libc::c_short {
    let mut poll = libc::pollfd { fd: descriptor.as_raw_fd(), events, revents: 0 };
    let bound = libc::c_int::try_from(hang::HANG.as_millis()).expect("a timeout");
    // SAFETY: one `pollfd`, live and writable for the call.
    let ready = unsafe { libc::poll(&raw mut poll, 1, bound) };
    assert_eq!(ready, 1, "poll: {}", std::io::Error::last_os_error());
    poll.revents
}

/// Writes one value after another, each acknowledged, until the node is gone;
/// `begun` counts it once the first is.
fn writes_until_gone(mut client: Client, at: usize, begun: &AtomicU32) {
    let value = vec![b'v'; 256 << 10];
    let key = format!("k{at}");
    client.ok(&[b"INF.NS", b"USE", b"al"]);
    client.ok(&[b"SET", key.as_bytes(), &value]);
    begun.fetch_add(1, Ordering::Release);
    while client.set_until_gone(key.as_bytes(), &value) {}
}

/// A cell that panics ends the node as it is: its ring is not closed and
/// nothing its plane owns is freed, for the kernel may still have writes from
/// that memory. The cell panics where its host refuses it a page of a tiered
/// namespace's ring, a documented fail-stop, while four clients write and
/// nobody reads the node's error output; the descriptors open as its thread
/// begins to exit say what it dropped, and no clock does.
#[test]
fn a_panicked_cell_ends_the_node_with_its_ring_and_its_log_open() {
    beside_refused_ring_pages(|| a_panicked_cell(Reader::Gone));
}

/// The same over a full pipe: the panic's own words cannot be written, and the
/// node ends with its status all the same. std's hook would hold the cell in
/// its write for good, so what is red is the wait for the exit's start.
#[test]
fn a_panicked_cell_ends_the_node_behind_a_full_pipe() {
    beside_refused_ring_pages(|| a_panicked_cell(Reader::Stopped));
}

/// What the reader of a node's error output did before the panic.
#[derive(Clone, Copy)]
enum Reader {
    /// It has closed the pipe: each write fails.
    Gone,
    /// It holds the pipe and reads no more, and the pipe is full: each write
    /// waits.
    Stopped,
}

fn beside_refused_ring_pages(test: fn()) {
    let refused = std::thread::spawn(move || {
        refuse_ring_pages();
        test();
    });
    if let Err(red) = refused.join() {
        std::panic::resume_unwind(red);
    }
}

/// Makes the kernel refuse this thread, and its children, the one call that
/// commits a page of a tiered namespace's ring, as a host with no memory left
/// does. The same call of another's memory is refused too: the allocator's
/// answer to that is another mapping.
fn refuse_ring_pages() {
    let bytes = u32::try_from(inf_alloc::REGION_PAGE_BYTES).expect("a page's length");
    let access = (libc::PROT_READ | libc::PROT_WRITE) as u32;
    refuse(libc::SYS_mprotect, &[(1, bytes), (2, access)], libc::ENOMEM);
}

fn a_panicked_cell(reader: Reader) {
    let dir = scratch("panic").join("data");
    let (mut said, says) = std::io::pipe().expect("pipe");
    let stderr = says.try_clone().expect("a second writer");
    let mut boot = Boot::saying(&dir, 1, "stderr", "off", Some(Stdio::from(stderr)));
    let mut copy = File::create(&boot.stderr).expect("stderr file");
    while boot.port().is_none() {
        assert_ne!(polled(&said, libc::POLLIN) & libc::POLLIN, 0, "the node said nothing");
        let mut some = [0u8; 4096];
        let got = said.read(&mut some).expect("its text");
        copy.write_all(&some[..got]).expect("its copy");
    }
    let mut client = boot.client();
    client.ok(&[b"INF.NS", b"CREATE", b"al", b"MODE", b"durable", b"FSYNC", b"always"]);
    let tiered: [&[u8]; 5] = [b"MODE", b"durable", b"FSYNC", b"always", b"MEM-BUDGET"];
    let create = [&[b"INF.NS".as_slice(), b"CREATE", b"t"], tiered.as_slice(), &[b"3mb"]].concat();
    client.ok(&[
        create.as_slice(),
        &[b"TAIL-STALL-TIMEOUT".as_slice(), hang::STALL_MS.to_string().as_bytes()],
    ]
    .concat());
    client.ok(&[b"INF.NS", b"USE", b"t"]);
    let begun = Arc::new(AtomicU32::new(0));
    let clients: Vec<_> = (0..4)
        .map(|at| {
            let (client, begun) = (boot.client(), Arc::clone(&begun));
            std::thread::spawn(move || writes_until_gone(client, at, &begun))
        })
        .collect();
    let deadline = hang::Deadline::hang("a client's first write");
    while begun.load(Ordering::Acquire) < 4 {
        deadline.check(|| format!("VACUOUS: a client wrote nothing: {}", boot.text()));
        std::thread::sleep(Duration::from_millis(1));
    }
    let exiting = AtExit::asked_of(&boot, "cell-0");
    let _unread = match reader {
        Reader::Gone => {
            drop(said);
            // No copy of the reader is left, in a child another test starts either.
            assert_ne!(polled(&says, 0) & libc::POLLERR, 0);
            None
        }
        Reader::Stopped => {
            full_pipe::fill(&said);
            Some(said)
        }
    };
    // The first write of the tiered namespace takes its ring's first page.
    let panics = std::thread::spawn(move || client.set_until_gone(b"key", b"value"));
    exiting.reached();
    let open = exiting.open_files();
    let ring = open.iter().any(|name| name.contains("[io_uring]"));
    let log = open.iter().any(|name| name.contains("shard-0/log/"));
    assert!(ring, "a panicked cell's ring is open until the process has ended: {open:?}");
    assert!(log, "a panicked cell's plane is whole until the process has ended: {open:?}");
    drop(exiting);
    assert_eq!(boot.reaped().code(), Some(101));
    assert!(!panics.join().expect("a client"), "VACUOUS: the page was not refused");
    for client in clients {
        client.join().expect("a client");
    }
}

/// A boot refused after it owned the directory has built no ring and written
/// nothing: the directory is as it was, and the next boot waits for nothing.
#[test]
fn a_boot_refused_for_its_cells_leaves_the_directory_as_it_was() {
    let dir = scratch("cells").join("data");
    let mut first = Boot::of(&dir, 4, "stderr-4");
    drop(first.client());
    first.signal(libc::SIGTERM);
    assert_eq!(first.exits().0, Some(0));
    let before = image(&dir);
    let (code, text) = Boot::of(&dir, 2, "stderr-2").exits();
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("--cells"), "{text}");
    assert_eq!(image(&dir), before);
    let mut right = Boot::of(&dir, 4, "stderr-right");
    drop(right.client());
    assert!(!right.text().contains(WAITING), "{}", right.text());
}

/// Makes the kernel refuse this thread's, and its children's, registered files
/// with `EXFULL`: one opcode of one call, so every other use of a ring is as it
/// was and only the pin fails.
fn refuse_registered_files() {
    const IORING_REGISTER_FILES: u32 = 2;
    refuse(libc::SYS_io_uring_register, &[(1, IORING_REGISTER_FILES)], libc::EXFULL);
}

/// Makes the kernel answer `errno` to `call`, of this thread and its children,
/// where each argument named has its value. Never undone: the thread ends with
/// its test.
fn refuse(call: libc::c_long, arguments: &[(u32, u32)], errno: libc::c_int) {
    const ALLOW: u32 = 0x7fff_0000;
    const ERRNO: u32 = 0x0005_0000;
    let load = |offset: u32| libc::sock_filter { code: 0x20, jt: 0, jf: 0, k: offset };
    let answer = |k: u32| libc::sock_filter { code: 0x06, jt: 0, jf: 0, k };
    let call = u32::try_from(call).expect("a call's number");
    // `seccomp_data`: the call's number at 0, its arguments from 16, 8 bytes each.
    let wanted = arguments.iter().map(|(at, value)| (16 + 8 * at, *value));
    let compares: Vec<(u32, u32)> = std::iter::once((0, call)).chain(wanted).collect();
    let mut filter = Vec::new();
    for (at, (offset, value)) in compares.iter().enumerate() {
        // Past the compares left and the refusal, to the last answer.
        let skipped = u8::try_from(2 * (compares.len() - at - 1) + 1).expect("a short filter");
        filter.push(load(*offset));
        filter.push(libc::sock_filter { code: 0x15, jt: 0, jf: skipped, k: *value });
    }
    filter.push(answer(ERRNO | errno as u32));
    filter.push(answer(ALLOW));
    let len = u16::try_from(filter.len()).expect("a short filter");
    let program = libc::sock_fprog { len, filter: filter.as_mut_ptr() };
    // SAFETY: the first call takes no pointer; the second reads `program` and
    // its `len` instructions, which live past it.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        let set = libc::prctl(libc::PR_SET_SECCOMP, 2, &raw const program);
        assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
    }
}

/// A node whose ring cannot hold its data directory starts no cell: the
/// registration's error is the node's, and every byte is as it was.
#[test]
fn a_node_whose_rings_are_refused_the_hold_exits_and_changes_nothing() {
    let dir = served("refused");
    drop(dead_ring(&dir));
    let before = image(&dir);
    let boot = {
        let dir = dir.clone();
        std::thread::spawn(move || {
            refuse_registered_files();
            Boot::of(&dir, 1, "stderr-second").exits()
        })
    };
    let (code, text) = boot.join().expect("the refused boot");
    assert!(text.contains("os error 54"), "VACUOUS: the registration was not refused: {text}");
    assert_eq!(code, Some(1), "{text}");
    assert!(!text.contains("listening on"), "{text}");
    assert_eq!(image(&dir), before);
}

const IN_A_NAMESPACE: &str = "INF_OWNER_HOLD_IN_A_NAMESPACE";

/// overlayfs is refused with no `LOCK` made, and a real directory mounted in
/// it serves: both in a user namespace of this test's, where mounting asks no
/// privilege. A host that refuses one is named, past libtest's capture; CI's
/// `compat-diff` job asks the same of a container's own layer, with no skip.
#[test]
fn a_directory_on_overlayfs_is_refused_and_one_mounted_in_it_serves() {
    if std::env::var_os(IN_A_NAMESPACE).is_some() {
        return overlay_refused_and_a_mount_serves();
    }
    let unshared = |command: &[&std::ffi::OsStr]| {
        std::process::Command::new("unshare")
            .arg("-Urm")
            .args(command)
            .env(IN_A_NAMESPACE, "1")
            .output()
    };
    let allowed =
        unshared(&["mount".as_ref(), "--bind".as_ref(), "/tmp".as_ref(), "/mnt".as_ref()]);
    if !allowed.is_ok_and(|allowed| allowed.status.success()) {
        let line = b"SKIP: the overlayfs row: this host mounts nothing in a user namespace\n";
        std::io::stderr().write_all(line).expect("stderr");
        return;
    }
    let test = std::env::current_exe().expect("this test");
    let name = "a_directory_on_overlayfs_is_refused_and_one_mounted_in_it_serves";
    let ran =
        unshared(&[test.as_os_str(), "--exact".as_ref(), name.as_ref(), "--nocapture".as_ref()])
            .expect("unshare");
    let said = String::from_utf8_lossy(&ran.stdout) + String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success() && said.contains("1 passed"), "{said}");
}

fn overlay_refused_and_a_mount_serves() {
    let mount = |arguments: &[&str]| {
        let ran = std::process::Command::new("mount").args(arguments).output().expect("mount");
        assert!(
            ran.status.success(),
            "mount {arguments:?}: {}",
            String::from_utf8_lossy(&ran.stderr)
        );
    };
    let base = std::fs::canonicalize(scratch("overlay")).expect("scratch");
    let at = |name: &str| {
        let dir = base.join(name);
        std::fs::create_dir(&dir).expect("a directory");
        dir.to_string_lossy().into_owned()
    };
    let (lower, upper, work, over, real) = (at("l"), at("u"), at("w"), at("o"), at("r"));
    let options = format!("lowerdir={lower},upperdir={upper},workdir={work}");
    mount(&["-t", "overlay", "overlay", "-o", &options, &over]);
    let stacked = Path::new(&over).join("data");
    let (code, text) = Boot::of(&stacked, 1, "stderr-overlay").exits();
    assert!(text.contains("is on overlayfs"), "a directory on overlayfs is refused: {text}");
    assert_eq!(code, Some(1), "{text}");
    assert_eq!(image(&stacked), Vec::new(), "no LOCK was made");
    mount(&["--bind", &real, &stacked.to_string_lossy()]);
    let mut served = Boot::of(&stacked, 1, "stderr-bind");
    drop(served.client());
    served.signal(libc::SIGTERM);
    assert_eq!(served.exits().0, Some(0));
    assert!(Path::new(&real).join("LOCK").exists(), "the directory mounted there served");
    // The kernel makes its work directory mode 0, which no walk of `target/` reads.
    let kernels = Path::new(&work).join("work");
    let opened = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    std::fs::set_permissions(kernels, opened).expect("the work directory opened to its owner");
}
