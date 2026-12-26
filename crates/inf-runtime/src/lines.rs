//! The node's lines on standard error: one thread, `inf-lines`, writes them
//! all. Every other thread hands its line over and goes on, so a standard
//! error that is closed, on a full disk, or a full pipe nobody reads neither
//! ends a thread nor holds one, where `eprintln!` panics when its write fails
//! and waits when its write waits. A line not written is counted
//! ([`unwritten`]) and changes nothing else.
//!
//! A thread that ends the node waits for its last line ([`end`]), 3 s for one
//! that cannot be written. No data path says a line or reads one (L1): the
//! queue is a process-wide static set once, as the stop flag is.
//!
//! No thread waits here on another that says a line, wherever that one stands:
//! stopped for good in the midst of its hand-over it costs lines at most, and
//! every exit ends the process (ADR-0231 D3). Two rules keep std's channel to
//! that. The writer never sleeps in it: a sleeper there has every send take one
//! lock, and hold it over the call that wakes. And a line is sent with a place,
//! of which there are as many as the channel holds lines, so a send finds its
//! slot read out. What is left is a thread stopped between its turn in the
//! channel and its line, a few instructions and no call: the writer turns there
//! until the process ends, the lines behind are lost, and an exit ends by its
//! bound.
//!
//! The lint table keeps the rule: every crate root denies `print_stderr` and
//! `print_stdout`, and `std::io::stderr` and `std::process::exit` are
//! disallowed but for this file's writer.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::io::{self, Write};
use std::panic::PanicHookInfo;
use std::sync::atomic::{AtomicU64, Ordering};
// denylist-allow: the queue to standard error's one writer, which no data path takes.
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::limits::{
    LINE_BYTES_MAX, LINE_HELD_MS, LINE_LATE_MS, LINE_WAIT_MS, LINE_WAKE_MS, LINES_QUEUED_MAX,
};

/// How long an exit waits for its line, late or not: the `within` of an exit
/// that has no bound of its own.
pub const LINE_LATE: Duration = Duration::from_millis(LINE_LATE_MS);

/// How long an exit waits for one write that does not return.
const LINE_HELD: Duration = Duration::from_millis(LINE_HELD_MS);

/// How long an exit waits where the node's own bound has passed: its `within`.
pub const LINE_WAIT: Duration = Duration::from_millis(LINE_WAIT_MS);

/// The longest time between two looks of a waiting exit at its line: the first
/// is after [`LOOK_FIRST`], each later one after twice the time of the last.
const LOOK: Duration = Duration::from_millis(10);

const LOOK_FIRST: Duration = Duration::from_micros(50);

/// How long the writer sleeps with nothing to write.
const WAKE: Duration = Duration::from_millis(LINE_WAKE_MS);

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

/// Holds the calling thread for `time` at most, the writer or one that ends the
/// node: a wake for something else ends it early.
fn pause(time: Duration) {
    // denylist-allow: a sleep of the process's thread, or of one that ends the process.
    std::thread::park_timeout(time);
}

fn now() -> Instant {
    #[allow(clippy::disallowed_methods, reason = "clock: an ending thread's wait for its line")]
    // denylist-allow: the clock of an ending thread's wait for its line, never oracle input.
    let now = Instant::now();
    now
}

/// What a place holds where it is no line's: lines are numbered from 1.
const FREE: u64 = 0;

/// A line on its way to the writer.
struct Line {
    /// Its place in [`Queue::places`], which the writer frees.
    place: usize,
    text: String,
}

/// The lines on their way to the writer, and the writer.
struct Queue {
    /// The number of the line that holds each place, from before it is sent until
    /// it is written or lost.
    places: Arc<[AtomicU64]>,
    lines: SyncSender<Line>,
    writer: JoinHandle<()>,
}

impl Queue {
    /// Takes a free place for line `number`: its index, `None` where all are
    /// taken. A thread that stops with one keeps that one.
    fn take(&self, number: u64) -> Option<usize> {
        let count = self.places.len();
        let first = usize::try_from(number).unwrap_or(0) % count;
        (first..count).chain(0..first).find(|&at| {
            let taken = self.places[at].compare_exchange(
                FREE,
                number,
                Ordering::Acquire,
                Ordering::Relaxed,
            );
            taken.is_ok()
        })
    }

