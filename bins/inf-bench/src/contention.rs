//! Who else runs on the cores a gate is about to measure: the share of their
//! time that threads outside this harness take, read over one window from
//! each thread's own run time. A server left behind by an earlier leg takes
//! about 4 % of one core for as long as it lives, which no static property of
//! the box shows and a tail row reads as the engine's.
//!
//! Not counted: the harness, the nodes it started and their threads; kernel
//! threads, whose work after a row is mostly the row's own writeback; and a
//! thread that starts and ends between two reads.

use crate::cli::Flags;
use crate::envcheck::{Probe, ProbeResult, Reading};
use std::collections::BTreeMap;
use std::time::Duration;

/// The most of the measured cores' time that others may take, percent. Half
/// of what one abandoned four-cell server takes of the core it parks on.
/// Crossing it fails `env-check`, and fails a report whose rows ran.
pub const FOREIGN_SHARE_PCT_MAX: f64 = 2.0;
/// One read's window: long enough that a burst of 50 ms stays under the bound.
pub const WINDOW: Duration = Duration::from_secs(3);
/// Processes named in a refusal, the largest first.
const NAMED_MAX: usize = 3;

/// The cores a run measures, and so what others' time there is weighed by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeasuredCores {
    /// Cells pinned one a core: each is judged alone, since a cell cannot
    /// leave a core another thread takes.
    Pinned(Vec<usize>),
    /// A node that floats over the harness's affinity mask: judged by the
    /// mean over it, since the scheduler moves work to a free core.
    Floating(Vec<usize>),
}

impl MeasuredCores {
    /// The cores of a node of `cells` booted by `flags`: `--pin-start` places
    /// cell `i` at `pin-start + i × pin-stride`, and without it a node
    /// inherits this process's mask.
    pub fn of(flags: &Flags, cells: u16) -> Result<MeasuredCores, String> {
        if flags.get("pin-start").is_none() {
            return Ok(MeasuredCores::Floating(collect::own_mask()));
        }
        let start = flags.usize_or("pin-start", 0)?;
        MeasuredCores::pinned(start, flags.usize_or("pin-stride", 1)?, cells)
    }

    /// `cells` pinned one a core from `start`, `stride` apart.
    pub fn pinned(start: usize, stride: usize, cells: u16) -> Result<MeasuredCores, String> {
        (0..usize::from(cells))
            .map(|cell| cell.checked_mul(stride)?.checked_add(start))
            .collect::<Option<Vec<usize>>>()
            .map(MeasuredCores::Pinned)
            .ok_or_else(|| "--pin-start/--pin-stride: a cell's CPU overflows".into())
    }

    fn cpus(&self) -> &[usize] {
        match self {
            MeasuredCores::Pinned(cpus) | MeasuredCores::Floating(cpus) => cpus,
        }
    }
}

/// One thread's run time at a read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadTime {
    pub pid: u32,
    pub parent: u32,
    pub command: String,
    pub kernel: bool,
    /// The CPU it last ran on.
    pub cpu: usize,
    pub ran_ns: u64,
}

/// Every thread of the box at one read, by thread id.
pub type Threads = BTreeMap<u32, ThreadTime>;

/// Two reads, `window_ns` apart, on behalf of process `harness`.
#[derive(Debug, Clone)]
pub struct Window {
    pub before: Threads,
    pub after: Threads,
    pub window_ns: u64,
    pub harness: u32,
}

impl Window {
    /// Whether `pid` is the harness or a process under it, by the parents of
    /// the second read. The walk is bounded by the processes it can visit.
    fn is_ours(&self, pid: u32) -> bool {
        let parents: BTreeMap<u32, u32> = self.after.values().map(|t| (t.pid, t.parent)).collect();
        let mut at = pid;
        for _ in 0..=parents.len() {
            if at == self.harness {
                return true;
            }
            match parents.get(&at) {
                Some(&parent) => at = parent,
                None => return false,
            }
        }
        false
    }

    /// What each foreign thread ran in the window, on the CPU it ran on last.
    /// A thread absent from the first read started inside the window, so all
    /// it ran was in it.
    fn foreign(&self) -> impl Iterator<Item = (&ThreadTime, u64)> {
        self.after.iter().filter(|(_, t)| !t.kernel && !self.is_ours(t.pid)).map(|(id, t)| {
            let earlier = self.before.get(id).filter(|was| was.pid == t.pid);
            (t, t.ran_ns.saturating_sub(earlier.map_or(0, |was| was.ran_ns)))
        })
    }
}

/// Others on the measured cores take at most [`FOREIGN_SHARE_PCT_MAX`].
pub struct ForeignLoad {
    pub cores: MeasuredCores,
    pub window: Reading<Window>,
}

impl Probe for ForeignLoad {
    fn name(&self) -> &'static str {
        "foreign-load"
    }
    fn check(&self) -> ProbeResult {
        match &self.window {
            Reading::Unavailable(why) => ProbeResult::Skipped(why.clone()),
            Reading::Value(window) => judge(&self.cores, window),
        }
    }
}

