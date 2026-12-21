//! The one hang bound of the workspace's tests (ADR-0240 D2, ADR-0200 D7).
//! A test's wait ends a hang and decides no verdict, so its bound is sized over
//! the longest wait read beside a second heavy run, never over a quiet test's
//! time. Included by `#[path]` from each test target that waits; never copied.
#![allow(dead_code, reason = "a target that includes the helper uses a part of it")]
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The hang bound: past it a wait is red, naming what it waited for.
pub const HANG: Duration = Duration::from_secs(300);

/// A node's `--shutdown-timeout-ms` when its test gives none: half the hang
/// bound, so a held drain exits naming its hold before the test's wait ends.
pub const STOP_DEADLINE_MS: u64 = 150_000;

/// A tiered namespace's `TAIL-STALL-TIMEOUT` that a test states: the key's
/// ceiling (`1..=60000`, ADR-0062), below every reply wait.
pub const STALL_MS: u64 = 60_000;

/// Tests of one nextest run that may hang before the rest fail at their first
/// deadline. A hang every node test reaches costs one bound, the tests then in
/// flight, and not 339 of them over 10 threads (2.8 h, past the gate's own 3 h
/// kill, which leaves no verdict); hangs met one by one cost at most this many.
pub const HANGS_MAX: usize = 4;

const _: () = assert!(STOP_DEADLINE_MS * 2 == HANG.as_secs() * 1000);
const _: () = assert!(STALL_MS < HANG.as_secs() * 1000);

/// A waiter's deadline: the only way a test builds one (the gate's `clock` rule).
pub struct Deadline {
    start: Instant,
    bound: Duration,
    what: &'static str,
}

impl Deadline {
    /// The hang bound from now; red at once in a run that hung [`HANGS_MAX`]
    /// times already.
    #[allow(clippy::disallowed_methods, reason = "test-only: a wait's wall-clock start")]
    pub fn hang(what: &'static str) -> Deadline {
        if let Some(hung) = run_hangs().and_then(|record| capped(&record)) {
            panic!(
                "HANG_CAP: {what} not waited for, as {HANGS_MAX} tests of this run hung: {hung}"
            );
        }
        Deadline { start: Instant::now(), bound: HANG, what }
    }

    /// A bound that is the test's subject; a `nextest-clock:` marker above the
    /// call gives the reason, and the test runs alone.
    #[allow(clippy::disallowed_methods, reason = "test-only: a wait's wall-clock start")]
    pub fn subject(bound: Duration, what: &'static str) -> Deadline {
        Deadline { start: Instant::now(), bound, what }
    }

    /// What is left, at least 1 ms: a socket's read timeout.
    #[allow(clippy::disallowed_methods, reason = "test-only: a wait's wall-clock remainder")]
    pub fn left(&self) -> Duration {
        self.bound.saturating_sub(self.start.elapsed()).max(Duration::from_millis(1))
    }

    /// Whether the bound has passed: for a wait that names its red itself or,
    /// in a drop, may not panic.
    #[allow(clippy::disallowed_methods, reason = "test-only: a wait's wall-clock check")]
    pub fn passed(&self) -> bool {
        self.start.elapsed() > self.bound
    }

    /// Panics past the bound with `detail()`, the waited time and the bound.
    #[allow(clippy::disallowed_methods, reason = "test-only: a wait's wall-clock check")]
    pub fn check(&self, detail: impl FnOnce() -> String) {
        let waited = self.start.elapsed();
        if waited > self.bound {
            panic!(
                "{} still waiting after {:?} (bound {:?}): {}",
                self.what,
                waited,
                self.bound,
                detail()
            );
        }
    }
}

/// Runs one read of a reply its peer owes, on a socket whose read timeout is
/// [`HANG`]: a reply that never comes is red there, by `command` when the
/// reader has it and at the line that asked (each reader between carries
/// `#[track_caller]`), and it leaves the line every other wait leaves.
#[track_caller]
#[allow(clippy::disallowed_methods, reason = "test-only: a wait's wall-clock start")]
pub fn reply<T>(command: Option<&[u8]>, read: impl FnOnce() -> std::io::Result<T>) -> T {
    let _waits = Deadline { start: Instant::now(), bound: HANG, what: "a reply" };
    match read() {
        Ok(read) => read,
        Err(err) => {
            let command = command.map_or("the command sent here".into(), String::from_utf8_lossy);
            let never = matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut);
            assert!(!never, "no reply within {HANG:?} to {command}");
            panic!("the reply to {command}: {err}");
        }
    }
}

/// [`reply`] that fills `bytes`.
#[track_caller]
pub fn read_reply(from: &mut impl Read, bytes: &mut [u8]) {
    reply(None, || from.read_exact(bytes));
}

/// Where a nextest run records its hangs: a file of its own, made by the first.
/// `None` under `cargo test`, whose runs have no name, so nothing is capped.
#[allow(clippy::disallowed_methods, reason = "test-only: the runner names its run there")]
fn run_hangs() -> Option<PathBuf> {
    let run = std::env::var("NEXTEST_RUN_ID").ok()?;
    Some(Path::new(option_env!("CARGO_TARGET_TMPDIR")?).join(format!("hangs-{run}.log")))
}

/// The tests `record` names, once [`HANGS_MAX`] processes (a test each) wrote
/// to it, each with the first wait it hung on.
#[allow(clippy::disallowed_methods, reason = "test-only: the run's record of hangs")]
pub fn capped(record: &Path) -> Option<String> {
    let text = std::fs::read_to_string(record).ok()?;
    let mut hung = BTreeMap::new();
    for (process, test) in text.lines().filter_map(|line| line.split_once(' ')) {
        hung.entry(process).or_insert(test);
    }
    (hung.len() >= HANGS_MAX).then(|| hung.into_values().collect::<Vec<_>>().join("; "))
}

/// This process's test, by the name nextest gives its binary after `--exact`.
fn test_name() -> String {
    let mut arguments = std::env::args().skip_while(|argument| argument != "--exact");
    arguments.nth(1).unwrap_or_else(|| "a test unnamed".to_owned())
}

/// Appends `line` to `file`; a record that cannot be written costs its line alone.
#[allow(clippy::disallowed_methods, clippy::disallowed_types, reason = "test-only: a record")]
fn append(file: &Path, line: &str) {
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
        let _ = file.write_all(line.as_bytes());
    }
}

impl Drop for Deadline {
    /// The instrument's liveness line: every wait over 1 s says how long it
    /// took, on standard error and in `hang.log` in the target's test
    /// directory, since nextest prints no passing test's standard error.
    #[allow(clippy::disallowed_methods, reason = "test-only: a wait's wall-clock length")]
    fn drop(&mut self) {
        let waited = self.start.elapsed();
        if waited > Duration::from_secs(1) {
            let line = format!(
                "hang: {} waited {} ms of {} ms\n",
                self.what,
                waited.as_millis(),
                self.bound.as_millis()
            );
            eprint!("{line}");
            // Cargo names the directory to a test target only, not to compat's library.
            let Some(directory) = option_env!("CARGO_TARGET_TMPDIR") else { return };
            append(&Path::new(directory).join("hang.log"), &line);
        }
        if waited > self.bound
            && self.bound == HANG
            && let Some(record) = run_hangs()
        {
            append(&record, &format!("{} {} ({})\n", std::process::id(), test_name(), self.what));
        }
    }
}