    /// Wakes the writer. A thread stopped here has marked the writer awake and
    /// not woken it, and no later call would: the writer's own sleep ends. (On
    /// macOS that sleep's end waits for the stopped thread: later lines are lost
    /// with it, and each exit still ends by its bound.)
    fn wake(&self) {
        self.writer.thread().unpark();
    }

    /// Whether line `number`, sent with `place`, needs no more waiting for:
    /// written, lost, or its writer has ended.
    fn is_settled(&self, place: usize, number: u64) -> bool {
        self.places[place].load(Ordering::Acquire) != number || self.writer.is_finished()
    }
}

/// What a hand-over did with its line.
enum HandedOver {
    /// It is sent, with this place.
    At(usize),
    /// Every place is taken, or the writer has ended: the line back.
    Back(String),
    /// Written here: no writer was started.
    Written,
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
    queue: OnceLock<Queue>,
    /// Lines said, the last one's number ([`Lines::number`]).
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

    fn start(&'static self, out: impl Write + Send + 'static) -> io::Result<()> {
        // One more than wait: the line on its way keeps its place.
        let places: Arc<[AtomicU64]> =
            (0..=LINES_QUEUED_MAX).map(|_| AtomicU64::new(FREE)).collect();
        let (sender, lines) = sync_channel(places.len());
        let freed = Arc::clone(&places);
        // denylist-allow: standard error's one writer, the process's thread and no cell's.
        let writer = std::thread::Builder::new()
            .name(WRITER.to_owned())
            .spawn(move || self.write_lines(&freed, &lines, out))?;
        // `main` makes its handle here, by which an exit sleeps: the first use of
        // one allocates.
        drop(std::thread::current());
        let again = |_| io::Error::new(io::ErrorKind::AlreadyExists, "the writer runs already");
        self.queue.set(Queue { places, lines: sender, writer }).map_err(again)
    }

    /// The writer's life: every line sent, in the order they were sent.
    fn write_lines(&self, places: &[AtomicU64], lines: &Receiver<Line>, mut out: impl Write) {
        loop {
            // Canary: the writer sleeps in the channel.
            if cfg!(inf_canary_line_under_lock) {
                if let Ok(line) = lines.recv_timeout(WAKE) {
                    self.write_line(line, places, &mut out);
                }
                continue;
            }
            match lines.try_recv() {
                Ok(line) => self.write_line(line, places, &mut out),
                // Canary: a sleep that a wake alone ends.
                Err(TryRecvError::Empty) if cfg!(inf_canary_line_wake_alone) => {
                    pause(Duration::MAX);
                }
                Err(TryRecvError::Empty) => pause(WAKE),
                Err(TryRecvError::Disconnected) => return,
            }
        }
    }

    fn write_line(&self, line: Line, places: &[AtomicU64], out: &mut impl Write) {
        // Canary: the writer runs late, which an exit's wait covers. An exit with
        // none then leaves its line each time: beside a writer that wakes at once
        // it is a race, lost most times and not all.
        if cfg!(inf_canary_end_unwaited) {
            pause(LOOK * 10);
        }
        self.write(&line.text, out);
        // The exit that waits for it goes on before the text is freed, which takes
        // the allocator's lock.
        places[line.place].store(FREE, Ordering::Release);
    }

    fn say(&self, line: String, out: &mut impl Write) {
        // A line that comes back is lost: said and never written is the count.
        let _ = self.hand_over(self.number(), bounded(line), out);
    }

