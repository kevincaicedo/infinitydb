//! The node's lines on standard error: one thread, `inf-lines`, writes them
//! all. Every other thread hands its line over and goes on, so a standard
//! error that is closed, on a full disk, or a full pipe nobody reads neither
//! ends a thread nor holds one, where `eprintln!` panics when its write fails
//! and waits when its write waits. A line not written is counted
//! ([`unwritten`]) and changes nothing else.
//!
//! A thread that ends the node waits for its last line ([`end`]), 3 s for one
//! that cannot be written. No data path says a line or reads one (L1): the
//! queue's sender is a process-wide static set once, as the stop flag is.
//!
//! The lint table keeps the rule: every crate root denies `print_stderr` and
//! `print_stdout`, and `std::io::stderr` and `std::process::exit` are
//! disallowed but for this file's writer.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::io::{self, Write};
use std::panic::PanicHookInfo;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
// denylist-allow: the queue to standard error's one writer, which no data path takes.
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};

use crate::limits::{LINE_BYTES_MAX, LINE_HELD_MS, LINE_LATE_MS, LINE_WAIT_MS, LINES_QUEUED_MAX};

/// How long an exit waits for its line, late or not: the `within` of an exit
/// that has no bound of its own.
pub const LINE_LATE: Duration = Duration::from_millis(LINE_LATE_MS);

/// How long an exit waits for one write that does not return.
const LINE_HELD: Duration = Duration::from_millis(LINE_HELD_MS);

/// How long an exit waits where the node's own bound has passed: its `within`.
pub const LINE_WAIT: Duration = Duration::from_millis(LINE_WAIT_MS);

/// The time between two looks of a waiting exit at the queue and the writer.
const LOOK: Duration = Duration::from_millis(10);

/// The writer's thread, by name: `/proc/<pid>/task/*/comm` reads it.
const WRITER: &str = "inf-lines";

/// In a cut line's place of what was cut.
const CUT: char = '…';

static LINES: Lines = Lines::new();

/// Starts the writer and sets the panic hook. `main`'s first statement, once:
/// a line said before it is written by the thread that says it.
///
/// # Errors
/// No thread could be spawned, or the writer was started before.
pub fn start() -> io::Result<()> {
    LINES.start(standard_error())?;
    std::panic::set_hook(Box::new(|info| LINES.panicked(info, &mut standard_error())));
    Ok(())
}

/// Hands `line` over, a newline added, and returns: for a thread that lives
/// on. Past [`LINE_BYTES_MAX`] it is cut; at a full queue it is lost.
pub fn say(line: String) {
    LINES.say(line, &mut standard_error());
}

/// Ends the process with `status` once `line` is written or given up: at the
/// first of the line written or lost, one write that has not returned for 3 s
/// (`LINE_HELD_MS`), and `within`. Every other thread ends where it stands.
pub fn end(status: i32, line: String, within: Duration) -> ! {
    let waits = Waits { write_held: LINE_HELD, within };
    LINES.last(line, waits, &mut standard_error());
    crate::signal::end_process(status)
}

/// The lines handed over less the lines written: one that waits is in it
/// until it is written, a lost one for good.
#[must_use]
pub fn unwritten() -> u64 {
    LINES.unwritten()
}

/// Writes `text` and a newline to standard output, then ends the process:
/// status 0, or 1 where the write failed.
pub fn print(text: &str) -> ! {
    let mut out = io::stdout();
    let written = out.write_all(format!("{text}\n").as_bytes()).and_then(|()| out.flush());
    crate::signal::end_process(i32::from(written.is_err()))
}

/// Standard error, for its writer alone.
fn standard_error() -> io::Stderr {
    #[allow(clippy::disallowed_methods, reason = "control-thread: standard error's one writer")]
    let handle = io::stderr();
    handle
}

fn now() -> Instant {
    #[allow(clippy::disallowed_methods, reason = "clock: an ending thread's wait for its line")]
    // denylist-allow: the clock of an ending thread's wait for its line, never oracle input.
    let now = Instant::now();
    now
}

/// One line on its way to the writer.
struct Line {
    /// The line whole, its newline in it.
    text: String,
    /// Dropped with the line, written or lost, which tells the exit that
    /// waits. A queue whose writer has ended drops its lines, and tells too.
    _waiter: Option<SyncSender<()>>,
}

