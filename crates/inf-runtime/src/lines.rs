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
//! stopped for good in the midst of its hand-over it keeps one place of the
//! queue, every other line is written, and every exit ends the process
//! (ADR-0231 D3). So the queue is no channel of std's: a send there takes a lock
//! that every other send takes, and holds it over the call that wakes the
//! receiver.
//!
//! The lint table keeps the rule: every crate root denies `print_stderr` and
//! `print_stdout`, and `std::io::stderr` and `std::process::exit` are
//! disallowed but for this file's writer.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::io::{self, Write};
use std::panic::PanicHookInfo;
use std::sync::atomic::{AtomicU64, Ordering};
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

/// Holds the thread that waits here, one that ends the node or the writer.
fn pause(time: Duration) {
    #[allow(clippy::disallowed_methods, reason = "control-thread: an ending thread's wait")]
    // denylist-allow: an ending thread's wait for its line, which holds no lock.
    std::thread::sleep(time);
}

fn now() -> Instant {
    #[allow(clippy::disallowed_methods, reason = "clock: an ending thread's wait for its line")]
    // denylist-allow: the clock of an ending thread's wait for its line, never oracle input.
    let now = Instant::now();
    now
}

/// A slot's state: no line's. Lines are numbered from 1.
const FREE: u64 = 0;

/// A slot's state: the thread that took it has not put its line in yet.
const TAKEN: u64 = u64::MAX;

/// One line's place in the queue. Its state says whose it is: no one's
/// ([`FREE`]), the thread's that took it ([`TAKEN`]), or, by the number of the
/// line in it, the writer's until the line is written or lost.
struct Slot {
    state: AtomicU64,
    text: Text,
}

/// The text of a slot, which its owner alone reaches: no try of the lock is
/// refused and no thread waits for it. It is there because safe code hands a
/// `String` from thread to thread by nothing less.
#[allow(clippy::disallowed_types, reason = "control-thread: a slot's text, tried by its owner")]
#[derive(Default)]
// denylist-allow: never waited for, and only tried by the one thread that owns the slot.
struct Text(std::sync::Mutex<String>);

impl Text {
    fn swap(&self, text: String) -> String {
        let held = self.0.try_lock();
        held.map_or_else(|_| String::new(), |mut held| std::mem::replace(&mut held, text))
    }
}

impl Slot {
    fn new() -> Slot {
        let slot = Slot { state: AtomicU64::new(FREE), text: Text::default() };
        // macOS allocates a lock at its first use: here, and in no exit.
        slot.text.swap(String::new());
        slot
    }

    /// Takes the slot where it is free: one thread of those that try gets it.
    fn take(&self) -> bool {
        self.state.load(Ordering::Relaxed) == FREE
            && self
                .state
                .compare_exchange(FREE, TAKEN, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
    }

    /// Puts line `number` in a slot this thread took: the writer's from here.
    fn fill(&self, number: u64, text: String) {
        self.text.swap(text);
        self.state.store(number, Ordering::Release);
    }
}

/// The lines on their way to the writer, and the writer.
struct Queue {
    slots: Arc<[Slot]>,
    writer: JoinHandle<()>,
}

impl Queue {
    /// Takes a free slot for line `number`: its index, `None` where all hold a
    /// line. A thread that stops in the midst keeps the one it took.
    fn take(&self, number: u64) -> Option<usize> {
        let count = self.slots.len();
        let first = usize::try_from(number).unwrap_or(0) % count;
        (first..count).chain(0..first).find(|&at| self.slots[at].take())
    }

    /// Wakes the writer. A thread stopped here has marked the writer awake and
    /// not woken it, and no later call would: the writer's own sleep ends. (On
    /// macOS that sleep's end waits for the stopped thread: later lines are lost
    /// with it, and each exit still ends by its bound.)
    fn wake(&self) {
        self.writer.thread().unpark();
    }

