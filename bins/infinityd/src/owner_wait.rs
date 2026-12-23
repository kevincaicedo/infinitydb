//! The wait for a data directory's last owner (ADR-0222 D1, D2): the main
//! thread's, after `LOCK` and before anything else of the directory, with no
//! cell running. The directory's own lock is free once the last request of
//! the last owner's rings has ended; until then nothing there is read,
//! written, made or unlinked.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use inf_runtime::lines::{self, LINE_LATE};
use inf_runtime::{FileSystem, OwnerHold};
use inf_server::limits::{OWNER_WRITES_POLL_MS, OWNER_WRITES_WAIT_MS_MAX};
use inf_server::{DataDirLock, DataDirLockError, TryHold, holder_text};

/// How a wait ended, its refusals apart.
enum Waited {
    Owned(OwnerHold),
    /// A stop was requested in it: nothing was read or changed.
    Stopped,
}

/// Owns `data_dir` or ends the process: the hold every cell's ring takes. Its
/// `LOCK` and the directory's own lock are the process's: never dropped, so
/// only the kernel gives them back, once the last thread has ended. A return
/// or an unwinding of `main` gives neither back over a thread that can still
/// write there, as the control thread can.
pub(crate) fn own_or_exit(data_dir: &Path, stop: &AtomicBool) -> &'static OwnerHold {
    let mut say = |line: &str| lines::say(format!("infinityd: {line}"));
    let owned = DataDirLock::acquire(data_dir).and_then(|lock| {
        if let Some(line) = outside_the_claim(lock.file_system()) {
            say(&line);
        }
        let bound = Duration::from_millis(OWNER_WRITES_WAIT_MS_MAX);
        own(&lock, bound, stop, &mut say).map(|waited| (lock, waited))
    });
    match owned {
        Ok((lock, Waited::Owned(hold))) => &Box::leak(Box::new((lock, hold))).1,
        Ok((_, Waited::Stopped)) => {
            lines::end(
                0,
                "infinityd: stop requested while waiting for the data directory's last owner"
                    .to_owned(),
                LINE_LATE,
            );
        }
        Err(refused) => {
            lines::end(1, format!("infinityd: {refused}"), LINE_LATE);
        }
    }
}

/// The directory's own lock, tried at once and then each
/// [`OWNER_WRITES_POLL_MS`] until `bound`. A free lock is no wait and no line.
fn own(
    lock: &DataDirLock,
    bound: Duration,
    stop: &AtomicBool,
    say: &mut impl FnMut(&str),
) -> Result<Waited, DataDirLockError> {
    let begun = now();
    if let TryHold::Owned(hold) = lock.try_hold()? {
        return Ok(Waited::Owned(hold));
    }
    say(&format!(
        "waiting for the data directory's last owner: {}: {}; at most {} ms (ADR-0222)",
        lock.data_dir().display(),
        holder_text(lock.holder().as_ref()),
        bound.as_millis()
    ));
    loop {
        // The stop first: a lock that frees at the same poll starts no node.
        // Canary: a stop requested in the wait is not served in it.
        if stop.load(Ordering::Acquire) && !cfg!(inf_canary_stop_ignored_in_wait) {
            return Ok(Waited::Stopped);
        }
        if let TryHold::Owned(hold) = lock.try_hold()? {
            let waited_ms = now().duration_since(begun).as_millis();
            say(&format!("waited {waited_ms} ms for the data directory's last owner"));
            return Ok(Waited::Owned(hold));
        }
        let waited = now().duration_since(begun);
        // Canary: the wait has no bound.
        if waited >= bound && !cfg!(inf_canary_owner_wait_unbounded) {
            return Err(
                lock.writes_in_flight(u64::try_from(waited.as_millis()).unwrap_or(u64::MAX))
            );
        }
        #[allow(clippy::disallowed_methods, reason = "process main thread: the boot's wait")]
        std::thread::sleep(Duration::from_millis(OWNER_WRITES_POLL_MS));
    }
}

fn now() -> Instant {
    #[allow(clippy::disallowed_methods, reason = "process main thread: the boot's wait")]
    let now = Instant::now();
    now
}

