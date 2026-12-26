#![allow(clippy::disallowed_methods, reason = "test target: a child process, not cell code")]
//! An exit's last words ask nothing of the allocator (ADR-0231 D3): a thread
//! stopped for good inside it holds a lock of it, and the end of the process
//! must not wait for that lock. The child ends itself by
//! `inf_runtime::lines::end` under an allocator that ends the process, with a
//! status of its own, at the first request or free of the thread that ends it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::process::{Command, Stdio};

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

#[test]
fn an_exits_last_words_call_no_allocator() {
    if std::env::var_os(CHILD).is_some() {
        lines::start().expect("the writer's thread");
        let mut line = String::with_capacity(LINE.len() + 1);
        line.push_str(LINE);
        ENDING.set(true);
        lines::end(ENDED, line, lines::LINE_LATE);
    }
    let mut child = Command::new(std::env::current_exe().expect("this test"));
    child.args(["--exact", "an_exits_last_words_call_no_allocator", "--nocapture"]);
    let ended = child.env(CHILD, "1").stdout(Stdio::null()).output().expect("the child ran");
    let said = String::from_utf8_lossy(&ended.stderr);
    assert_eq!(
        ended.status.code(),
        Some(ENDED),
        "EXIT_REACHES_ALLOCATOR: {} — {said}",
        ended.status
    );
    assert!(said.contains(&format!("{LINE}\n")), "the line is not out: {said}");
}