/// What an exit waits, at most, for its line.
#[derive(Clone, Copy)]
struct Waits {
    /// One write that does not return: the line cannot be written.
    write_held: Duration,
    /// The whole wait: for a line that is only late.
    within: Duration,
}

/// How the wait of an exit ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Waited {
    /// The line was written or lost, or the writer has ended.
    Settled,
    /// One write was held for [`Waits::write_held`].
    WriteHeld,
    /// [`Waits::within`] passed.
    Late,
}

/// The queue, its writer's marker, and the two totals [`unwritten`] reads,
/// each added to in one place.
struct Lines {
    /// Unset where no writer was started, as in a test's process and in the
    /// simulator: there the thread that says a line writes it.
    queue: OnceLock<SyncSender<Line>>,
    /// Lines handed over ([`Lines::line`]).
    said: AtomicU64,
    /// Lines written whole ([`Lines::write`]).
    written: AtomicU64,
    /// One more at a write's begin and at its end: odd while one is on its way.
    marker: AtomicU64,
}

impl Lines {
    const fn new() -> Lines {
        Lines {
            queue: OnceLock::new(),
            said: AtomicU64::new(0),
            written: AtomicU64::new(0),
            marker: AtomicU64::new(0),
        }
    }

    fn start(&'static self, mut out: impl Write + Send + 'static) -> io::Result<()> {
        let (queue, lines): (_, Receiver<Line>) = sync_channel(LINES_QUEUED_MAX);
        // denylist-allow: standard error's one writer, the process's thread and no cell's.
        std::thread::Builder::new().name(WRITER.to_owned()).spawn(move || {
            for line in lines {
                // Canary: the writer runs late, which an exit's wait covers. An
                // exit with none then leaves its line each time: beside a writer
                // that wakes at once it is a race, lost most times and not all.
                if cfg!(inf_canary_end_unwaited) {
                    let (_kept, never) = sync_channel::<()>(1);
                    let _ = never.recv_timeout(LOOK * 10);
                }
                self.write(&line.text, &mut out);
            }
        })?;
        let again = |_| io::Error::new(io::ErrorKind::AlreadyExists, "the writer runs already");
        self.queue.set(queue).map_err(again)
    }

    fn say(&self, line: String, out: &mut impl Write) {
        // `None` or the line back, lost: said and never written is the count.
        let _ = self.hand_over(self.line(bounded(line), None), out);
    }