/// The line of a file system ADR-0222 D6 lets boot and claims nothing for.
fn outside_the_claim(file_system: FileSystem) -> Option<String> {
    let name = match file_system {
        FileSystem::Ext
        | FileSystem::Xfs
        | FileSystem::Btrfs
        | FileSystem::Tmpfs
        | FileSystem::NotAsked => return None,
        FileSystem::Overlay => "overlayfs".to_owned(),
        FileSystem::Fuse => "FUSE".to_owned(),
        FileSystem::Nfs => "NFS".to_owned(),
        FileSystem::Other(f_type) => format!("of type {f_type:#x}"),
    };
    Some(format!(
        "the data directory's file system is {name}, outside the supported ones: after a kill, \
         nothing is claimed about the killed node's last writes there (ADR-0222 D7)"
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_types, reason = "test-only: filesystem fixtures")]
    #![allow(clippy::disallowed_methods, reason = "test-only: filesystem fixtures and stamps")]
    use super::*;
    use std::fs::File;
    use std::path::PathBuf;

    fn fresh_dir(tag: &str) -> PathBuf {
        let stamp =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock");
        std::env::temp_dir().join(format!(
            "inf-owner-wait-{tag}-{}-{}",
            std::process::id(),
            stamp.as_nanos()
        ))
    }

    /// The directory's names, lengths and times: what a refused boot left.
    fn image(dir: &Path) -> Vec<(std::ffi::OsString, u64, std::time::SystemTime)> {
        let mut image: Vec<_> = std::fs::read_dir(dir)
            .expect("read")
            .map(|entry| {
                let entry = entry.expect("entry");
                let meta = entry.metadata().expect("metadata");
                (entry.file_name(), meta.len(), meta.modified().expect("time"))
            })
            .collect();
        image.sort();
        image
    }

    const BOUND: Duration = Duration::from_millis(50);

    /// A stop flag that ends an unbounded wait: the test's hang bound.
    fn hang_bound() -> &'static AtomicBool {
        let flag: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(20));
            flag.store(true, Ordering::Release);
        });
        flag
    }

    #[test]
    fn a_free_directory_is_owned_at_once_with_no_line() {
        let dir = fresh_dir("free");
        let lock = DataDirLock::acquire(&dir).expect("LOCK");
        let mut lines = Vec::new();
        let waited = own(&lock, BOUND, &AtomicBool::new(false), &mut |line: &str| {
            lines.push(line.to_owned());
        });
        assert!(matches!(waited, Ok(Waited::Owned(_))));
        assert!(lines.is_empty(), "{lines:?}");
    }

    /// A lock held for ever, shared or exclusive, is refused at the bound and
    /// not before, with nothing changed.
    #[test]
    fn a_lock_held_past_the_bound_is_refused_and_changes_nothing() {
        for shared in [false, true] {
            let dir = fresh_dir(if shared { "shared" } else { "exclusive" });
            let lock = DataDirLock::acquire(&dir).expect("LOCK");
            let foreign = File::open(&dir).expect("open");
            if shared { foreign.try_lock_shared() } else { foreign.try_lock() }.expect("free");
            let before = image(&dir);
            let mut lines = Vec::new();
            let refused = own(&lock, BOUND, hang_bound(), &mut |line: &str| {
                lines.push(line.to_owned());
            });
            let Err(DataDirLockError::WritesInFlight { waited_ms, holder, .. }) = refused else {
                panic!("no refusal at the bound (shared: {shared})")
            };
            assert!(waited_ms >= 50, "refused after {waited_ms} ms");
            if cfg!(target_os = "linux") {
                assert_eq!(holder.map(|holder| holder.pid), Some(std::process::id()));
            }
            assert_eq!(lines.len(), 1, "one line opens the wait: {lines:?}");
            assert_eq!(image(&dir), before);
        }
    }

    /// A living owner whose `LOCK` was deleted holds the directory's own lock
    /// still: the next boot, over a `LOCK` of its own, is refused at the bound.
    #[test]
    fn a_living_owner_with_its_lock_file_deleted_is_refused_at_the_bound() {
        let dir = fresh_dir("deleted");
        let owner = DataDirLock::acquire(&dir).expect("LOCK");
        let owned = owner.try_hold().expect("free");
        assert!(matches!(owned, TryHold::Owned(_)));
        std::fs::remove_file(owner.path()).expect("deleted");
        let second = DataDirLock::acquire(&dir).expect("a LOCK of its own");
        let refused = own(&second, BOUND, hang_bound(), &mut |_: &str| ());
        let Err(DataDirLockError::WritesInFlight { waited_ms, holder, .. }) = refused else {
            panic!("a living owner's directory is owned")
        };
        assert!(waited_ms >= 50, "refused after {waited_ms} ms");
        if cfg!(target_os = "linux") {
            assert_eq!(holder.map(|holder| holder.pid), Some(std::process::id()));
        }
    }

    /// A stop requested before the wait, or in it, ends the wait before the
    /// lock's next try, whether or not the lock is free by then.
    #[test]
    fn a_stop_in_the_wait_is_served_before_the_lock() {
        let dir = fresh_dir("stop");
        let lock = DataDirLock::acquire(&dir).expect("LOCK");
        let foreign = File::open(&dir).expect("open");
        foreign.try_lock().expect("free");
        let mut foreign = Some(foreign);
        let stop = AtomicBool::new(true);
        // The wait's line is said after the first try: the lock frees there.
        let waited = own(&lock, BOUND, &stop, &mut |_: &str| drop(foreign.take()));
        assert!(matches!(waited, Ok(Waited::Stopped)));
    }

    #[test]
    fn the_wait_ends_with_its_milliseconds_once_the_lock_is_free() {
        let dir = fresh_dir("ends");
        let lock = DataDirLock::acquire(&dir).expect("LOCK");
        let foreign = File::open(&dir).expect("open");
        foreign.try_lock().expect("free");
        let mut foreign = Some(foreign);
        let mut lines = Vec::new();
        let waited = own(&lock, BOUND, &AtomicBool::new(false), &mut |line: &str| {
            lines.push(line.to_owned());
            drop(foreign.take());
        });
        assert!(matches!(waited, Ok(Waited::Owned(_))));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].starts_with("waited ") && lines[1].contains(" ms "), "{lines:?}");
    }

    #[test]
    fn only_the_file_systems_of_the_claim_boot_without_a_line() {
        let claimed = [FileSystem::Ext, FileSystem::Xfs, FileSystem::Btrfs, FileSystem::Tmpfs];
        assert!(claimed.into_iter().all(|read| outside_the_claim(read).is_none()));
        let outside = [FileSystem::Fuse, FileSystem::Nfs, FileSystem::Other(0x2fc1_2fc1)];
        assert!(outside.into_iter().all(|read| outside_the_claim(read).is_some()));
    }
}
