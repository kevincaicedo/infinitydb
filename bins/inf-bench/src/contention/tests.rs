use super::collect::{blind, ran_by_cpu, ran_in, thread};
use super::*;

const HARNESS: u32 = 100;
const SECOND: u64 = 1_000_000_000;

fn at(pid: u32, parent: u32, command: &str) -> Thread {
    let command = command.into();
    Thread { pid, parent, command, kernel: false, ran_ns: 7 * SECOND, bound: Vec::new() }
}

fn bound(pid: u32, parent: u32, command: &str, cpus: &[usize]) -> Thread {
    Thread { bound: cpus.to_vec(), ..at(pid, parent, command) }
}

/// A window of 1 s on 24 CPUs: each `(thread id, thread, its run time in the
/// window)`, over the harness, and no process that ended in it.
fn window(ran: &[(u32, Thread, u64)]) -> Window {
    let harness = at(HARNESS, 90, "inf-bench");
    let mut before = Threads::from([(HARNESS, harness.clone())]);
    let mut after = Threads::from([(HARNESS, harness)]);
    for (id, was, delta) in ran {
        before.insert(*id, was.clone());
        after.insert(*id, Thread { ran_ns: was.ran_ns + delta, ..was.clone() });
    }
    let ran_ns = ran.iter().map(|(_, _, delta)| delta).sum();
    Window { before, after, window_ns: SECOND, ran_ns, cpus: 24, harness: HARNESS }
}

/// A core is an even CPU and the odd one after it.
fn core(cpu: usize) -> Vec<usize> {
    vec![cpu & !1, cpu | 1]
}

fn probe(node: MeasuredNode, window: Window) -> ForeignLoad {
    let cells = match &node {
        MeasuredNode::Pinned(cpus) => cpus.clone(),
        MeasuredNode::Floating | MeasuredNode::Attached(_) => Vec::new(),
    };
    ForeignLoad { node, beside: beside(&cells, core), window: Reading::Value(window) }
}

#[test]
fn a_cells_core_is_every_cpu_that_shares_it() {
    let cpus = |cells: &[usize]| beside(cells, core).into_iter().collect::<Vec<_>>();
    assert_eq!(cpus(&[4, 6]), [(4, 4), (5, 4), (6, 6), (7, 6)]);
    assert_eq!(cpus(&[0, 1]), [(0, 0), (1, 1)], "each is a cell's own");
}

fn pinned() -> MeasuredNode {
    MeasuredNode::Pinned(vec![4, 6, 8, 10])
}

fn refusal(node: MeasuredNode, window: Window) -> String {
    match probe(node, window).check() {
        ProbeResult::Fail(why) => why,
        passed @ (ProbeResult::Pass | ProbeResult::Skipped(_)) => panic!("{passed:?}"),
    }
}

fn passes(node: MeasuredNode, window: Window) {
    assert_eq!(probe(node, window).check(), ProbeResult::Pass);
}

/// The case the probe exists for: a node an earlier leg left behind, bound to
/// the next one's CPUs. It idles in the window and wakes with the rows.
#[test]
fn an_idle_thread_bound_beside_a_cell_is_refused_and_named() {
    let left = [(900, at(900, 1, "infinityd"), 0), (901, bound(900, 1, "cell-1", &[6]), 0)];
    let why = refusal(pinned(), window(&left));
    assert_eq!(why, "infinityd (pid 900) is bound to CPU 6, a cell's own");
    let sibling = [(900, bound(900, 1, "stress", &[7, 16]), 0)];
    let why = refusal(pinned(), window(&sibling));
    assert_eq!(why, "stress (pid 900) is bound to CPU 7, a cell's sibling");
    passes(MeasuredNode::Floating, window(&sibling));
    let [node, cell] = left;
    let redis = (910, bound(910, 1, "redis", &[4]), 0);
    let both = refusal(pinned(), window(&[node, cell, redis]));
    let named = "infinityd (pid 900) is bound to CPU 6, a cell's own; \
                 redis (pid 910) is bound to CPU 4, a cell's own";
    assert_eq!(both, named);
}

/// Bound elsewhere, or bound beside a cell and ours, the kernel's, or waiting
/// for the harness it started.
#[test]
fn who_may_be_bound_is_not_refused() {
    let elsewhere = (900, bound(900, 1, "stress", &[0, 1, 16]), 0);
    let node = (200, bound(200, HARNESS, "infinityd", &[4]), SECOND);
    let under_it = (300, bound(300, 200, "sh", &[4]), SECOND);
    let kernel = (12, Thread { kernel: true, ..bound(12, 2, "kworker/4:1", &[4]) }, SECOND);
    let shell = (90, bound(90, 80, "bash", &[4, 5]), 0);
    let above = (80, bound(80, 1, "sshd", &[4, 5]), 0);
    passes(pinned(), window(&[elsewhere, node, under_it, kernel, shell, above]));
}

