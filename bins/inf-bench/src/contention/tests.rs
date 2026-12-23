use super::collect::{thread_time, threads};
use super::*;

const HARNESS: u32 = 100;
const SECOND: u64 = 1_000_000_000;

fn thread(pid: u32, parent: u32, command: &str, cpu: usize, ran_ns: u64) -> ThreadTime {
    ThreadTime { pid, parent, command: command.into(), kernel: false, cpu, ran_ns }
}

/// A window of 1 s: each `(thread id, thread, its run time in the window)`,
/// over the harness itself.
fn window(ran: &[(u32, ThreadTime, u64)]) -> Window {
    let harness = thread(HARNESS, 1, "inf-bench", 0, 5 * SECOND);
    let mut before = Threads::from([(HARNESS, harness.clone())]);
    let mut after = Threads::from([(HARNESS, harness)]);
    for (id, was, delta) in ran {
        before.insert(*id, was.clone());
        after.insert(*id, ThreadTime { ran_ns: was.ran_ns + delta, ..was.clone() });
    }
    Window { before, after, window_ns: SECOND, harness: HARNESS }
}

fn check(cores: MeasuredCores, window: Window) -> ProbeResult {
    ForeignLoad { cores, window: Reading::Value(window) }.check()
}

fn cells() -> MeasuredCores {
    MeasuredCores::Pinned(vec![4, 5, 6, 7])
}

/// The case the probe exists for: a server left on one cell's core at 4 % of
/// it. The mean over four cores would read 1 %.
#[test]
fn a_server_left_on_one_cells_core_is_refused_and_named() {
    let left = thread(900, 1, "infinityd", 5, 7 * SECOND);
    let ProbeResult::Fail(why) = check(cells(), window(&[(901, left, SECOND / 25)])) else {
        panic!("4 % of a cell's core is over the bound")
    };
    assert!(why.contains("others take 4.0 % of CPU 5"), "{why}");
    assert!(why.contains("infinityd (pid 900) 4.0 %"), "{why}");
}

#[test]
fn the_bound_itself_passes_and_threads_of_one_core_add() {
    let one = |id| (id, thread(id, 1, "a", 5, 0), SECOND / 100);
    assert_eq!(check(cells(), window(&[one(900), one(901)])), ProbeResult::Pass);
    let ProbeResult::Fail(why) = check(cells(), window(&[one(900), one(901), one(902)])) else {
        panic!("three threads of 1 % on one core")
    };
    assert!(why.contains("others take 3.0 %"), "{why}");
}

/// Another core's load, the harness's own node, and the kernel's threads are
/// not others on the measured cores.
#[test]
fn what_is_not_foreign_or_not_there_is_not_counted() {
    let elsewhere = (900, thread(900, 1, "rustc", 8, 0), SECOND);
    let node = (200, thread(200, HARNESS, "infinityd", 5, 0), SECOND);
    let under_it = (300, thread(300, 200, "sh", 5, 0), SECOND);
    let kernel = ThreadTime { kernel: true, ..thread(12, 2, "kworker/5:1", 5, 0) };
    let ran = [elsewhere, node, under_it, (12, kernel, SECOND)];
    assert_eq!(check(cells(), window(&ran)), ProbeResult::Pass);
}

/// A run time before the window is not the window's; a thread born in it is
/// charged whole, and so is one that took a dead thread's id.
#[test]
fn only_the_windows_time_is_read() {
    let old = (900, thread(900, 1, "old", 5, 60 * SECOND), 0);
    assert_eq!(check(cells(), window(std::slice::from_ref(&old))), ProbeResult::Pass);
    let mut born = window(&[]);
    born.after.insert(901, thread(901, 1, "rustc", 5, SECOND / 10));
    assert!(matches!(check(cells(), born), ProbeResult::Fail(_)));
    let mut reused = window(&[old]);
    reused.after.insert(900, thread(950, 1, "new", 5, SECOND / 10));
    assert!(matches!(check(cells(), reused), ProbeResult::Fail(_)));
}