    /// Whether line `number`, handed over into slot `at`, needs no more waiting
    /// for: written, lost, or its writer has ended.
    fn is_settled(&self, at: usize, number: u64) -> bool {
        self.slots[at].state.load(Ordering::Acquire) != number || self.writer.is_finished()
    }
}

/// What a hand-over did with its line.
enum HandedOver {
    /// It is in this slot.
    At(usize),
    /// The queue was full: the line back.
    Full(String),
    /// Written here, or lost with a writer that has ended.
    Settled,
}

/// Puts in `due` the number and the slot of each line up to the `said`th that a
/// slot holds, by number. The rest are left for the next look.
fn due_lines(said: u64, slots: &[Slot], due: &mut Vec<(u64, usize)>) {
    let states = slots.iter().map(|slot| slot.state.load(Ordering::Acquire));
    due.clear();
    due.extend(states.zip(0..).filter(|(number, _)| (1..=said).contains(number)));
    due.sort_unstable();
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
        // One more than wait: the line on its way keeps its slot.
        let slots: Arc<[Slot]> = (0..=LINES_QUEUED_MAX).map(|_| Slot::new()).collect();
        let lines = Arc::clone(&slots);
        // denylist-allow: standard error's one writer, the process's thread and no cell's.
        let writer = std::thread::Builder::new()
            .name(WRITER.to_owned())
            .spawn(move || self.write_lines(&lines, out))?;
        let again = |_| io::Error::new(io::ErrorKind::AlreadyExists, "the writer runs already");
        self.queue.set(Queue { slots, writer }).map_err(again)
    }

    /// The writer's life: every line in a slot, in the order of their numbers.
    fn write_lines(&self, slots: &[Slot], mut out: impl Write) {
        let mut due: Vec<(u64, usize)> = Vec::with_capacity(slots.len());
        loop {
            // Read before the slots: a line said once another was handed over has
            // the higher number, and where it is within `said` the other is seen.
            due_lines(self.said.load(Ordering::Acquire), slots, &mut due);
            for &(_, at) in &due {
                // Canary: the writer runs late, which an exit's wait covers. An
                // exit with none then leaves its line each time: beside a writer
                // that wakes at once it is a race, lost most times and not all.
                if cfg!(inf_canary_end_unwaited) {
                    pause(LOOK * 10);
                }
                let text = slots[at].text.swap(String::new());
                self.write(&text, &mut out);
                // The exit that waits for it goes on before the text is freed,
                // which takes the allocator's lock.
                slots[at].state.store(FREE, Ordering::Release);
            }
            if due.is_empty() {
                // Canary: a sleep that a wake alone ends.
                let sleep = if cfg!(inf_canary_line_wake_alone) { Duration::MAX } else { WAKE };
                // denylist-allow: the writer's sleep, the process's thread and no cell's.
                std::thread::park_timeout(sleep);
            }
        }
    }

    fn say(&self, line: String, out: &mut impl Write) {
        // `Full` is the line back, lost: said and never written is the count.
        let _ = self.hand_over(self.number(), bounded(line), out);
    }