/// Half a CPU of the whole box, on whichever CPUs, and by however many.
#[test]
fn others_time_is_refused_over_half_a_cpu() {
    let of = |pid, ran_ns| (pid, at(pid, 1, "rustc"), ran_ns);
    passes(pinned(), window(&[of(900, SECOND / 4), of(901, SECOND / 4)]));
    let over = window(&[of(900, SECOND / 4), of(901, SECOND / 4), of(902, SECOND / 100)]);
    let why = refusal(pinned(), over.clone());
    assert!(why.starts_with("others took 0.51 of 24 CPUs: "), "{why}");
    assert!(why.ends_with("; the most is 0.5"), "{why}");
    assert_eq!(refusal(MeasuredNode::Floating, over), why);
}

/// A thread that is in neither read is in the CPUs' run time alone, less what
/// the harness, its node and the kernel ran.
#[test]
fn a_process_that_ended_in_the_window_is_counted() {
    let node = (200, at(200, HARNESS, "infinityd"), 2 * SECOND);
    let kernel = (12, Thread { kernel: true, ..at(12, 2, "kworker/4:1") }, SECOND);
    let ran = window(&[node, kernel, (900, at(900, 1, "bash"), SECOND / 10)]);
    passes(pinned(), ran.clone());
    let why = refusal(pinned(), Window { ran_ns: ran.ran_ns + SECOND, ..ran });
    let named = "others took 1.10 of 24 CPUs: bash (pid 900) 0.10, ended in it 1.00";
    assert!(why.starts_with(named), "{why}");
}

/// A node the run was told to drive is the run's, and only that one.
#[test]
fn an_attached_node_is_not_foreign() {
    let node = [(500, at(500, 1, "infinityd"), 4 * SECOND)];
    passes(MeasuredNode::Attached(500), window(&node));
    assert!(
        refusal(MeasuredNode::Attached(501), window(&node)).contains("infinityd (pid 500) 4.00")
    );
}

/// A run time before the window is not the window's; a thread born in it is
/// charged whole, and so is one that took a dead thread's id.
#[test]
fn only_the_windows_time_is_read() {
    let old = (900, at(900, 1, "old"), 0);
    passes(pinned(), window(std::slice::from_ref(&old)));
    let mut born = window(&[]);
    born.after.insert(901, at(901, 1, "rustc"));
    assert!(refusal(pinned(), born).contains("rustc (pid 901) 7.00"));
    let mut reused = window(&[old]);
    reused.after.insert(900, at(950, 1, "new"));
    assert!(refusal(pinned(), reused).contains("new (pid 950) 7.00"));
}

/// A pass says what it read, the largest first and at most three of them.
#[test]
fn a_pass_names_the_largest_first() {
    let of = |pid, name, parts| (pid, at(pid, 1, name), SECOND / parts);
    let ran = [of(901, "one", 100), of(902, "ten", 10), of(903, "two", 50), of(904, "five", 20)];
    let probe = probe(pinned(), window(&ran));
    let named = "others took 0.18 of 24 CPUs: ten (pid 902) 0.10, five (pid 904) 0.05, \
                 two (pid 903) 0.02";
    assert_eq!((probe.check(), probe.figure().as_deref()), (ProbeResult::Pass, Some(named)));
}

/// The walk reads this process's threads by id, each once and with its run
/// time, and tells the kernel's own from the rest.
#[cfg(target_os = "linux")]
#[test]
fn the_walk_reads_this_processes_threads_and_the_kernels() {
    let harness = std::process::id();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let (says, said) = std::sync::mpsc::channel();
    let other = std::thread::Builder::new().name("walked".into());
    let other = other.spawn(move || {
        says.send(std::fs::read_link("/proc/thread-self")).expect("the test waits");
        wait.recv().is_err()
    });
    let other = other.expect("a thread");
    let its_path = said.recv().expect("the other thread").expect("its link");
    let its_id = its_path.file_name().and_then(|id| id.to_str()?.parse().ok());
    let read = super::collect::threads(&[0]);
    drop(go);
    assert!(other.join().expect("the other thread"), "it outlived the walk");
    let own: Vec<_> = read.iter().filter(|(_, t)| t.pid == harness).collect();
    assert!(own.len() >= 2, "this thread and the other: {own:?}");
    assert!(own.iter().all(|(_, t)| !t.kernel) && own.iter().any(|(_, t)| t.ran_ns > 0), "{own:?}");
    assert!(read.contains_key(&harness), "keyed by thread id");
    let named = its_id.and_then(|id: u32| read.get(&id)).map(|t| t.command.as_str());
    assert_eq!(named, Some("walked"), "each under its own id");
}