    /// `line`, whole, handed over and waited for as [`end`] says.
    fn last(&self, line: String, waits: Waits, out: &mut impl Write) -> Waited {
        let (waiter, told) = sync_channel(1);
        let mut waiting = Some(self.line(line + "\n", Some(waiter)));
        let begun = now();
        let mut held = self.write_on_its_way(None, begun);
        loop {
            // A full queue is tried again at each look.
            waiting = waiting.and_then(|line| self.hand_over(line, out));
            // Canary: the exit leaves its line in the queue.
            if cfg!(inf_canary_end_unwaited) {
                return Waited::Late;
            }
            match told.recv_timeout(LOOK) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => return Waited::Settled,
                Err(RecvTimeoutError::Timeout) => {}
            }
            let at = now();
            held = self.write_on_its_way(held, at);
            if held.is_some_and(|(_, since)| at.duration_since(since) >= waits.write_held) {
                return Waited::WriteHeld;
            }
            if at.duration_since(begun) >= waits.within {
                return Waited::Late;
            }
        }
    }

    /// The panic hook: the message, then the backtrace where one is asked for,
    /// and the wait of [`end`] for the last of the two, since a panic of `main`
    /// ends the process when the hook returns. The message is a line of its
    /// own, handed over first: a backtrace's text reads the binary's symbols,
    /// and a node that ends meanwhile keeps the message.
    fn panicked(&self, info: &PanicHookInfo<'_>, out: &mut impl Write) {
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("<unnamed>");
        let text = info.payload_as_str().unwrap_or("a payload of no text");
        let place = info.location().map_or(String::new(), |place| format!(" at {place}"));
        let message = format!("thread '{thread}' panicked{place}:\n{text}");
        let trace = Backtrace::capture();
        let asked = trace.status() == BacktraceStatus::Captured;
        let trace = || format!("stack backtrace:\n{trace}");
        if thread == WRITER {
            // Its queue has no reader now: written where it stands.
            self.write(&self.line(message + "\n", None).text, out);
            if asked {
                self.write(&self.line(trace(), None).text, out);
            }
            return;
        }
        let waits = Waits { write_held: LINE_HELD, within: LINE_LATE };
        if asked {
            let _ = self.hand_over(self.line(message + "\n", None), out);
            self.last(trace(), waits, out);
        } else {
            self.last(message, waits, out);
        }
    }

    /// A line said: the one place `said` grows.
    fn line(&self, text: String, waiter: Option<SyncSender<()>>) -> Line {
        self.said.fetch_add(1, Ordering::Relaxed);
        Line { text, _waiter: waiter }
    }

    /// `line` to the queue, back where the queue is full. A queue whose writer
    /// has ended loses it. With no writer started, `out` takes it here.
    fn hand_over(&self, line: Line, out: &mut impl Write) -> Option<Line> {
        // Canary: the thread that says a line writes it, and panics where the
        // write fails.
        let queue = self.queue.get().filter(|_| !cfg!(inf_canary_line_on_caller));
        let Some(queue) = queue else {
            let written = self.write(&line.text, out);
            if cfg!(inf_canary_line_on_caller) && !written {
                std::panic::resume_unwind(Box::new("failed printing to stderr"));
            }
            return None;
        };
        match queue.try_send(line) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => None,
            Err(TrySendError::Full(line)) => Some(line),
        }
    }

    /// Writes `text` by one `write_all`, where a short write goes on and
    /// `EINTR` is retried: whether it was written whole. A failure costs this
    /// line alone, and the next is tried anew.
    fn write(&self, text: &str, out: &mut impl Write) -> bool {
        self.marker.fetch_add(1, Ordering::AcqRel);
        let written = out.write_all(text.as_bytes()).is_ok();
        // Canary: a failed write counts as written.
        if written || cfg!(inf_canary_line_lost_uncounted) {
            self.written.fetch_add(1, Ordering::Release);
        }
        self.marker.fetch_add(1, Ordering::AcqRel);
        written
    }

    /// The write on its way at `at`, by its marker, with the instant this
    /// waiter first saw it; `last` is what its previous look saw.
    fn write_on_its_way(
        &self,
        last: Option<(u64, Instant)>,
        at: Instant,
    ) -> Option<(u64, Instant)> {
        let marker = self.marker.load(Ordering::Acquire);
        let same = last.filter(|(seen, _)| *seen == marker);
        same.or_else(|| (marker % 2 == 1).then_some((marker, at)))
    }

    fn unwritten(&self) -> u64 {
        // `written` first: each write in it was said before, and is in `said`.
        let written = self.written.load(Ordering::Acquire);
        self.said.load(Ordering::Relaxed).saturating_sub(written)
    }
}

/// `line` as the queue holds one: its newline added, cut at a character with
/// `…` in the place of the rest, and no more than [`LINE_BYTES_MAX`] held.
fn bounded(mut line: String) -> String {
    const ROOM: usize = LINE_BYTES_MAX - '\n'.len_utf8();
    if line.len() > ROOM {
        line.truncate(line.floor_char_boundary(ROOM - CUT.len_utf8()));
        line.push(CUT);
    }
    line.push('\n');
    if line.capacity() > LINE_BYTES_MAX {
        line.shrink_to_fit();
    }
    line
}

#[cfg(test)]
#[allow(clippy::disallowed_types, reason = "test-only: what a writer took")]
mod tests {
    use super::*;
    use std::sync::mpsc::Sender;
    use std::sync::{Arc, Mutex};

    /// No wait of these tests is a verdict: a hang ends in the runner's bound.
    const FOREVER: Duration = Duration::from_secs(300);
    const PATIENT: Waits = Waits { write_held: FOREVER, within: FOREVER };

