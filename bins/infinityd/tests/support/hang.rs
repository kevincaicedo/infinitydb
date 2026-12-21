//! The one hang bound of the workspace's tests (ADR-0240 D2, ADR-0200 D7).
//! A test's wait ends a hang and decides no verdict, so its bound is sized over
//! the longest wait read beside a second heavy run, never over a quiet test's
//! time. Included by `#[path]` from each test target that waits; never copied.
#![allow(dead_code, reason = "a target that includes the helper uses a part of it")]
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

/// The hang bound: past it a wait is red, naming what it waited for.
pub const HANG: Duration = Duration::from_secs(300);

/// A node's `--shutdown-timeout-ms` when its test gives none: half the hang
/// bound, so a held drain exits naming its hold before the test's wait ends.
pub const STOP_DEADLINE_MS: u64 = 150_000;

/// A tiered namespace's `TAIL-STALL-TIMEOUT` that a test states: the key's
/// ceiling (`1..=60000`, ADR-0062), below every reply wait.
pub const STALL_MS: u64 = 60_000;

const _: () = assert!(STOP_DEADLINE_MS * 2 == HANG.as_secs() * 1000);
const _: () = assert!(STALL_MS < HANG.as_secs() * 1000);

/// A waiter's deadline: the only way a test builds one (the gate's `clock` rule).
pub struct Deadline {
    start: Instant,
    bound: Duration,
    what: &'static str,
}

impl Deadline {
    /// The hang bound from now.
    #[allow(clippy::disallowed_methods, reason = "test-only: a wait's wall-clock start")]
    pub fn hang(what: &'static str) -> Deadline {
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

impl Drop for Deadline {
    /// The instrument's liveness line: every wait over 1 s says how long it
    /// took, on standard error and in `hang.log` in the target's test
    /// directory, since nextest prints no passing test's standard error.
    #[allow(clippy::disallowed_methods, reason = "test-only: a wait's wall-clock length")]
    #[allow(clippy::disallowed_types, reason = "test-only: the liveness line's file")]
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
            let log = Path::new(directory).join("hang.log");
            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
                let _ = file.write_all(line.as_bytes());
            }
        }
    }
}
