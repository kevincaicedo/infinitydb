//! Who else runs on the box a gate is about to measure. Two rules over one
//! window, each a refusal:
//!
//! - **Bound beside a cell.** A thread that may not run on every CPU, and may
//!   on one a pinned cell takes or on that CPU's hyperthread sibling. Neither
//!   can leave the other, so its presence refuses however little it ran: a
//!   pinned node that an earlier leg left behind idles now and wakes later.
//! - **Time.** Everything else on the box ran over [`OTHERS_CPUS_MAX`], on any
//!   CPU. No time is charged to one core: `/proc` names only the CPU a thread
//!   ran on last, and a thread free to move leaves a core that a cell keeps
//!   busy.
//!
//! Others are all but the harness, the nodes it started, a node it was told
//! to drive, and the kernel: its threads, whose work after a row is mostly
//! the row's own writeback, and interrupts. A load that comes and goes
//! between the reading before the rows and the one after them is not seen.

use crate::cli::Flags;
use crate::envcheck::{Probe, ProbeResult, Reading};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// The most CPUs' time others may take. One thread that never rests takes 1;
/// a desktop session at work took 0.2, and 0.4 at most in 25 windows.
/// Crossing it fails `env-check`, and fails a report whose rows ran.
pub const OTHERS_CPUS_MAX: f64 = 0.5;
/// One read's window: a burst of a second stays under the bound.
pub const WINDOW: Duration = Duration::from_secs(3);
/// The distance between two cells' CPUs where a campaign names none. Every
/// node is given it, so the CPUs judged are the CPUs taken.
pub const PIN_STRIDE: usize = 2;
/// Processes named in a line, the largest first.
const NAMED_MAX: usize = 3;

/// The node a run measures, by what its cells may do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeasuredNode {
    /// Cell `i` is bound to the `i`th CPU.
    Pinned(Vec<usize>),
    /// Its cells run where the scheduler puts them.
    Floating,
    /// A node another program started, by its process: it is not judged as
    /// foreign, and where its cells are bound is not known here.
    Attached(u32),
}

impl MeasuredNode {
    /// The node `--pin-start` and `--pin-stride` of `flags` place.
    pub fn of(flags: &Flags, cells: u16) -> Result<MeasuredNode, String> {
        let pins = ["pin-start", "pin-stride"]
            .iter()
            .filter_map(|name| Some([format!("--{name}"), flags.get(name)?.to_owned()]));
        let args: Vec<String> = pins.flatten().collect();
        MeasuredNode::of_args(&args.iter().map(String::as_str).collect::<Vec<_>>(), cells)
    }

    /// The node of `cells` that `args` start: `--pin-start` binds cell `i` to
    /// `pin-start + i × pin-stride`, and without it a node floats.
    pub fn of_args(args: &[&str], cells: u16) -> Result<MeasuredNode, String> {
        let number = |flag: &str| {
            let raw = args.iter().skip_while(|arg| **arg != flag).nth(1);
            raw.map(|raw| raw.parse::<usize>().map_err(|e| format!("{flag} `{raw}`: {e}")))
                .transpose()
        };
        let Some(start) = number("--pin-start")? else { return Ok(MeasuredNode::Floating) };
        let stride = number("--pin-stride")?.unwrap_or(PIN_STRIDE);
        (0..usize::from(cells))
            .map(|cell| cell.checked_mul(stride)?.checked_add(start))
            .collect::<Option<Vec<usize>>>()
            .map(MeasuredNode::Pinned)
            .ok_or_else(|| "--pin-start/--pin-stride: a cell's CPU overflows".into())
    }
}

/// One thread at a read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    pub pid: u32,
    pub parent: u32,
    pub command: String,
    pub kernel: bool,
    pub ran_ns: u64,
    /// The CPUs it may run on where it may not run on all; else empty.
    pub bound: Vec<usize>,
}

/// Every thread of the box at one read, by thread id.
pub type Threads = BTreeMap<u32, Thread>;

/// Two reads, `window_ns` apart, on behalf of process `harness`.
#[derive(Debug, Clone)]
pub struct Window {
    pub before: Threads,
    pub after: Threads,
    pub window_ns: u64,
    /// What all threads ran, by the scheduler's count of each CPU: a process
    /// that ended between the two reads is in it alone.
    pub ran_ns: u64,
    pub cpus: usize,
    pub harness: u32,
}

