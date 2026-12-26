//! Process-wide INFO gauges, sampled by the node's control owner (ADR-0144 D5).
//! Cells hold only the read board. Before sampling, gauges are zero; a failed
//! read retains the last successful value. Each gauge is independent, so a
//! reader need not spin for a coherent cross-gauge snapshot.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

// A pure parser, compiled on every target: the crate root re-exports it for
// its fuzz target, which reaches it through the crate (ADR-0198 D4).
pub(crate) mod stat;

/// Last observed process gauges. CPU values are microseconds, RSS is bytes,
/// and the lines are those handed to standard error's writer and not written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessSample {
    pub rss_bytes: u64,
    pub cpu_sys_us: u64,
    pub cpu_user_us: u64,
    pub stderr_lines_unwritten: u64,
}

/// Read-only to cells; only [`ProcessSampler`] can publish measurements.
#[derive(Default, Debug)]
pub struct ProcessBoard {
    rss_bytes: AtomicU64,
    cpu_sys_us: AtomicU64,
    cpu_user_us: AtomicU64,
    stderr_lines_unwritten: AtomicU64,
    /// Control-owner polls, including polls whose OS reads failed.
    polls: AtomicU64,
}

impl ProcessBoard {
    pub fn read(&self) -> ProcessSample {
        ProcessSample {
            rss_bytes: self.rss_bytes.load(Ordering::Relaxed),
            cpu_sys_us: self.cpu_sys_us.load(Ordering::Relaxed),
            cpu_user_us: self.cpu_user_us.load(Ordering::Relaxed),
            stderr_lines_unwritten: self.stderr_lines_unwritten.load(Ordering::Relaxed),
        }
    }

    pub fn polls(&self) -> u64 {
        self.polls.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn fixture(sample: ProcessSample) -> Arc<Self> {
        let mut sampler = ProcessSampler::default();
        let cpu = (sample.cpu_sys_us, sample.cpu_user_us);
        sampler.publish(Some(sample.rss_bytes), Some(cpu), sample.stderr_lines_unwritten);
        sampler.board()
    }
}

/// Sole writer, held by the process supervisor, never by a cell or connection.
#[derive(Default)]
pub struct ProcessSampler {
    board: Arc<ProcessBoard>,
}

impl ProcessSampler {
    pub fn board(&self) -> Arc<ProcessBoard> {
        Arc::clone(&self.board)
    }

    /// Read the OS outside every cell, and the allocator nowhere: a thread that
    /// stopped inside it must not hold the supervisor, whose bound ends the node
    /// (ADR-0231 D3). The supervisor bounds the cadence.
    pub fn sample(&mut self) {
        let unwritten = inf_runtime::lines::unwritten();
        self.publish(inf_runtime::net::process_rss_bytes(), read_cpu(), unwritten);
    }

    fn publish(&mut self, rss: Option<u64>, cpu: Option<(u64, u64)>, unwritten: u64) {
        if let Some(rss) = rss {
            self.board.rss_bytes.store(rss, Ordering::Relaxed);
        }
        if let Some((sys, user)) = cpu {
            self.board.cpu_sys_us.store(sys, Ordering::Relaxed);
            self.board.cpu_user_us.store(user, Ordering::Relaxed);
        }
        self.board.stderr_lines_unwritten.store(unwritten, Ordering::Relaxed);
        let polls = self.board.polls.load(Ordering::Relaxed).saturating_add(1);
        self.board.polls.store(polls, Ordering::Relaxed);
    }
}

#[cfg(target_os = "linux")]
fn read_cpu() -> Option<(u64, u64)> {
    // One byte more than the record's most: the parser refuses a longer one.
    let mut buffer = [0; crate::limits::PROCESS_STAT_BYTES_MAX as usize + 1];
    stat::cpu_microseconds(inf_runtime::net::process_text("/proc/self/stat", &mut buffer)?)
}

#[cfg(not(target_os = "linux"))]
fn read_cpu() -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_is_zero_and_failed_reads_retain_the_last_success() {
        let mut sampler = ProcessSampler::default();
        let board = sampler.board();
        assert_eq!(board.read(), ProcessSample::default());
        assert_eq!(board.polls(), 0);
        sampler.publish(None, None, 0);
        assert_eq!(board.read(), ProcessSample::default());
        sampler.publish(Some(4096), Some((120_000, 340_000)), 7);
        let expected = ProcessSample {
            rss_bytes: 4096,
            cpu_sys_us: 120_000,
            cpu_user_us: 340_000,
            stderr_lines_unwritten: 7,
        };
        assert_eq!(board.read(), expected);
        // The count is the process's own and never fails to read: it falls too.
        sampler.publish(None, None, 0);
        assert_eq!(board.read(), ProcessSample { stderr_lines_unwritten: 0, ..expected });
        assert_eq!(board.polls(), 3);
    }
}