#[test]
fn a_window_nobody_could_read_is_skipped() {
    let unmoved = Window { window_ns: 0, ..window(&[]) };
    assert!(matches!(probe(pinned(), unmoved).check(), ProbeResult::Skipped(_)));
    let window = Reading::Unavailable("linux-only".into());
    let unread = ForeignLoad { window, ..probe(pinned(), self::window(&[])) };
    assert_eq!(unread.check(), ProbeResult::Skipped("linux-only".into()));
    assert_eq!(unread.figure(), None);
}

/// A walk that saw this process alone would find nobody else on any box.
#[test]
fn a_walk_that_cannot_see_the_box_says_so() {
    let walk = |seen: &[(u32, u64)]| -> Threads {
        let thread = |&(pid, ran_ns): &(u32, u64)| (pid, Thread { ran_ns, ..at(pid, 0, "a") });
        seen.iter().map(thread).collect()
    };
    assert_eq!(blind(&walk(&[(1, 0), (HARNESS, 9)]), HARNESS), None);
    let hidden = blind(&walk(&[(HARNESS, 9)]), HARNESS);
    assert!(hidden.is_some_and(|why| why.contains("hides")), "{hidden:?}");
    let uncounted = blind(&walk(&[(1, 9), (HARNESS, 0)]), HARNESS);
    assert!(uncounted.is_some_and(|why| why.contains("schedstat")), "{uncounted:?}");
}

#[test]
fn a_threads_line_is_read_past_a_command_that_holds_parentheses() {
    let stat = "901 (a) (b) c) R 77 900 900 0 -1 2097152 9 9";
    let read = |stat: &str, allowed: &str| {
        let status = format!("Name:\ta\nCpus_allowed_list:\t{allowed}\nMems_allowed:\t1\n");
        thread(900, stat, "4500 12 3", &status, &[0, 1, 2, 3])
    };
    let want = Thread { kernel: true, ran_ns: 4500, ..at(900, 77, "a) (b) c") };
    assert_eq!(read(stat, "0-3"), Some(want.clone()));
    // A mask past the CPUs online is all of them; under them it binds.
    assert_eq!(read(stat, "0-31"), Some(want.clone()));
    assert_eq!(read(stat, "2-31"), Some(Thread { bound: vec![2, 3], ..want }));
    let user = stat.replace("2097152", "4194304");
    assert_eq!(read(&user, "0-3").map(|t| t.kernel), Some(false));
    assert_eq!(read("901 (a) R 77", "0-3"), None, "a short line is no thread");
    assert_eq!(read(&stat.replace(" R ", " Z "), "0-3"), None, "it ended");
}

/// The scheduler's count by CPU: a stretch that began before the window is cut
/// to it, and a CPU that came online inside it has no first count.
#[test]
fn the_cpus_run_time_is_the_windows() {
    let read = |cpu0: u64, more: &str| {
        let text = format!("version 17\ntimestamp 9\ncpu0 0 0 3 4 5 6 {cpu0} 8 9\n{more}");
        ran_by_cpu(&text).expect("each CPU's line")
    };
    let after = read(1_300, "domain0 MC 3 0 0\ncpu1 0 0 3 4 5 6 9000 8 9\n");
    assert_eq!(ran_in(&read(1_000, ""), &after, 500), 300);
    assert_eq!(ran_in(&read(1_000, "cpu1 0 0 3 4 5 6 1000 8 9\n"), &after, 500), 800);
    assert_eq!(ran_by_cpu("version 17\n"), None);
    assert_eq!(ran_by_cpu("cpu0 0 0 3\n"), None);
}

#[test]
fn a_node_is_bound_where_its_arguments_say() {
    let of = |args: &[&str], cells| MeasuredNode::of_args(args, cells);
    assert_eq!(of(&["--data-dir", "/d", "--pin-start", "4"], 4), Ok(pinned()));
    let apart = of(&["--pin-stride", "1", "--pin-start", "0"], 2);
    assert_eq!(apart, Ok(MeasuredNode::Pinned(vec![0, 1])));
    assert_eq!(of(&["--data-dir", "/d"], 4), Ok(MeasuredNode::Floating));
    let huge = usize::MAX.to_string();
    assert!(of(&["--pin-start", &huge], 2).is_err_and(|why| why.contains("overflows")));
    assert!(of(&["--pin-start", "four"], 2).is_err_and(|why| why.contains("--pin-start `four`")));
    let args: Vec<String> = ["--pin-start", "2", "--pin-stride", "3"].map(String::from).into();
    let flags = Flags::parse(&args, &[], &["pin-start", "pin-stride"]).expect("flags");
    assert_eq!(MeasuredNode::of(&flags, 2), Ok(MeasuredNode::Pinned(vec![2, 5])));
}