impl Window {
    /// The parent of each process at the second read.
    fn parents(&self) -> BTreeMap<u32, u32> {
        self.after.values().map(|thread| (thread.pid, thread.parent)).collect()
    }

    /// The process `thread` belongs to, by its first thread's name.
    fn process<'w>(&'w self, thread: &'w Thread) -> &'w str {
        &self.after.get(&thread.pid).unwrap_or(thread).command
    }

    /// What `thread` ran in the window. One absent from the first read, or
    /// whose id another process held there, began inside it.
    fn ran_ns(&self, id: u32, thread: &Thread) -> u64 {
        let earlier = self.before.get(&id).filter(|was| was.pid == thread.pid);
        thread.ran_ns.saturating_sub(earlier.map_or(0, |was| was.ran_ns))
    }
}

/// `pid` and the processes above it, no more than there are.
fn line_of(parents: &BTreeMap<u32, u32>, pid: u32) -> impl Iterator<Item = u32> {
    std::iter::successors(Some(pid), |at| parents.get(at).copied()).take(parents.len() + 1)
}

/// The cell's CPU by each CPU of its core, `core` naming a CPU's siblings. A
/// cell's own CPU is named so, also where it is another cell's sibling.
fn beside(cells: &[usize], core: impl Fn(usize) -> Vec<usize>) -> BTreeMap<usize, usize> {
    let siblings = cells.iter().flat_map(|&cell| core(cell).into_iter().map(move |c| (c, cell)));
    siblings.chain(cells.iter().map(|&cell| (cell, cell))).collect()
}

/// No other thread is bound beside a cell, and others' time is at most
/// [`OTHERS_CPUS_MAX`].
pub struct ForeignLoad {
    pub node: MeasuredNode,
    /// A cell's CPU, by each CPU of its core.
    pub beside: BTreeMap<usize, usize>,
    pub window: Reading<Window>,
}

/// What everything else did in a window.
#[derive(Default)]
struct Others<'w> {
    /// A process's command and run time, the largest first.
    by_process: Vec<(u32, &'w str, u64)>,
    /// All they ran, and what of it the processes that ended ran.
    total_ns: u64,
    ended_ns: u64,
    /// A process bound beside a cell, once, with the CPU.
    bound: BTreeMap<u32, (&'w str, usize)>,
}

impl ForeignLoad {
    fn others<'w>(&self, window: &'w Window) -> Others<'w> {
        let attached = match self.node {
            MeasuredNode::Attached(pid) => Some(pid),
            MeasuredNode::Pinned(_) | MeasuredNode::Floating => None,
        };
        let parents = window.parents();
        let is_root = |pid| pid == window.harness || Some(pid) == attached;
        let ours: BTreeSet<u32> =
            parents.keys().copied().filter(|&pid| line_of(&parents, pid).any(is_root)).collect();
        // What started the harness waits for it, bound where the harness is.
        let above: BTreeSet<u32> = line_of(&parents, window.harness).collect();

        let mut others = Others::default();
        let mut by_process: BTreeMap<u32, (&str, u64)> = BTreeMap::new();
        let (mut others_ns, mut not_others_ns) = (0, 0);
        for (&id, thread) in &window.after {
            let ran_ns = window.ran_ns(id, thread);
            if thread.kernel || ours.contains(&thread.pid) {
                not_others_ns += ran_ns;
                continue;
            }
            others_ns += ran_ns;
            let name = window.process(thread);
            by_process.entry(thread.pid).or_insert((name, 0)).1 += ran_ns;
            let beside = thread.bound.iter().find(|&cpu| self.beside.contains_key(cpu));
            if let Some(&cpu) = beside.filter(|_| !above.contains(&thread.pid)) {
                others.bound.entry(thread.pid).or_insert((name, cpu));
            }
        }
        others.total_ns = window.ran_ns.saturating_sub(not_others_ns).max(others_ns);
        others.ended_ns = others.total_ns - others_ns;
        others.by_process =
            by_process.into_iter().map(|(pid, (name, ns))| (pid, name, ns)).collect();
        others.by_process.sort_by_key(|&(_, _, ns)| std::cmp::Reverse(ns));
        others
    }

    /// The window, or why there is none to judge.
    fn window(&self) -> Result<&Window, String> {
        match &self.window {
            Reading::Unavailable(why) => Err(why.clone()),
            Reading::Value(window) if window.window_ns == 0 => Err("no window".into()),
            Reading::Value(window) => Ok(window),
        }
    }
}

