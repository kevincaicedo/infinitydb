#![allow(clippy::disallowed_methods, reason = "test target: a child process, not cell code")]
//! An exit's last words ask nothing of the allocator (ADR-0231 D3): a thread
//! stopped for good inside it holds a lock of it, and the end of the process
//! must not wait for that lock. The child ends itself by
//! `inf_runtime::lines::end` under an allocator that ends the process, with a
//! status of its own, at the first request or free of the thread that ends it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use inf_runtime::lines;

/// The child's status where its last words reached the allocator.
const ALLOCATOR_REACHED: i32 = 66;
/// The status the child ends itself with.
const ENDED: i32 = 7;
const LINE: &str = "the last line";
/// Set for the child alone.
const CHILD: &str = "INF_LINES_EXIT_CHILD";

thread_local! {
    static ENDING: Cell<bool> = const { Cell::new(false) };
}

struct Watched;

impl Watched {
    fn reached(&self) {
        if ENDING.get() {
            // SAFETY: `_exit` takes any status and returns to no one.
            unsafe { libc::_exit(ALLOCATOR_REACHED) }
        }
    }
}

// SAFETY: every call is the system allocator's, with the caller's own layout
// and pointer; `reached` allocates nothing and unwinds nowhere.
unsafe impl GlobalAlloc for Watched {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.reached();
        // SAFETY: the caller's contract, passed on.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        self.reached();
        // SAFETY: the caller's contract, passed on.
        unsafe { System.dealloc(block, layout) }
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        self.reached();
        // SAFETY: the caller's contract, passed on.
        unsafe { System.realloc(block, layout, size) }
    }
}

#[global_allocator]
static WATCHED: Watched = Watched;

/// The child's end, by its line, with no request to the allocator from here on.
fn end(within: Duration) -> ! {
    let mut line = String::with_capacity(LINE.len() + 1);
    line.push_str(LINE);
    ENDING.set(true);
    lines::end(ENDED, line, within)
}

/// Runs this binary's test `name` as its child, whose standard error nobody
/// reads until it has ended: its status, and what it said.
fn ended(name: &str) -> (ExitStatus, String) {
    let mut child = Command::new(std::env::current_exe().expect("this test"));
    child.args(["--exact", name, "--nocapture"]).env(CHILD, "1").env("RUST_BACKTRACE", "1");
    let child = child.stdout(Stdio::null()).stderr(Stdio::piped()).spawn();
    let mut child = child.expect("the child");
    let status = child.wait().expect("the child ran");
    let mut said = String::new();
    child.stderr.expect("piped").read_to_string(&mut said).expect("utf-8");
    (status, said)
}

#[test]
fn an_exits_last_words_call_no_allocator() {
    if std::env::var_os(CHILD).is_some() {
        lines::start().expect("the writer's thread");
        end(lines::LINE_LATE);
    }
    let (status, said) = ended("an_exits_last_words_call_no_allocator");
    assert_eq!(status.code(), Some(ENDED), "EXIT_REACHES_ALLOCATOR: {status} — {said}");
    assert!(said.contains(&format!("{LINE}\n")), "the line is not out: {said}");
}

/// A panic's message is out before its backtrace is asked for: the text of one
/// reads the binary's symbols, and a node can end meanwhile.
#[test]
fn a_panics_message_goes_before_its_backtrace() {
    if std::env::var_os(CHILD).is_some() {
        lines::start().expect("the writer's thread");
        panic!("the text");
    }
    let (status, said) = ended("a_panics_message_goes_before_its_backtrace");
    let (message, trace) = said.split_once("stack backtrace:\n").expect("a backtrace");
    assert!(!status.success());
    assert!(message.contains("panicked at ") && message.contains(":\nthe text\n"), "{said}");
    assert!(!trace.is_empty(), "{said}");
}

/// Behind a full pipe and a full queue the exit gives its line up, and gives it
/// back to nobody: to free it is the allocator's.
#[cfg(target_os = "linux")]
#[test]
fn a_line_given_up_is_not_freed() {
    const PAGE: usize = 4_096;
    if std::env::var_os(CHILD).is_some() {
        lines::start().expect("the writer's thread");
        let says = |count: u64| (0..count).for_each(|_| lines::say("x".repeat(PAGE - 1)));
        // What this pipe holds, a line a page: a user with many pipes gets a smaller one.
        // SAFETY: fcntl(2) on this process's standard error, with no argument.
        let held = unsafe { libc::fcntl(libc::STDERR_FILENO, libc::F_GETPIPE_SZ) };
        says(u64::try_from(held).expect("a pipe") / PAGE as u64 + 1);
        while lines::unwritten() > 1 {
            std::thread::yield_now();
        }
        // The writer is in its write for good. More lines than the queue holds.
        says(2_000);
        end(Duration::from_millis(1));
    }
    let (status, said) = ended("a_line_given_up_is_not_freed");
    assert_eq!(status.code(), Some(ENDED), "EXIT_REACHES_ALLOCATOR: {status}");
    assert!(!said.contains(LINE), "the line went out: the queue was not full");
}