    /// `line`, whole, handed over and waited for as [`end`] says. With room in
    /// `line` for its newline nothing here calls the allocator: a thread stopped
    /// inside it holds a lock of it.
    fn last(&self, mut line: String, waits: Waits, out: &mut impl Write) -> Waited {
        line.push('\n');
        let number = self.number();
        let mut waiting = HandedOver::Back(line);
        let begun = now();
        let mut held = None;
        let mut look = LOOK_FIRST;
        let waited = loop {
            // Full, the queue is tried again at each look.
            if let HandedOver::Back(line) = waiting {
                waiting = self.hand_over(number, line, out);
            }
            // Canary: the exit leaves its line in the queue.
            if cfg!(inf_canary_end_unwaited) {
                break Waited::Late;
            }
            let queue = self.queue.get();
            let settled = match waiting {
                HandedOver::At(place) => queue.is_none_or(|q| q.is_settled(place, number)),
                HandedOver::Back(_) => queue.is_none_or(|q| q.writer.is_finished()),
                HandedOver::Written => true,
            };
            if settled {
                break Waited::Settled;
            }
            let at = now();
            held = self.write_on_its_way(held, at);
            if held.is_some_and(|(_, since)| at.duration_since(since) >= waits.write_held) {
                break Waited::WriteHeld;
            }
            if at.duration_since(begun) >= waits.within {
                break Waited::Late;
            }
            pause(look);
            look = LOOK.min(look * 2);
        };
        // A line given up is kept: to free it is a call of the allocator.
        std::mem::forget(waiting);
        waited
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
            self.number();
            self.write(&(message + "\n"), out);
            if asked {
                self.number();
                self.write(&(trace() + "\n"), out);
            }
            return;
        }
        let waits = Waits { write_held: LINE_HELD, within: LINE_LATE };
        if asked {
            let _ = self.hand_over(self.number(), message + "\n", out);
            self.last(trace(), waits, out);
        } else {
            self.last(message, waits, out);
        }
    }

    /// A line said, by its number: the one place `said` grows.
    fn number(&self) -> u64 {
        self.said.fetch_add(1, Ordering::Release) + 1
    }

    /// Line `number` to the queue: back where the queue is full or its writer has
    /// ended. With no writer started, `out` takes it here.
    fn hand_over(&self, number: u64, line: String, out: &mut impl Write) -> HandedOver {
        // Canary: the thread that says a line writes it, and panics where the
        // write fails.
        let queue = self.queue.get().filter(|_| !cfg!(inf_canary_line_on_caller));
        let Some(queue) = queue else {
            let written = self.write(&line, out);
            if cfg!(inf_canary_line_on_caller) && !written {
                std::panic::resume_unwind(Box::new("failed printing to stderr"));
            }
            return HandedOver::Written;
        };
        let Some(place) = queue.take(number) else { return HandedOver::Back(line) };
        match queue.lines.try_send(Line { place, text: line }) {
            Ok(()) => queue.wake(),
            Err(TrySendError::Full(line) | TrySendError::Disconnected(line)) => {
                queue.places[place].store(FREE, Ordering::Release);
                return HandedOver::Back(line.text);
            }
        }
        HandedOver::At(place)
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
    use std::sync::Mutex;
    use std::sync::mpsc::Sender;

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

    /// Lines whose queue has `count` places and a writer that takes no line and
    /// ends once the sender drops: the lines are the test's to take.
    fn untaken(count: usize) -> (Lines, impl FnMut() -> String + Send, Sender<()>) {
        let places: Arc<[AtomicU64]> = (0..count).map(|_| AtomicU64::new(FREE)).collect();
        let (sender, receiver) = sync_channel::<Line>(count);
        let (hold, held) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || held.recv().unwrap_or_default());
        let freed = Arc::clone(&places);
        let take = move || {
            let line = receiver.recv_timeout(FOREVER).expect("a line");
            freed[line.place].store(FREE, Ordering::Release);
            line.text
        };
        let lines = Lines::new();
        assert!(lines.queue.set(Queue { places, lines: sender, writer }).is_ok(), "unset");
        (lines, take, hold)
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

    /// A thread stopped for good in each part of its hand-over, one after the
    /// other: with its number, with a place, and with its line sent and the
    /// writer not told. Each other thread's line is written, the last one's by
    /// the writer's own sleep, and an exit ends.
    #[test]
    fn a_thread_stopped_in_its_hand_over_holds_no_other() {
        let (lines, took) = scripted(Vec::new(), usize::MAX);
        let queue = lines.queue.get().expect("started");
        let took = || String::from_utf8(took.lock().expect("took").clone()).expect("utf-8");

        let _numbered = lines.number();
        say(lines, "past a number");
        let _taken = queue.take(lines.number()).expect("a free place");
        say(lines, "past a place");
        assert_eq!(lines.last("an exit".to_owned(), PATIENT, &mut Refused), Waited::Settled);
        assert_eq!(took(), "past a number\npast a place\nan exit\n");

        let number = lines.number();
        let place = queue.take(number).expect("a free place");
        queue.lines.try_send(Line { place, text: "not told\n".to_owned() }).expect("room");
        while !queue.is_settled(place, number) {
            std::thread::yield_now();
        }
        assert_eq!(took(), "past a number\npast a place\nan exit\nnot told\n");
        assert_eq!(lines.unwritten(), 2, "the two that were never handed over");
    }

    /// A place is one line's at a time, and every place is found, wherever the
    /// look for one begins.
    #[test]
    fn each_place_is_one_lines_until_it_is_freed() {
        let (lines, mut take, hold) = untaken(3);
        let queue = lines.queue.get().expect("set");
        assert_eq!([2, 5, 8].map(|number| queue.take(number)), [Some(2), Some(0), Some(1)]);
        assert_eq!(queue.take(9), None);
        assert!(!queue.is_settled(0, 5));
        queue.lines.try_send(Line { place: 0, text: "five".to_owned() }).expect("room");
        assert_eq!(take(), "five");
        assert!(queue.is_settled(0, 5));
        assert_eq!(queue.take(9), Some(0));
        assert!(queue.is_settled(0, 5), "the place is another line's");
        // A writer that ends settles the line that still holds its place.
        assert!(!queue.is_settled(0, 9));
        drop(hold);
        while !queue.is_settled(0, 9) {
            std::thread::yield_now();
        }
    }

    /// A send refused gives its place back: a line tried again would take one more
    /// each time.
    #[test]
    fn a_refused_send_frees_its_place() {
        let (lines, _take, hold) = untaken(2);
        let queue = lines.queue.get().expect("set");
        // One more line in the channel than places are taken: it is full first.
        queue.lines.try_send(Line { place: 0, text: "of no place".to_owned() }).expect("room");
        say(&lines, "sent");
        say(&lines, "refused by a full channel");
        assert_eq!([4, 5].map(|number| queue.take(number).is_some()), [true, false]);
        drop(hold);

        let (lines, take, _hold) = untaken(1);
        drop(take);
        say(&lines, "refused by a channel with no reader");
        assert_eq!(lines.queue.get().expect("set").take(2), Some(0));
    }

    /// Four threads and a writer at work beside them: each thread's lines come
    /// out whole and in the order it said them.
    #[test]
    fn the_lines_of_a_thread_keep_their_order() {
        const EACH: usize = LINES_QUEUED_MAX / 4;
        let (lines, took) = scripted(Vec::new(), usize::MAX);
        std::thread::scope(|threads| {
            for thread in 0..4 {
                threads.spawn(move || {
                    for line in 0..EACH {
                        say(lines, &format!("{thread} {line}"));
                    }
                });
            }
        });
        assert_eq!(lines.last("4 0".to_owned(), PATIENT, &mut Refused), Waited::Settled);
        assert_eq!(lines.unwritten(), 0);
        let took = String::from_utf8(took.lock().expect("took").clone()).expect("utf-8");
        for thread in 0..4 {
            let prefix = format!("{thread} ");
            let said = took.lines().filter_map(|line| line.strip_prefix(&prefix));
            let said: Vec<usize> = said.map(|line| line.parse().expect("a line whole")).collect();
            assert_eq!(said, (0..EACH).collect::<Vec<_>>(), "thread {thread}");
        }
        assert!(took.ends_with("\n4 0\n"), "the exit's line, said last, is last");
    }

    /// A writer with nothing to write sleeps, and so does an exit that waits: a
    /// thread that turned instead would never be seen asleep.
    #[cfg(target_os = "linux")]
    #[allow(clippy::disallowed_methods, reason = "test-only: a thread's state, by the kernel")]
    #[test]
    fn an_idle_writer_and_a_waiting_exit_sleep() {
        /// Sends the directory of the thread that writes.
        struct Told(Sender<std::path::PathBuf>);
        impl Write for Told {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let _ = self.0.send(std::fs::read_link("/proc/thread-self")?);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let asleep = |thread: std::path::PathBuf| {
            let status = std::path::Path::new("/proc").join(thread).join("status");
            while !std::fs::read_to_string(&status).expect("its state").contains("State:\tS") {
                std::thread::yield_now();
            }
        };
        let (tell, threads) = std::sync::mpsc::channel();
        let lines = started(Told(tell));
        say(lines, "one");
        asleep(threads.recv_timeout(FOREVER).expect("the writer's"));

        let (lines, mut take, _hold) = untaken(1);
        let (tell, threads) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                tell.send(std::fs::read_link("/proc/thread-self").expect("its own")).expect("told");
                lines.last("last".to_owned(), PATIENT, &mut Refused)
            });
            asleep(threads.recv_timeout(FOREVER).expect("the exit's"));
            assert_eq!(take(), "last\n");
        });
    }

    /// One writer a process: the second start is refused, and the thread it
    /// spawned ends with its output.
    #[test]
    fn a_second_start_is_refused_and_leaves_no_writer() {
        let (lines, took) = scripted(Vec::new(), usize::MAX);
        let (begun, writes) = std::sync::mpsc::channel();
        let (_go, held) = std::sync::mpsc::channel::<()>();
        let refused = lines.start(Held { begun, go: held }).expect_err("a second start");
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        let ended = writes.recv_timeout(FOREVER);
        assert_eq!(ended, Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
        assert_eq!(lines.last("kept".to_owned(), PATIENT, &mut Refused), Waited::Settled);
        assert_eq!(*took.lock().expect("took"), b"kept\n");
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
        let (lines, mut take, hold) = untaken(1);
        assert_eq!(lines.last("late".to_owned(), late, &mut Refused), Waited::Late);
        // Full now, and an exit that finds no room is late too.
        assert_eq!(lines.last("no room".to_owned(), late, &mut Refused), Waited::Late);
        // The exit's line goes in once there is room.
        let taker = std::thread::spawn(move || [take(), take()]);
        assert_eq!(lines.last("waited".to_owned(), PATIENT, &mut Refused), Waited::Settled);
        assert_eq!(taker.join().expect("the taker"), ["late\n", "waited\n"]);
        // The writer has ended: nothing to wait for, and the line is counted.
        drop(hold);
        assert_eq!(lines.last("lost".to_owned(), PATIENT, &mut Refused), Waited::Settled);
        assert_eq!(lines.unwritten(), 4);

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
    /// and returns to the unwind; the writer's own panic it writes where it
    /// stands. A hook is the process's, so a panic of any other test's thread
    /// goes where it went before.
    #[test]
    fn a_panic_is_said_with_its_thread_place_and_text() {
        let (lines, took) = scripted(Vec::new(), usize::MAX);
        let before = Arc::new(std::panic::take_hook());
        let others = Arc::clone(&before);
        let own = Arc::new(Mutex::new(Vec::new()));
        let own_out = Arc::clone(&own);
        std::panic::set_hook(Box::new(move |info| match info.payload_as_str() {
            Some("the text 7") => lines.panicked(info, &mut Refused),
            Some("the writer's own 7") => {
                let took = Arc::clone(&own_out);
                let out = Scripted { fails: Vec::new(), step: usize::MAX, interrupt: false, took };
                lines.panicked(info, &mut { out });
            }
            _ => others(info),
        }));
        let ended = [("a-cell", "the text"), (WRITER, "the writer's own")].map(|(name, text)| {
            let thread = std::thread::Builder::new().name(name.to_owned());
            thread.spawn(move || panic!("{text} {}", 7)).expect("spawn").join()
        });
        std::panic::set_hook(Box::new(move |info| before(info)));
        assert!(ended.iter().all(Result::is_err));
        let own = String::from_utf8(own.lock().expect("own").clone()).expect("utf-8");
        assert!(own.starts_with("thread 'inf-lines' panicked at "), "{own}");
        // `RUST_BACKTRACE` adds a trace below the text, and nothing else may stand there.
        let traced = Backtrace::capture().status() == BacktraceStatus::Captured;
        let (_, below) = own.split_once(":\nthe writer's own 7\n").expect("the text's own line");
        assert_eq!(below.is_empty(), !traced, "{own}");
        assert!(below.is_empty() || below.starts_with("stack backtrace:\n"), "{own}");
        let lines_said = if traced { 4 } else { 2 };
        assert_eq!(lines.said.load(Ordering::Relaxed), lines_said, "a message each, and its trace");
        let said = String::from_utf8(took.lock().expect("took").clone()).expect("utf-8");
        assert!(said.starts_with("thread 'a-cell' panicked at "), "{said}");
        assert!(said.contains("lines.rs:") && said.contains(":\nthe text 7\n"), "{said}");
        assert_eq!(lines.unwritten(), 0);
    }
}
