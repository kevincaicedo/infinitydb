//! The process's open-file limit (`RLIMIT_NOFILE`): a shell and systemd give a
//! soft limit of 1,024 beside a hard one far above it, for programs that call
//! `select`. This one does not, so its process takes the hard one, once, at its
//! start, before anything of a cell opens a descriptor.
#![allow(unsafe_code)]

use std::io;

/// The soft limit the kernel takes under a hard one of `max`: macOS refuses
/// more than its `OPEN_MAX`, which `libc` does not name (`sys/syslimits.h`).
#[cfg(target_os = "macos")]
fn highest_soft(max: libc::rlim_t) -> libc::rlim_t {
    const OPEN_MAX: libc::rlim_t = 10_240;
    max.min(OPEN_MAX)
}
#[cfg(not(target_os = "macos"))]
fn highest_soft(max: libc::rlim_t) -> libc::rlim_t {
    max
}

/// The process's limit as it was found and as it stands.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct OpenFiles {
    /// The soft limit the process was started with.
    pub found: u64,
    /// The soft limit from here on: the most descriptors it may hold.
    pub now: u64,
}

/// Raises the soft limit to the hard one, which asks for no privilege.
///
/// # Errors
/// The kernel's refusal of the read or of the raise.
pub fn raise_open_files() -> io::Result<OpenFiles> {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `limit` is a live, writable `rlimit` the call fills before it
    // returns; the kernel keeps no pointer to it.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let found = limit.rlim_cur;
    let hard = highest_soft(limit.rlim_max);
    // Canary: the node keeps the soft limit it was started with.
    if hard <= found || cfg!(inf_canary_open_limit_unraised) {
        return Ok(OpenFiles { found, now: found });
    }
    limit.rlim_cur = hard;
    // SAFETY: `limit` is a live `rlimit` the kernel copies before the call
    // returns; its hard half is the one read above, so none is given up.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(OpenFiles { found, now: hard })
}