fn judge(cores: &MeasuredCores, window: &Window) -> ProbeResult {
    let mut by_cpu: BTreeMap<usize, u64> = cores.cpus().iter().map(|&cpu| (cpu, 0)).collect();
    if by_cpu.is_empty() || window.window_ns == 0 {
        return ProbeResult::Skipped("no measured core, or no window".into());
    }
    let mut by_process: BTreeMap<(u32, &str), u64> = BTreeMap::new();
    for (thread, ran_ns) in window.foreign() {
        if let Some(core) = by_cpu.get_mut(&thread.cpu) {
            *core += ran_ns;
            *by_process.entry((thread.pid, &thread.command)).or_default() += ran_ns;
        }
    }
    let percent = |ns: u64| ns as f64 * 100.0 / window.window_ns as f64;
    let (share, place) = match cores {
        MeasuredCores::Pinned(_) => {
            let (cpu, ns) = by_cpu.iter().max_by_key(|(_, ns)| **ns).expect("a core, above");
            (percent(*ns), format!("CPU {cpu}, a cell's own"))
        }
        MeasuredCores::Floating(_) => {
            let mean = percent(by_cpu.values().sum()) / by_cpu.len() as f64;
            (mean, format!("the node's {} CPUs", by_cpu.len()))
        }
    };
    if share <= FOREIGN_SHARE_PCT_MAX {
        return ProbeResult::Pass;
    }
    let mut named: Vec<_> = by_process.into_iter().collect();
    named.sort_by_key(|&(_, ns)| std::cmp::Reverse(ns));
    let named: Vec<String> = named
        .iter()
        .take(NAMED_MAX)
        .map(|((pid, command), ns)| format!("{command} (pid {pid}) {:.1} %", percent(*ns)))
        .collect();
    ProbeResult::Fail(format!(
        "others take {share:.1} % of {place}, over {FOREIGN_SHARE_PCT_MAX} %: {} of one CPU",
        named.join(", ")
    ))
}

/// The `/proc` readings behind [`ForeignLoad`].
pub mod collect {
    use super::{ForeignLoad, MeasuredCores, ThreadTime, Threads, WINDOW, Window};
    use crate::envcheck::Reading;
    use std::fs;
    use std::time::Instant;

    /// `PF_KTHREAD` of `include/linux/sched.h`, in `stat`'s ninth field.
    const PF_KTHREAD: u64 = 0x0020_0000;

    /// The probe over one window that starts now.
    pub fn foreign_load(cores: MeasuredCores) -> ForeignLoad {
        ForeignLoad { cores, window: window() }
    }

    fn window() -> Reading<Window> {
        if !cfg!(target_os = "linux") {
            let host = std::env::consts::OS;
            return Reading::Unavailable(format!("linux-only probe (this host: {host})"));
        }
        let harness = std::process::id();
        let (start, before) = (Instant::now(), threads());
        std::thread::sleep(WINDOW);
        let after = threads();
        let window_ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        if !after.values().any(|t| t.pid == harness && t.ran_ns > 0) {
            return Reading::Unavailable("/proc/<pid>/schedstat gives no run time".into());
        }
        Reading::Value(Window { before, after, window_ns, harness })
    }

    /// Every thread `/proc` shows; one that ends during the walk is left out.
    pub(super) fn threads() -> Threads {
        let mut threads = Threads::new();
        for pid in numbered("/proc") {
            for id in numbered(&format!("/proc/{pid}/task")) {
                let read = |file: &str| fs::read_to_string(format!("/proc/{pid}/task/{id}/{file}"));
                let (Ok(stat), Ok(schedstat)) = (read("stat"), read("schedstat")) else { continue };
                if let Some(thread) = thread_time(pid, &stat, &schedstat) {
                    threads.insert(id, thread);
                }
            }
        }
        threads
    }

    /// `dir`'s entries that are a process or thread id.
    fn numbered(dir: &str) -> Vec<u32> {
        let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
        entries.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
    }

    /// `stat` holds the command in parentheses, which may hold any byte, so
    /// the fields are counted from the last one that closes.
    pub(super) fn thread_time(pid: u32, stat: &str, schedstat: &str) -> Option<ThreadTime> {
        let (head, tail) = stat.rsplit_once(')')?;
        let command = head.split_once('(')?.1.to_owned();
        // `fields[0]` is the state, `stat`'s third field.
        let fields: Vec<&str> = tail.split_whitespace().collect();
        Some(ThreadTime {
            pid,
            parent: fields.get(1)?.parse().ok()?,
            command,
            kernel: fields.get(6)?.parse::<u64>().ok()? & PF_KTHREAD != 0,
            cpu: fields.get(36)?.parse().ok()?,
            ran_ns: schedstat.split_whitespace().next()?.parse().ok()?,
        })
    }

    /// The CPUs this process may run on; none where the host has no `/proc`.
    pub fn own_mask() -> Vec<usize> {
        fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                let list = status.lines().find_map(|l| l.strip_prefix("Cpus_allowed_list:"))?;
                crate::forkcost::parse_cpu_list(list.trim()).ok()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests;