    /// A writer that fails its first writes as told, then takes `step` bytes a
    /// write, an `EINTR` before each.
    struct Scripted {
        fails: Vec<io::ErrorKind>,
        step: usize,
        interrupt: bool,
        took: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for Scripted {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if let Some(kind) = self.fails.pop() {
                return Err(kind.into());
            }
            self.interrupt = !self.interrupt;
            if self.interrupt {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let count = bytes.len().min(self.step);
            self.took.lock().expect("took").extend_from_slice(&bytes[..count]);
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A writer that tells each write it begins and holds it until let go.
    struct Held {
        begun: Sender<Vec<u8>>,
        go: Receiver<()>,
    }

    impl Write for Held {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.begun.send(bytes.to_vec()).expect("the test listens");
            let _ = self.go.recv();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn started(out: impl Write + Send + 'static) -> &'static Lines {
        let lines: &'static Lines = Box::leak(Box::new(Lines::new()));
        lines.start(out).expect("the writer's thread");
        lines
    }

    fn scripted(fails: Vec<io::ErrorKind>, step: usize) -> (&'static Lines, Arc<Mutex<Vec<u8>>>) {
        let took = Arc::new(Mutex::new(Vec::new()));
        let out = Scripted { fails, step, interrupt: false, took: Arc::clone(&took) };
        (started(out), took)
    }

    /// A line said by a thread that never writes: its fallback is a red.
    fn say(lines: &Lines, line: &str) {
        lines.say(line.to_owned(), &mut Refused);
    }

    struct Refused;

    impl Write for Refused {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            panic!("a line was written on its caller's thread")
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Each kind a broken standard error answers costs its one line: the next
    /// is written, and the count keeps the lost one.
    #[test]
    fn each_error_costs_one_line_and_counts_it() {
        // A closed pipe, a full disk, `EIO`, a non-blocking descriptor.
        for kind in [
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::StorageFull,
            io::ErrorKind::Other,
            io::ErrorKind::WouldBlock,
        ] {
            let (lines, took) = scripted(vec![kind], usize::MAX);
            say(lines, "lost");
            assert_eq!(lines.last("kept".to_owned(), PATIENT, &mut Refused), Waited::Settled);
            assert_eq!(*took.lock().expect("took"), b"kept\n", "{kind:?}");
            assert_eq!(lines.unwritten(), 1, "LINE_LOST_UNCOUNTED: {kind:?}");
        }
    }

    #[test]
    fn a_short_write_and_an_interrupt_lose_nothing() {
        let (lines, took) = scripted(Vec::new(), 3);
        for line in ["one", "a longer line"] {
            say(lines, line);
        }
        assert_eq!(lines.last("last".to_owned(), PATIENT, &mut Refused), Waited::Settled);
        assert_eq!(*took.lock().expect("took"), b"one\na longer line\nlast\n");
        assert_eq!(lines.unwritten(), 0);
    }

    /// Behind a write that never returns: one line in it, a full queue, one
    /// lost, and each `say` returned. Once the reader reads, the queued lines
    /// come out in order and the lost one stays counted.
    #[test]
    fn a_held_writer_holds_no_caller_and_the_queue_is_bounded() {
        let (begun, writes) = std::sync::mpsc::channel();
        let (go, held) = std::sync::mpsc::channel::<()>();
        let lines = started(Held { begun, go: held });
        say(lines, "0");
        assert_eq!(writes.recv_timeout(FOREVER).expect("the first write"), b"0\n");
        for number in 1..LINES_QUEUED_MAX + 2 {
            say(lines, &number.to_string());
        }
        assert_eq!(lines.unwritten(), LINES_QUEUED_MAX as u64 + 2);
        drop(go);
        for number in 1..=LINES_QUEUED_MAX {
            let line = writes.recv_timeout(FOREVER).expect("a queued line");
            assert_eq!(line, format!("{number}\n").into_bytes());
        }
        assert_eq!(lines.last("last".to_owned(), PATIENT, &mut Refused), Waited::Settled);
        assert_eq!(writes.recv_timeout(FOREVER).expect("the last line"), b"last\n");
        assert_eq!(lines.unwritten(), 1, "the line past the full queue");
    }

    /// The three ends of an exit's wait, each with the other bound out of
    /// reach: a write held, a line only late, and a line settled, which a lost
    /// line and a writer that has ended are too.
    #[test]
    fn an_exit_waits_for_the_first_of_its_three_ends() {
        let short = Duration::from_millis(1);
        let write_held = Waits { write_held: short, within: FOREVER };
        let late = Waits { write_held: FOREVER, within: short };

        let (begun, writes) = std::sync::mpsc::channel();
        let (_go, held) = std::sync::mpsc::channel::<()>();
        let lines = started(Held { begun, go: held });
        say(lines, "held");
        writes.recv_timeout(FOREVER).expect("the write");
        assert_eq!(lines.last("last".to_owned(), write_held, &mut Refused), Waited::WriteHeld);
        assert_eq!(lines.last("last".to_owned(), late, &mut Refused), Waited::Late);

        // A queue nobody takes from: no write to hold, so the line is late.
        let (queue, parked) = sync_channel(1);
        let lines = Lines::new();
        lines.queue.set(queue).expect("unset");
        assert_eq!(lines.last("late".to_owned(), late, &mut Refused), Waited::Late);
        // Full now. The exit's line goes in once there is room.
        let taker = std::thread::spawn(move || {
            let texts = [(); 2].map(|()| parked.recv_timeout(FOREVER).expect("a line").text);
            (texts, parked)
        });
        assert_eq!(lines.last("waited".to_owned(), PATIENT, &mut Refused), Waited::Settled);
        let (texts, parked) = taker.join().expect("the taker");
        assert_eq!(texts, ["late\n", "waited\n"]);
        // The writer has ended: nothing to wait for, and the line is counted.
        drop(parked);
        assert_eq!(lines.last("lost".to_owned(), PATIENT, &mut Refused), Waited::Settled);
        assert_eq!(lines.unwritten(), 3);

        let (lines, _) = scripted(vec![io::ErrorKind::BrokenPipe], usize::MAX);
        assert_eq!(lines.last("lost".to_owned(), PATIENT, &mut Refused), Waited::Settled);
        assert_eq!(lines.unwritten(), 1);
    }

    /// With no writer started the thread that says a line writes it, as in a
    /// test's process, and a failure is ignored and counted.
    #[test]
    fn without_a_writer_the_caller_writes_and_never_fails() {
        let lines = Lines::new();
        let took = Arc::new(Mutex::new(Vec::new()));
        let fails = vec![io::ErrorKind::BrokenPipe];
        let mut out = Scripted { fails, step: 2, interrupt: false, took: Arc::clone(&took) };
        lines.say("lost".to_owned(), &mut out);
        lines.say("said".to_owned(), &mut out);
        assert_eq!(lines.last("last".to_owned(), PATIENT, &mut out), Waited::Settled);
        assert_eq!(*took.lock().expect("took"), b"said\nlast\n");
        assert_eq!(lines.unwritten(), 1);
    }

    /// At the bound and one past it, a character of three bytes across it, and
    /// a short line over a large capacity: 4,096 bytes with the newline.
    #[test]
    fn a_line_is_cut_at_a_character_and_holds_no_spare_capacity() {
        let whole = "x".repeat(LINE_BYTES_MAX - 1);
        assert_eq!(bounded(whole.clone()), format!("{whole}\n"));
        for long in ["x".repeat(LINE_BYTES_MAX), "€".repeat(LINE_BYTES_MAX), "x".repeat(1 << 20)]
        {
            let cut = bounded(long.clone());
            let kept = cut.strip_suffix("…\n").expect("cut");
            assert!(long.starts_with(kept));
            assert!((LINE_BYTES_MAX - 3..=LINE_BYTES_MAX).contains(&cut.len()), "{}", cut.len());
            assert!(cut.capacity() <= LINE_BYTES_MAX, "{} bytes held", cut.capacity());
        }
        let mut roomy = String::with_capacity(1 << 20);
        roomy.push_str("short");
        let roomy = bounded(roomy);
        assert_eq!(roomy, "short\n");
        assert!(roomy.capacity() <= LINE_BYTES_MAX, "{} bytes held", roomy.capacity());
    }

    /// The hook hands over the thread, the place and the text, waits for them,
    /// and returns to the unwind. A hook is the process's, so a panic of any
    /// other test's thread goes where it went before.
    #[test]
    fn a_panic_is_said_with_its_thread_place_and_text() {
        let (lines, took) = scripted(Vec::new(), usize::MAX);
        let before = Arc::new(std::panic::take_hook());
        let others = Arc::clone(&before);
        std::panic::set_hook(Box::new(move |info| match std::thread::current().name() {
            Some("a-cell") => lines.panicked(info, &mut Refused),
            _ => others(info),
        }));
        let ended = std::thread::Builder::new()
            .name("a-cell".to_owned())
            .spawn(|| panic!("the text {}", 7))
            .expect("spawn")
            .join();
        std::panic::set_hook(Box::new(move |info| before(info)));
        assert!(ended.is_err());
        let said = String::from_utf8(took.lock().expect("took").clone()).expect("utf-8");
        assert!(said.starts_with("thread 'a-cell' panicked at "), "{said}");
        assert!(said.contains("lines.rs:") && said.contains(":\nthe text 7\n"), "{said}");
        assert_eq!(lines.unwritten(), 0);
    }
}
