use super::*;

/// A stat line whose fields after the comm are numbered from the state
/// (index 0): every field is its own index, except the ones a test sets.
fn stat_line(comm: &str, state: &str, utime: u64, stime: u64, start: u64) -> String {
    stat_raw(comm, state, &utime.to_string(), &stime.to_string(), &start.to_string())
}

fn stat_raw(comm: &str, state: &str, utime: &str, stime: &str, start: &str) -> String {
    let mut fields: Vec<String> = (0..=STAT_START_INDEX + 5).map(|i| i.to_string()).collect();
    fields[0] = state.to_string();
    fields[STAT_UTIME_INDEX] = utime.to_string();
    fields[STAT_STIME_INDEX] = stime.to_string();
    fields[STAT_START_INDEX] = start.to_string();
    format!("4242 ({comm}) {}\n", fields.join(" "))
}

#[test]
fn stat_parses_after_the_last_paren() {
    let stat = parse_stat(&stat_line("a) b", "S", 7, 5, 99)).expect("parses");
    assert_eq!(stat, Stat { cpu_ticks: 12, start_ticks: 99 });
}

#[test]
fn stat_refuses_exited_truncated_and_garbled_text() {
    assert_eq!(parse_stat(&stat_line("x", "Z", 1, 1, 1)), Err(ProcReadError::Exited));
    assert_eq!(parse_stat(&stat_line("x", "X", 1, 1, 1)), Err(ProcReadError::Exited));
    let line = stat_line("x", "R", 1, 1, 1);
    let cut: String =
        line.split_whitespace().take(2 + STAT_START_INDEX).collect::<Vec<_>>().join(" ");
    assert_eq!(parse_stat(&cut), Err(ProcReadError::Truncated), "ends before starttime");
    assert_eq!(parse_stat("4242 (x) "), Err(ProcReadError::Truncated), "no state");
    assert_eq!(parse_stat("no comm at all"), Err(ProcReadError::Unparsable("comm")));
    let garbled = stat_raw("x", "R", "eleven", "1", "1");
    assert_eq!(parse_stat(&garbled), Err(ProcReadError::Unparsable("utime")));
    let no_start = stat_raw("x", "R", "1", "1", "-1");
    assert_eq!(parse_stat(&no_start), Err(ProcReadError::Unparsable("starttime")));
    let overflow = stat_line("x", "R", u64::MAX, 1, 1);
    assert_eq!(parse_stat(&overflow), Err(ProcReadError::Unparsable("utime+stime")));
}

#[test]
fn a_moved_starttime_is_another_process() {
    let stat = Stat { cpu_ticks: 0, start_ticks: 10 };
    assert_eq!(check_identity(&stat, None), Ok(()));
    assert_eq!(check_identity(&stat, Some(10)), Ok(()));
    assert_eq!(
        check_identity(&stat, Some(9)),
        Err(ProcReadError::ProcessReplaced { expected_start_ticks: 9, found_start_ticks: 10 })
    );
}

#[test]
fn status_needs_rss_file_and_pin_and_reads_a_zombie_as_exited() {
    let live = "Name:\tinfinityd\nState:\tS (sleeping)\nVmPin:\t  130816 kB\nVmRSS:\t   83212 kB\n\
                RssAnon:\t   77792 kB\nRssFile:\t    5420 kB\nRssShmem:\t       0 kB\n";
    assert_eq!(
        parse_status(live),
        Ok(Status {
            rss_bytes: 83_212 * 1024,
            file_bytes: 5_420 * 1024,
            pinned_bytes: 130_816 * 1024
        })
    );
    let zombie = "Name:\ttrue\nState:\tZ (zombie)\nThreads:\t1\n";
    assert_eq!(parse_status(zombie), Err(ProcReadError::Exited));
    let no_rss = "State:\tS (sleeping)\nVmPin:\t0 kB\n";
    assert_eq!(parse_status(no_rss), Err(ProcReadError::Unparsable("VmRSS")));
    let no_file = "State:\tS (sleeping)\nVmRSS:\t1 kB\nVmPin:\t0 kB\n";
    assert_eq!(parse_status(no_file), Err(ProcReadError::Unparsable("RssFile")));
    let part_over_whole = "State:\tS (sleeping)\nVmRSS:\t1 kB\nRssFile:\t2 kB\nVmPin:\t0 kB\n";
    assert_eq!(parse_status(part_over_whole), Err(ProcReadError::Unparsable("RssFile")));
    let no_pin = "State:\tS (sleeping)\nVmRSS:\t1 kB\nRssFile:\t1 kB\n";
    assert_eq!(parse_status(no_pin), Err(ProcReadError::Unparsable("VmPin")));
    let bad = "State:\tS (sleeping)\nVmRSS:\tlots kB\nVmPin:\t0 kB\n";
    assert_eq!(parse_status(bad), Err(ProcReadError::Unparsable("VmRSS")));
    let unit = "State:\tS (sleeping)\nVmRSS:\t1 MB\nVmPin:\t0 kB\n";
    assert_eq!(parse_status(unit), Err(ProcReadError::Unparsable("VmRSS")));
    let huge = format!("State:\tS\nVmRSS:\t{} kB\nVmPin:\t0 kB\n", u64::MAX);
    assert_eq!(parse_status(&huge), Err(ProcReadError::Unparsable("VmRSS")));
}