/// A node that floats is judged by the mean of its mask.
#[test]
fn a_floating_node_is_judged_by_the_mean() {
    let floating = MeasuredCores::Floating((0..24).collect());
    let busy = |cores: u64| (900, thread(900, 1, "rustc", 5, 0), cores * SECOND / 4);
    assert_eq!(check(floating.clone(), window(&[busy(1)])), ProbeResult::Pass);
    let ProbeResult::Fail(why) = check(floating, window(&[busy(2)])) else {
        panic!("half a core of 24 is 2.08 %")
    };
    assert!(why.contains("2.1 % of the node's 24 CPUs"), "{why}");
}

/// The largest is named first, at most three of them.
#[test]
fn a_refusal_names_the_largest_first() {
    let of = |pid, name, parts| (pid, thread(pid, 1, name, 5, 0), SECOND / parts);
    let ran = [of(901, "one", 100), of(902, "ten", 10), of(903, "two", 50), of(904, "five", 20)];
    let ProbeResult::Fail(why) = check(cells(), window(&ran)) else { panic!("18 % of a core") };
    let named = "ten (pid 902) 10.0 %, five (pid 904) 5.0 %, two (pid 903) 2.0 % of one CPU";
    assert!(why.ends_with(named), "{why}");
}

/// The walk reads this process's threads by id, each once and with its run
/// time, and tells the kernel's own from the rest.
#[cfg(target_os = "linux")]
#[test]
fn the_walk_reads_this_processes_threads_and_the_kernels() {
    let harness = std::process::id();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let other = std::thread::spawn(move || wait.recv().is_err());
    let read = threads();
    drop(go);
    assert!(other.join().expect("the other thread"), "it outlived the walk");
    let own: Vec<_> = read.iter().filter(|(_, t)| t.pid == harness).collect();
    assert!(own.len() >= 2, "this thread and the other: {own:?}");
    assert!(own.iter().all(|(_, t)| !t.kernel) && own.iter().any(|(_, t)| t.ran_ns > 0), "{own:?}");
    assert!(read.contains_key(&harness), "keyed by thread id");
}

#[test]
fn no_core_and_no_window_are_skipped() {
    let empty = MeasuredCores::Floating(Vec::new());
    assert!(matches!(check(empty, window(&[])), ProbeResult::Skipped(_)));
    let unmoved = Window { window_ns: 0, ..window(&[]) };
    assert!(matches!(check(cells(), unmoved), ProbeResult::Skipped(_)));
}

#[test]
fn a_window_nobody_could_read_is_skipped() {
    let window = Reading::Unavailable("linux-only".into());
    let probe = ForeignLoad { cores: cells(), window };
    assert_eq!(probe.check(), ProbeResult::Skipped("linux-only".into()));
}

#[test]
fn a_threads_line_is_read_past_a_command_that_holds_parentheses() {
    let mut stat = String::from("901 (a) (b) c) R 77 900 900 0 -1 2097152");
    (10..=38).for_each(|field| stat.push_str(&format!(" {field}")));
    stat.push_str(" 23 0 0");
    let read = thread_time(900, &stat, "4500 12 3").expect("a thread's line");
    let want = ThreadTime { kernel: true, ..thread(900, 77, "a) (b) c", 23, 4500) };
    assert_eq!(read, want);
    let user = stat.replace("2097152", "4194304");
    assert_eq!(thread_time(900, &user, "4500 12 3").map(|t| t.kernel), Some(false));
    assert!(thread_time(900, "901 (a) R 77", "4500 12 3").is_none(), "a short line is no thread");
}

#[test]
fn the_measured_cores_are_the_pinned_cells_or_the_mask() {
    let of = |args: &[&str], cells| {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let flags = Flags::parse(&args, &[], &["pin-start", "pin-stride"]).expect("flags");
        MeasuredCores::of(&flags, cells)
    };
    assert_eq!(of(&["--pin-start", "4"], 4), Ok(cells()));
    let two = of(&["--pin-start", "4", "--pin-stride", "2"], 2);
    assert_eq!(two, Ok(MeasuredCores::Pinned(vec![4, 6])));
    let huge = usize::MAX.to_string();
    assert!(of(&["--pin-start", &huge], 2).is_err());
    assert!(matches!(of(&[], 4), Ok(MeasuredCores::Floating(_))));
}