/// `others took 0.21 of 24 CPUs: ghostty (pid 8471) 0.09, …`.
fn time_line(others: &Others<'_>, window: &Window) -> String {
    let cpus = |ns: u64| ns as f64 / window.window_ns as f64;
    let ended = (others.ended_ns > 0).then(|| format!("ended in it {:.2}", cpus(others.ended_ns)));
    let named: Vec<String> = others
        .by_process
        .iter()
        .take(NAMED_MAX)
        .map(|(pid, command, ns)| format!("{command} (pid {pid}) {:.2}", cpus(*ns)))
        .chain(ended)
        .collect();
    format!(
        "others took {:.2} of {} CPUs: {}",
        cpus(others.total_ns),
        window.cpus,
        named.join(", ")
    )
}

impl Probe for ForeignLoad {
    fn name(&self) -> &'static str {
        "foreign-load"
    }

    fn check(&self) -> ProbeResult {
        let window = match self.window() {
            Ok(window) => window,
            Err(why) => return ProbeResult::Skipped(why),
        };
        let others = self.others(window);
        let mut faults: Vec<String> = others
            .bound
            .iter()
            .map(|(pid, (command, cpu))| {
                let cell = self.beside[cpu];
                let whose = if cell == *cpu { "a cell's own" } else { "a cell's sibling" };
                format!("{command} (pid {pid}) is bound to CPU {cpu}, {whose}")
            })
            .collect();
        if others.total_ns as f64 / window.window_ns as f64 > OTHERS_CPUS_MAX {
            faults.push(format!("{}; the most is {OTHERS_CPUS_MAX}", time_line(&others, window)));
        }
        if faults.is_empty() { ProbeResult::Pass } else { ProbeResult::Fail(faults.join("; ")) }
    }

    fn figure(&self) -> Option<String> {
        self.window().ok().map(|window| time_line(&self.others(window), window))
    }
}

/// The `/proc` readings behind [`ForeignLoad`].
pub mod collect {
    use super::{ForeignLoad, MeasuredNode, Thread, Threads, WINDOW, Window, beside};
    use crate::envcheck::Reading;
    use crate::forkcost::{parse_cpu_list, thread_siblings};
    use std::collections::BTreeMap;
    use std::fs;
    use std::time::Instant;

    /// `PF_KTHREAD` of `include/linux/sched.h`, in `stat`'s ninth field.
    const PF_KTHREAD: u64 = 0x0020_0000;
    const ONLINE: &str = "/sys/devices/system/cpu/online";
    const SCHEDSTAT: &str = "/proc/schedstat";

    /// The probe over one window that starts now.
    pub fn foreign_load(node: MeasuredNode) -> ForeignLoad {
        let cells = match &node {
            MeasuredNode::Pinned(cpus) => cpus.as_slice(),
            MeasuredNode::Floating | MeasuredNode::Attached(_) => &[],
        };
        // A host that names no siblings has none to share a core with.
        let core = |cpu: usize| thread_siblings(cpu).unwrap_or_else(|_| vec![cpu]);
        ForeignLoad {
            beside: beside(cells, core),
            node,
            window: window().map_or_else(Reading::Unavailable, Reading::Value),
        }
    }

    fn window() -> Result<Window, String> {
        if !cfg!(target_os = "linux") {
            return Err(format!("linux-only probe (this host: {})", std::env::consts::OS));
        }
        let harness = std::process::id();
        let online = read(ONLINE).and_then(|list| parse_cpu_list(list.trim()))?;
        let ran = || ran_by_cpu(&read(SCHEDSTAT)?).ok_or(format!("{SCHEDSTAT}: no CPU's run time"));
        let before = threads(&online);
        let (ran_before, start) = (ran()?, Instant::now());
        std::thread::sleep(WINDOW);
        let (ran_after, window_ns) = (ran()?, start.elapsed().as_nanos() as u64);
        let after = threads(&online);
        if let Some(why) = blind(&after, harness) {
            return Err(why.into());
        }
        let cpus = online.len();
        let ran_ns = ran_in(&ran_before, &ran_after, window_ns);
        Ok(Window { before, after, window_ns, ran_ns, cpus, harness })
    }