#[test]
fn io_needs_read_bytes() {
    assert_eq!(parse_io_read_bytes("rchar: 1\nread_bytes: 4096\n"), Ok(4096));
    assert_eq!(
        parse_io_read_bytes("rchar: 1\nwrite_bytes: 0\n"),
        Err(ProcReadError::Unparsable("read_bytes"))
    );
}

#[test]
fn a_file_over_the_bound_is_truncated_not_a_prefix() {
    let dir = std::env::temp_dir().join(format!("inf-bench-proc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let path = dir.join("big");
    let at_bound = usize::try_from(PROC_READ_BYTES_MAX).expect("bound fits usize");
    std::fs::write(&path, vec![b'a'; at_bound]).expect("fixture");
    assert_eq!(read_bounded_path(&path).map(|t| t.len()), Ok(at_bound), "the bound itself reads");
    std::fs::write(&path, vec![b'a'; at_bound + 1]).expect("fixture");
    assert_eq!(read_bounded_path(&path), Err(ProcReadError::Truncated));
    assert_eq!(read_bounded_path(&dir.join("absent")), Err(ProcReadError::Missing));
    std::fs::remove_dir_all(&dir).expect("fixture cleanup");
}

#[test]
#[cfg(target_os = "linux")]
fn this_process_reads_and_keeps_its_identity() {
    let pid = std::process::id();
    let first = read_proc(pid, None).expect("self read");
    assert!(first.rss_bytes() > 0, "a live process has resident pages");
    let again = read_proc(pid, Some(first.start_ticks())).expect("same process");
    assert_eq!(again.start_ticks(), first.start_ticks());
    assert!(again.cpu_ticks() >= first.cpu_ticks(), "ticks never go back");
    assert!(matches!(
        read_proc(pid, Some(first.start_ticks() + 1)),
        Err(ProcReadError::ProcessReplaced { .. })
    ));
    assert!(read_io_bytes(pid, Some(first.start_ticks())).is_ok());
    assert!(read_memlock_limit(pid).is_ok_and(|limit| !limit.is_empty()));
}

/// A peak is read only through `finish`: one failed read among good ones
/// fails it, and a window with no read at all is no peak of zero.
#[test]
#[cfg(target_os = "linux")]
fn a_peak_needs_every_read_to_succeed_and_at_least_one() {
    let own = PeakRssSampler::new(std::process::id());
    let first = own.sample().expect("own process");
    assert!(first > 0, "a live process has resident pages");
    own.sample().expect("again");
    assert!(own.finish().expect("a peak") >= first);

    let mut child = std::process::Command::new("sleep").arg("10").spawn().expect("sleep");
    let dies = PeakRssSampler::new(child.id());
    dies.sample().expect("the child is alive");
    child.kill().expect("kill");
    child.wait().expect("reap");
    assert_eq!(dies.sample(), Err(ProcReadError::Missing));
    let failed = dies.finish();
    let first = ProcReadError::Missing;
    assert_eq!(failed, Err(PeakRssError::Failed { failures: 1, attempts: 2, first }));

    assert_eq!(PeakRssSampler::new(std::process::id()).finish(), Err(PeakRssError::NoRead));
}

/// The first good read fixes the sampled process's `starttime`, and every
/// later read is checked against it: a read that finds another process
/// fails, and the window's peak with it, even after good reads. The pid
/// reuse is planted by seeding the identity the sampler holds.
#[test]
#[cfg(target_os = "linux")]
fn a_sampler_read_of_a_replaced_pid_fails_the_peak() {
    let pid = std::process::id();
    let own_start = read_proc(pid, None).expect("self read").start_ticks();
    let replaced = ProcReadError::ProcessReplaced {
        expected_start_ticks: own_start + 1,
        found_start_ticks: own_start,
    };

    let seeded = PeakRssSampler::new(pid);
    seeded.start_ticks.set(own_start + 1).expect("no read has set the identity");
    assert_eq!(seeded.sample(), Err(replaced.clone()));
    let first = replaced.clone();
    assert_eq!(seeded.finish(), Err(PeakRssError::Failed { failures: 1, attempts: 1, first }));

    let mut reused = PeakRssSampler::new(pid);
    reused.sample().expect("own process");
    assert_eq!(reused.start_ticks.get(), Some(&own_start), "the first read fixes the identity");
    reused.start_ticks = OnceLock::from(own_start + 1);
    assert_eq!(reused.sample(), Err(replaced.clone()));
    let first = replaced;
    assert_eq!(reused.finish(), Err(PeakRssError::Failed { failures: 1, attempts: 2, first }));
}

/// What a process holds is its resident memory without the pages of files.
#[test]
fn own_bytes_leave_the_files_pages_out() {
    let of = |file_bytes: u64| ProcSample { file_bytes, ..ProcSample::fixture(9_000, 0, 0, 0) };
    assert_eq!(of(0).own_bytes(), 9_000);
    assert_eq!((of(4_096).own_bytes(), of(4_096).rss_bytes()), (4_904, 9_000));
}
