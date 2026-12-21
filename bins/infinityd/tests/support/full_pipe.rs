//! A standard error nobody reads: a pipe filled to its last byte.

use std::io::{ErrorKind, PipeReader, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;

/// Fills the pipe `reads` is the read end of, a byte a write, so no page of it
/// keeps room: full is `EAGAIN`, never a count of bytes. The writes go through
/// an open of the pipe's own, so `O_NONBLOCK` is this end's alone: a duplicate
/// would share the flag with the node, whose writes would fail, not wait.
pub fn fill(reads: &PipeReader) {
    let path = format!("/proc/self/fd/{}", reads.as_raw_fd());
    let mut writes = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .expect("the pipe opens again");
    let full = loop {
        if let Err(error) = writes.write_all(b"#") {
            break error;
        }
    };
    assert_eq!(full.kind(), ErrorKind::WouldBlock, "the pipe's fill: {full}");
}