    /// `line`, whole, handed over and waited for as [`end`] says. With room in
    /// `line` for its newline nothing here calls the allocator: a thread stopped
    /// inside it holds a lock of it.
    fn last(&self, mut line: String, waits: Waits, out: &mut impl Write) -> Waited {
        line.push('\n');
        let number = self.number();
        let mut waiting = HandedOver::Full(line);
        let begun = now();
        let mut held = None;
        let mut look = LOOK_FIRST;
        loop {
            // A full queue is tried again at each look.
            if let HandedOver::Full(line) = waiting {
                waiting = self.hand_over(number, line, out);
            }
            // Canary: the exit leaves its line in the queue.
            if cfg!(inf_canary_end_unwaited) {
                return Waited::Late;
            }
            let settled = match waiting {
                HandedOver::At(at) => self.queue.get().is_none_or(|q| q.is_settled(at, number)),
                HandedOver::Full(_) => false,
                HandedOver::Settled => true,
            };
            if settled {
                return Waited::Settled;
            }
            let at = now();
            held = self.write_on_its_way(held, at);
            if held.is_some_and(|(_, since)| at.duration_since(since) >= waits.write_held) {
                return Waited::WriteHeld;
            }
            if at.duration_since(begun) >= waits.within {
                return Waited::Late;
            }
            pause(look);
            look = LOOK.min(look * 2);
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
            for text in std::iter::once(message + "\n").chain(asked.then(|| trace() + "\n")) {
                self.number();
                self.write(&text, out);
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

    /// Line `number` to the queue, back where the queue is full. A writer that
    /// has ended loses it. With no writer started, `out` takes it here.
    fn hand_over(&self, number: u64, line: String, out: &mut impl Write) -> HandedOver {
        // Canary: the thread that says a line writes it, and panics where the
        // write fails.
        let queue = self.queue.get().filter(|_| !cfg!(inf_canary_line_on_caller));
        let Some(queue) = queue else {
            let written = self.write(&line, out);
            if cfg!(inf_canary_line_on_caller) && !written {
                std::panic::resume_unwind(Box::new("failed printing to stderr"));
            }
            return HandedOver::Settled;
        };
        if queue.writer.is_finished() {
            return HandedOver::Settled;
        }
        // Canary: every hand-over takes one lock and holds it over its wake.
        #[cfg(inf_canary_line_under_lock)]
        let _held = queue.slots[0].text.0.lock();
        let Some(at) = queue.take(number) else { return HandedOver::Full(line) };
        queue.slots[at].fill(number, line);
        queue.wake();
        HandedOver::At(at)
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
    use std::sync::mpsc::{Receiver, Sender};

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

    /// Lines whose queue has `count` slots and a writer that takes none of them
    /// and ends once the sender drops.
    fn untaken(count: usize) -> (Lines, Arc<[Slot]>, Sender<()>) {
        let slots: Arc<[Slot]> = (0..count).map(|_| Slot::new()).collect();
        let (hold, held) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || held.recv().unwrap_or_default());
        let lines = Lines::new();
        let queue = Queue { slots: Arc::clone(&slots), writer };
        assert!(lines.queue.set(queue).is_ok(), "unset");
        (lines, slots, hold)
    }

    /// The text of line `number` once `slot` holds it, taken as the writer does.
    fn taken(slot: &Slot, number: u64) -> String {
        while slot.state.load(Ordering::Acquire) != number {
            std::thread::yield_now();
        }
        let text = slot.text.swap(String::new());
        slot.state.store(FREE, Ordering::Release);
        text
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
    /// other: with its number, with a slot it took, and with its line in and the
    /// writer not told. Each other thread's line is written, the last one's by
    /// the writer's own sleep, and an exit ends.
    #[test]
    fn a_thread_stopped_in_its_hand_over_holds_no_other() {
        let (lines, took) = scripted(Vec::new(), usize::MAX);
        let queue = lines.queue.get().expect("started");
        let took = || String::from_utf8(took.lock().expect("took").clone()).expect("utf-8");

        let _numbered = lines.number();
        say(lines, "past a number");
        let _taken = queue.take(lines.number()).expect("a free slot");
        say(lines, "past a slot");
        assert_eq!(lines.last("an exit".to_owned(), PATIENT, &mut Refused), Waited::Settled);
        assert_eq!(took(), "past a number\npast a slot\nan exit\n");

        let number = lines.number();
        let at = queue.take(number).expect("a free slot");
        queue.slots[at].fill(number, "not told\n".to_owned());
        while !queue.is_settled(at, number) {
            std::thread::yield_now();
        }
        assert_eq!(took(), "past a number\npast a slot\nan exit\nnot told\n");
        assert_eq!(lines.unwritten(), 2, "the two that were never handed over");
    }

    /// A slot's number says that its line is in: a taker beside the thread that
    /// fills finds the whole text each time, over so many lines that a number
    /// stored before its text meets the taker in between.
    #[test]
    fn a_line_is_in_its_slot_before_its_number() {
        const LINES: u64 = 20_000;
        let slot = Slot::new();
        let without = std::thread::scope(|threads| {
            threads.spawn(|| {
                for number in 1..=LINES {
                    while !slot.take() {
                        std::thread::yield_now();
                    }
                    slot.fill(number, number.to_string());
                }
            });
            (1..=LINES).filter(|&number| taken(&slot, number) != number.to_string()).count()
        });
        assert_eq!(without, 0, "numbers of {LINES} whose text was not in yet");
    }

    /// What a look finds due: the lines said before it, by number wherever their
    /// slots are, and none of a slot that is free, taken, or filled since.
    #[test]
    fn a_look_takes_the_lines_said_before_it_in_their_order() {
        let states = [9, FREE, 4, TAKEN, 11, 2, 10];
        let slots =
            states.map(|state| Slot { state: AtomicU64::new(state), text: Text::default() });
        let mut due = vec![(7, 7)];
        due_lines(10, &slots, &mut due);
        assert_eq!(due, [(2, 5), (4, 2), (9, 0), (10, 6)]);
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
        let (lines, slots, hold) = untaken(1);
        assert_eq!(lines.last("late".to_owned(), late, &mut Refused), Waited::Late);
        // Full now. The exit's line goes in once there is room.
        let taker = std::thread::spawn(move || [1, 2].map(|number| taken(&slots[0], number)));
        assert_eq!(lines.last("waited".to_owned(), PATIENT, &mut Refused), Waited::Settled);
        assert_eq!(taker.join().expect("the taker"), ["late\n", "waited\n"]);
        // The writer has ended: nothing to wait for, and the line is counted.
        drop(hold);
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