    /// Why a walk could not see the box: a kernel that keeps no run time, or a
    /// `/proc` that shows a user its own processes alone, process 1 not among
    /// them.
    pub(super) fn blind(walk: &Threads, harness: u32) -> Option<&'static str> {
        if !walk.values().any(|thread| thread.pid == harness && thread.ran_ns > 0) {
            return Some("/proc/<pid>/task/<tid>/schedstat gives no run time");
        }
        (!walk.contains_key(&1)).then_some("/proc hides other users' processes")
    }

    /// Each CPU's time running threads, by [`SCHEDSTAT`]: the seventh value of
    /// its `cpu<n>` line. `/proc/stat` samples its busy columns, and by its
    /// idle ones a box read up to 0.8 CPUs busier than its threads ran.
    pub(super) fn ran_by_cpu(schedstat: &str) -> Option<BTreeMap<String, u64>> {
        let cpu = |line: &str| {
            let mut values = line.split_whitespace();
            Some((values.next()?.to_owned(), values.nth(6)?.parse().ok()?))
        };
        let lines = schedstat.lines().filter(|line| line.starts_with("cpu"));
        lines.map(cpu).collect::<Option<BTreeMap<_, _>>>().filter(|by_cpu| !by_cpu.is_empty())
    }

    /// The window's run time over all CPUs. A thread's whole stretch is
    /// counted as it leaves its CPU, so one longer than the window is cut.
    pub(super) fn ran_in(
        before: &BTreeMap<String, u64>,
        after: &BTreeMap<String, u64>,
        window_ns: u64,
    ) -> u64 {
        let ran = |(cpu, ns): (&String, &u64)| ns.saturating_sub(*before.get(cpu)?).into();
        after.iter().filter_map(ran).map(|ns: u64| ns.min(window_ns)).sum()
    }

    fn read(path: &str) -> Result<String, String> {
        fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))
    }

    /// Every thread `/proc` shows; one that ends during the walk is left out.
    pub(super) fn threads(online: &[usize]) -> Threads {
        let mut threads = Threads::new();
        for pid in numbered("/proc") {
            for id in numbered(&format!("/proc/{pid}/task")) {
                let read = |file: &str| fs::read_to_string(format!("/proc/{pid}/task/{id}/{file}"));
                let files = (read("stat"), read("schedstat"), read("status"));
                let (Ok(stat), Ok(schedstat), Ok(status)) = files else { continue };
                if let Some(thread) = thread(pid, &stat, &schedstat, &status, online) {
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
    /// the fields are counted from the last one that closes. None for a line
    /// cut short and for a thread that ended and waits for its parent.
    pub(super) fn thread(
        pid: u32,
        stat: &str,
        schedstat: &str,
        status: &str,
        online: &[usize],
    ) -> Option<Thread> {
        let (head, tail) = stat.rsplit_once(')')?;
        let command = head.split_once('(')?.1.to_owned();
        // `fields[0]` is the state, `stat`'s third field.
        let fields: Vec<&str> = tail.split_whitespace().collect();
        if matches!(*fields.first()?, "Z" | "X") {
            return None;
        }
        let allowed = status.lines().find_map(|l| l.strip_prefix("Cpus_allowed_list:"))?;
        let allowed = parse_cpu_list(allowed.trim()).ok()?;
        let mut bound = online.to_vec();
        bound.retain(|cpu| allowed.contains(cpu));
        if bound.len() == online.len() {
            bound.clear();
        }
        Some(Thread {
            pid,
            parent: fields.get(1)?.parse().ok()?,
            command,
            kernel: fields.get(6)?.parse::<u64>().ok()? & PF_KTHREAD != 0,
            ran_ns: schedstat.split_whitespace().next()?.parse().ok()?,
            bound,
        })
    }
}

#[cfg(test)]
mod tests;
