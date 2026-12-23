//! The data directory's two locks (ADR-0232 D7, ADR-0222): a boot owns the
//! directory when it holds both and the path still names the directory, and
//! until then it reads, writes, unlinks and creates nothing there but `LOCK`.
//!
//! - `<data_dir>/LOCK`, held **exclusive** for the process's life. The kernel
//!   releases it on any exit, SIGKILL included, so the crash matrix's
//!   kill-and-restart needs no cleanup and no stale-lock heuristic exists to
//!   get wrong. Contention is a typed refusal, never a wait: a second owner
//!   of a directory is an operator error, not a queue. An older build takes
//!   this one alone.
//! - The directory itself, exclusive, on the one description every ring of
//!   the life holds ([`OwnerHold`]). It is free only when the last request of
//!   the last owner's rings has ended, so it is waited for, within
//!   [`OWNER_WRITES_WAIT_MS_MAX`](crate::limits::OWNER_WRITES_WAIT_MS_MAX):
//!   [`DataDirLock::try_hold`] is one try, the assembly's the loop.
//!
//! Two first boots can not both observe "no secret" and each write one; two
//! nodes can not serve one directory; and no write of a killed owner is in
//! flight when a boot first reads the log, on ext2-4, XFS, btrfs and tmpfs,
//! for a directory whose inode is unchanged and whose last owner was this
//! build (ADR-0222 D1; on any other file system nothing is claimed, and on
//! overlayfs, whose locks live on a mount's inode, a boot is refused).
//!
//! Boot code: blocking file I/O is fine here; no cell runs yet. The
//! simulators hold no lock (one process by construction; their seam is the
//! injected filesystem).

use std::fmt;
#[allow(clippy::disallowed_types, reason = "boot: data-directory lock before serving")]
use std::fs::{File, TryLockError};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use inf_runtime::lines::say;
use inf_runtime::{
    FileSystem, NamedDirectory, OwnerHold, PathNames, Pinned, file_system_of, open_directory,
    open_lock_at,
};

use crate::limits::{PROC_LOCKS_PASSES_MAX, PROC_LOCKS_READ_BYTES_MAX};

mod named;

use named::{DataDirNamed, Host};

/// The lock file's name under the data directory. Not data for the
/// ADR-0232 D2 predates rule (that looks at `META` and `shard-*`).
pub const LOCK_FILE: &str = "LOCK";
const LOCK_FILE_C: &std::ffi::CStr = c"LOCK";

/// Who holds a data directory's own lock, as `/proc/locks` shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockHolder {
    pub pid: u32,
    pub process: HolderProcess,
}

/// The process of a holder's number, as `/proc` shows it here. A name is the
/// process's own choice, so each byte of it that is not printable ASCII is
/// escaped: a line stays one line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HolderProcess {
    /// It lives.
    Living(String),
    /// It has ended and is not reaped, so what holds the lock is a write of
    /// its rings.
    Unreaped(String),
    /// None of that number: none is left, or this account is shown no other's.
    NotShown,
}

impl fmt::Display for LockHolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "held by pid {}", self.pid)?;
        match &self.process {
            HolderProcess::Living(name) => write!(f, " ({name})"),
            HolderProcess::Unreaped(name) => write!(
                f,
                " ({name}), ended and not reaped: its last writes may still be with the device"
            ),
            HolderProcess::NotShown => f.write_str(
                ", no process of that number is shown here: if it has ended, its last writes \
                 may still be with the device",
            ),
        }
    }
}

/// The holder's part of a line, best effort beside a refusal that is not:
/// `/proc/locks` names none on btrfs, nor one outside a container's namespace.
#[must_use]
pub fn holder_text(holder: Option<&LockHolder>) -> String {
    holder.map_or_else(|| "its holder is not shown here".to_owned(), ToString::to_string)
}

/// Why the directory could not be owned — each a boot refusal.
#[derive(Debug)]
pub enum DataDirLockError {
    /// Another process holds the lock.
    Held { path: PathBuf },
    /// The directory or its lock file could not be created, opened, read or
    /// locked.
    Io { path: PathBuf, err: io::Error },
    /// The directory is on overlayfs (ADR-0222 D6).
    StackedFileSystem { path: PathBuf },
    /// The path names another directory than the one locked, or none.
    DirectoryReplaced { path: PathBuf, names: PathNames },
    /// A cell's ring holds another directory than the one its log is in.
    NotTheHeldOne { path: PathBuf, held: PathBuf },
    /// The last owner's rings, or a foreign process, held the directory's
    /// lock past the bound.
    WritesInFlight { path: PathBuf, waited_ms: u64, holder: Option<LockHolder> },
}

/// What either check of the path, or a ring over another directory, leaves
/// behind: main's at the first one, where no cell runs, or one cell's.
const REFUSED_UNREAD: &str = "refused before its first read of the log, nothing of it changed";

impl fmt::Display for DataDirLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DataDirLockError::Held { path } => write!(
                f,
                "{}: held by another process — one process owns a data directory (ADR-0232 D7); \
                 stop it, or point this boot at another directory (fail-stop)",
                path.display()
            ),
            DataDirLockError::Io { path, err } => write!(f, "{}: {err}", path.display()),
            DataDirLockError::StackedFileSystem { path } => write!(
                f,
                "{}: the data directory is on overlayfs, where a restart can take its locks \
                 while a killed node's writes are still in flight (ADR-0222 D6); mount a volume \
                 or a host directory there (docker run -v infinitydb-data:{}) (fail-stop)",
                path.display(),
                path.display()
            ),
            DataDirLockError::DirectoryReplaced { path, names } => write!(
                f,
                "{}: the path names {} since this boot locked the data directory (ADR-0222 D1); \
                 {REFUSED_UNREAD} (fail-stop)",
                path.display(),
                match names {
                    PathNames::Nothing => "no directory",
                    PathNames::Another | PathNames::Same => "another directory",
                }
            ),
            DataDirLockError::NotTheHeldOne { path, held } => write!(
                f,
                "{}: the cell's ring holds {} and not this data directory (ADR-0222 D3); \
                 {REFUSED_UNREAD} (fail-stop)",
                path.display(),
                held.display()
            ),
            DataDirLockError::WritesInFlight { path, waited_ms, holder } => write!(
                f,
                "{}: the data directory's lock is still held after {waited_ms} ms, {} — a killed \
                 node's last writes, or another program's lock on the directory (ADR-0222 D2); \
                 nothing was read or changed, start again once it is released (fail-stop)",
                path.display(),
                holder_text(holder.as_ref())
            ),
        }
    }
}

impl std::error::Error for DataDirLockError {}

/// One try for the directory's own lock.
#[derive(Debug)]
pub enum TryHold {
    /// It is owned: every ring of this life takes the hold.
    Owned(OwnerHold),
    /// A dead owner's ring or a foreign process holds it.
    Busy,
}

/// The held `LOCK`, and the directory it is in, open. Dropping it (or the
/// process ending) releases `LOCK`; a node keeps it for its whole life.
#[derive(Debug)]
#[allow(clippy::disallowed_types, reason = "boot: data-directory lock before serving")]
pub struct DataDirLock {
    /// The open, locked file — the lock lives exactly as long as it.
    _file: File,
    path: PathBuf,
    /// The one description of the directory: what [`Self::try_hold`] locks
    /// and every ring registers.
    directory: File,
    named: NamedDirectory,
    file_system: FileSystem,
}

impl DataDirLock {
    /// Take `data_dir`'s `LOCK` (the directory made where absent, and its
    /// entry durable before `LOCK` is: ADR-0243 D2) or refuse.
    ///
    /// # Errors
    /// [`DataDirLockError::StackedFileSystem`] on overlayfs, with no `LOCK`
    /// made; [`DataDirLockError::Held`] when another process owns it;
    /// [`DataDirLockError::Io`] for any other failure.
    pub fn acquire(data_dir: &Path) -> Result<DataDirLock, DataDirLockError> {
        let dir_err = |err: io::Error| DataDirLockError::Io { path: data_dir.to_path_buf(), err };
        let named = DataDirNamed::of(&mut Host, data_dir).map_err(dir_err)?;
        if let Some(found) = &named.of_its_maker {
            say(format!(
                "infinityd: data directory {}: this process may not open its parent, so the \
                 directory's own entry there is its maker's to have synced",
                found.display()
            ));
        }
        let directory = open_directory(data_dir).map_err(dir_err)?;
        let file_system = file_system_of(&directory).map_err(dir_err)?;
        DataDirLock::acquire_in(data_dir, directory, file_system, named)
    }

    /// `LOCK` in the open `directory`, which `data_dir` named as it was
    /// opened: both locks are of this one, whatever the path names by now.
    #[allow(clippy::disallowed_types, reason = "boot: data-directory lock before serving")]
    fn acquire_in(
        data_dir: &Path,
        directory: File,
        file_system: FileSystem,
        _: DataDirNamed,
    ) -> Result<DataDirLock, DataDirLockError> {
        refuse_stacked(file_system, data_dir)?;
        let named = NamedDirectory::of(data_dir, &directory)
            .map_err(|err| DataDirLockError::Io { path: data_dir.to_path_buf(), err })?;
        let path = data_dir.join(LOCK_FILE);
        let io_err = |err: io::Error| DataDirLockError::Io { path: path.clone(), err };
        let file = open_lock_at(&directory, LOCK_FILE_C).map_err(io_err)?;
        match file.try_lock() {
            Ok(()) => Ok(DataDirLock { _file: file, path, directory, named, file_system }),
            Err(TryLockError::WouldBlock) => Err(DataDirLockError::Held { path }),
            Err(TryLockError::Error(err)) => Err(io_err(err)),
        }
    }

    /// The lock file's path (the boot line names it).
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The data directory's path.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        self.named.path()
    }

    /// The file system the directory is on (ADR-0222 D6).
    #[must_use]
    pub fn file_system(&self) -> FileSystem {
        self.file_system
    }

    /// One try for the directory's own lock, then the path's first check: an
    /// [`OwnerHold`] exists only over a directory that this boot has locked
    /// and that the path still names (ADR-0222 D1, D3).
    ///
    /// # Errors
    /// [`DataDirLockError::DirectoryReplaced`] when the path names another
    /// directory or none; [`DataDirLockError::Io`] for a lock or a `stat`
    /// that fails.
    pub fn try_hold(&self) -> Result<TryHold, DataDirLockError> {
        let path = || self.named.path().to_path_buf();
        let io_err = |err: io::Error| DataDirLockError::Io { path: path(), err };
        match self.directory.try_lock() {
            Ok(()) => {}
            // Canary: a boot owns a directory its last owner's rings still hold.
            Err(TryLockError::WouldBlock) if cfg!(inf_canary_owner_wait_skipped) => {}
            Err(TryLockError::WouldBlock) => return Ok(TryHold::Busy),
            Err(TryLockError::Error(err)) => return Err(io_err(err)),
        }
        match self.named.still_named().map_err(io_err)? {
            PathNames::Same => {}
            // Canary: a boot owns a directory its path does not name.
            PathNames::Another | PathNames::Nothing if cfg!(inf_canary_path_check_skipped) => {}
            names @ (PathNames::Another | PathNames::Nothing) => {
                return Err(DataDirLockError::DirectoryReplaced { path: path(), names });
            }
        }
        // A duplicate is the same description, so the same lock.
        // Canary: the hold is another open of the directory, with no lock on it.
        let held = if cfg!(inf_canary_hold_other_description) {
            open_directory(self.named.path())
        } else {
            self.directory.try_clone()
        }
        .map_err(io_err)?;
        let named = NamedDirectory::of(self.named.path(), &held).map_err(io_err)?;
        #[allow(clippy::disallowed_methods, reason = "hold: this boot's, both locks held")]
        let hold = OwnerHold::raw(Some((held, named)));
        Ok(TryHold::Owned(hold))
    }

    /// Who holds the directory's own lock, where the kernel shows it.
    #[must_use]
    pub fn holder(&self) -> Option<LockHolder> {
        lock_holder(Path::new("/proc"), &self.named.proc_locks_name()?)
    }

    /// The refusal of a wait that has reached its bound.
    #[must_use]
    pub fn writes_in_flight(&self, waited_ms: u64) -> DataDirLockError {
        DataDirLockError::WritesInFlight {
            path: self.named.path().to_path_buf(),
            waited_ms,
            holder: self.holder(),
        }
    }
}

/// A harness's hold of `data_dir`: its own lock, waited for in the kernel
/// while it frees the rings of a life before this one, without `LOCK`, which
/// lives of one test process would contend for.
///
/// # Errors
/// The directory's open, lock or `fstat`.
#[cfg(feature = "test-support")]
pub fn hold_for_test(data_dir: &Path) -> io::Result<OwnerHold> {
    let held = open_directory(data_dir)?;
    held.lock()?;
    let named = NamedDirectory::of(data_dir, &held)?;
    #[allow(clippy::disallowed_methods, reason = "hold: a harness's, its own lock held")]
    let hold = OwnerHold::raw(Some((held, named)));
    Ok(hold)
}

/// Refuses a data directory on a file system whose locks are not its inodes'
/// own (ADR-0222 D6).
fn refuse_stacked(file_system: FileSystem, data_dir: &Path) -> Result<(), DataDirLockError> {
    // Canary: a boot owns a directory on overlayfs.
    if file_system == FileSystem::Overlay && !cfg!(inf_canary_fs_check_skipped) {
        return Err(DataDirLockError::StackedFileSystem { path: data_dir.to_path_buf() });
    }
    Ok(())
}

/// Whether a cell may recover the log of `data_dir` over `pinned`: its ring
/// holds that directory (ADR-0222 D3) and the path still names it, the second
/// check of D1, as the cell begins its recovery; the device probe lies between
/// the first and here. The simulator's ring holds none, and is asked neither.
pub(crate) fn still_owned(pinned: &Pinned, data_dir: &Path) -> Result<(), DataDirLockError> {
    let Some(held) = pinned.path() else { return Ok(()) };
    if held != data_dir {
        let (path, held) = (data_dir.to_path_buf(), held.to_path_buf());
        return Err(DataDirLockError::NotTheHeldOne { path, held });
    }
    let path = || data_dir.to_path_buf();
    match pinned.still_named() {
        Ok(PathNames::Same) => Ok(()),
        // Canary: a cell recovers over a directory its path does not name.
        Ok(PathNames::Another | PathNames::Nothing) if cfg!(inf_canary_path_recheck_skipped) => {
            Ok(())
        }
        Ok(names @ (PathNames::Another | PathNames::Nothing)) => {
            Err(DataDirLockError::DirectoryReplaced { path: path(), names })
        }
        Err(err) => Err(DataDirLockError::Io { path: path(), err }),
    }
}

/// The flock holder of the inode `at`, as `proc` shows it.
#[allow(clippy::disallowed_types, reason = "boot: a refusal's text, before serving")]
fn lock_holder(proc: &Path, at: &str) -> Option<LockHolder> {
    let pid = holder_pid(|| File::open(proc.join("locks")), at)?;
    let read = |name: &str| {
        #[allow(clippy::disallowed_methods, reason = "boot: a refusal's text, before serving")]
        let bytes = std::fs::read(proc.join(format!("{pid}/{name}")));
        bytes.ok()
    };
    let process = read("comm").map_or(HolderProcess::NotShown, |comm| {
        let name = comm.strip_suffix(b"\n").unwrap_or(&comm).escape_ascii().to_string();
        if read("stat").is_some_and(|stat| has_ended(&stat)) {
            HolderProcess::Unreaped(name)
        } else {
            HolderProcess::Living(name)
        }
    });
    Some(LockHolder { pid, process })
}

/// The process that holds a flock at the inode `at`; `locks` opens
/// `/proc/locks` for a pass over it.
///
/// A pass is no snapshot. Each `read` takes the kernel's lock for a page of
/// lines at most and the next goes on at an ordinal, so a lock released between
/// two of them, anywhere on the machine, moves the lines up and hides the one
/// that stood next. No other file names the holder of a lock its process has
/// left to a ring, so one that a pass does not show is looked for in another.
fn holder_pid<R: Read>(mut locks: impl FnMut() -> io::Result<R>, at: &str) -> Option<u32> {
    /// A page of the kernel's on every target: more `read`s are more cuts.
    const PIECE_BYTES: usize = 64 << 10;
    let mut left = PROC_LOCKS_READ_BYTES_MAX;
    for _ in 0..PROC_LOCKS_PASSES_MAX {
        let mut table = BufReader::with_capacity(PIECE_BYTES, locks().ok()?.take(left));
        let mut lines = table.by_ref().lines().map_while(Result::ok);
        if let Some(pid) = lines.find_map(|line| holder_at(&line, at)) {
            return Some(pid);
        }
        left = table.get_ref().limit();
    }
    None
}

/// The holder a line of `/proc/locks` names, if it is of a flock at the inode
/// `at`: `1: FLOCK  ADVISORY  WRITE <pid> <major>:<minor>:<inode> 0 EOF`. A
/// waiter's has `->` after its number, and a line the read's bound cut may end
/// inside the inode.
fn holder_at(line: &str, at: &str) -> Option<u32> {
    let mut fields = line.split_whitespace().skip(1);
    (fields.next()? == "FLOCK").then_some(())?;
    let pid = fields.nth(2)?;
    (fields.next()? == at && fields.next().is_some()).then(|| pid.parse().ok())?
}

/// Whether a process's `stat` says that it has ended: the state after the last
/// `)`, which the process's own name may hold too.
fn has_ended(stat: &[u8]) -> bool {
    let state = stat.rsplit(|&byte| byte == b')').next().unwrap_or_default();
    state.starts_with(b" Z") || state.starts_with(b" X")
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: real filesystem fixtures")]
#[allow(clippy::disallowed_types, reason = "test-only: real filesystem fixtures")]
mod tests {
    use super::*;

    fn named(dir: &Path) -> DataDirNamed {
        DataDirNamed::of(&mut Host, dir).expect("named")
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "test-only: a wall-clock stamp names the scratch dir"
    )]
    fn fresh_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "inf-data-dir-lock-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// Every file system the rule reads, by its `f_type`, and two it does not.
    #[test]
    fn overlayfs_alone_is_refused_of_the_file_systems() {
        let path = Path::new("/data");
        for f_type in [0xef53, 0x5846_5342, 0x9123_683e, 0x0102_1994, 0x6573_5546, 0x6969, 1, 0] {
            assert!(refuse_stacked(FileSystem::of_type(f_type), path).is_ok(), "{f_type:#x}");
        }
        let refused = refuse_stacked(FileSystem::of_type(0x794c_7630), path);
        let Err(DataDirLockError::StackedFileSystem { path: named }) = refused else {
            panic!("overlayfs is refused: {refused:?}")
        };
        assert_eq!(named, path);
        let text = DataDirLockError::StackedFileSystem { path: named }.to_string();
        assert!(text.contains("is on overlayfs") && text.contains("-v infinitydb-data:/data"));
    }

    /// On overlayfs the boot is refused before it has made `LOCK`.
    #[test]
    fn a_boot_on_overlayfs_makes_no_lock_file() {
        let dir = fresh_dir("overlay");
        std::fs::create_dir_all(&dir).expect("dir");
        let acquired = |file_system| {
            let directory = open_directory(&dir).expect("open");
            DataDirLock::acquire_in(&dir, directory, file_system, named(&dir))
        };
        let refused = acquired(FileSystem::Overlay);
        assert!(matches!(refused, Err(DataDirLockError::StackedFileSystem { .. })), "{refused:?}");
        assert_eq!(std::fs::read_dir(&dir).expect("read").count(), 0, "no LOCK was made");
        assert!(acquired(FileSystem::Ext).is_ok());
    }

    /// Both locks are of the directory the boot opened: one that the path is
    /// turned to before `LOCK` is made gets none.
    #[test]
    fn both_locks_are_of_the_directory_the_boot_opened() {
        let dir = fresh_dir("turned");
        std::fs::create_dir_all(&dir).expect("dir");
        let directory = open_directory(&dir).expect("open");
        let moved = dir.with_extension("moved");
        std::fs::rename(&dir, &moved).expect("rename");
        std::fs::create_dir(&dir).expect("another");
        let lock =
            DataDirLock::acquire_in(&dir, directory, FileSystem::Ext, named(&dir)).expect("LOCK");
        assert!(moved.join(LOCK_FILE).exists(), "LOCK is in the directory that was opened");
        assert!(!dir.join(LOCK_FILE).exists(), "LOCK is in another directory");
        let replaced = lock.try_hold();
        assert!(
            matches!(replaced, Err(DataDirLockError::DirectoryReplaced { .. })),
            "{replaced:?}"
        );
    }

    /// ADR-0232 D7 within one process: a second `acquire` on a held
    /// directory is the typed refusal (the lock is per open file, so a
    /// second handle contends exactly as a second process would); the
    /// release on drop lets the next owner in.
    #[test]
    fn a_held_directory_refuses_a_second_owner_until_released() {
        let dir = fresh_dir("held");
        let first = DataDirLock::acquire(&dir).expect("first owner");
        assert_eq!(first.path(), dir.join(LOCK_FILE));
        let err = DataDirLock::acquire(&dir).expect_err("second owner refused");
        assert!(matches!(err, DataDirLockError::Held { .. }), "{err}");
        assert!(err.to_string().contains("held by another process"), "{err}");
        drop(first);
        let _next = DataDirLock::acquire(&dir).expect("released on drop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A foreign lock on the directory: the try answers busy for as long as it
    /// is held, whichever kind it is, names its holder, and writes nothing.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_directory_another_description_holds_is_busy_and_names_its_holder() {
        let dir = fresh_dir("busy");
        let lock = DataDirLock::acquire(&dir).expect("LOCK");
        for shared in [false, true] {
            let foreign = File::open(&dir).expect("open");
            if shared { foreign.try_lock_shared() } else { foreign.try_lock() }.expect("free");
            assert!(matches!(lock.try_hold(), Ok(TryHold::Busy)), "shared: {shared}");
            let holder = lock.holder().expect("shown by /proc/locks");
            assert_eq!(holder.pid, std::process::id());
            let err = lock.writes_in_flight(50);
            assert!(err.to_string().contains(&format!("pid {}", holder.pid)), "{err}");
            assert_eq!(std::fs::read_dir(&dir).expect("read").count(), 1, "LOCK alone");
            drop(foreign);
        }
        assert!(matches!(lock.try_hold(), Ok(TryHold::Owned(_))));
    }

    /// The hold is the description the boot locked, so the rings that take it
    /// keep the directory: with the boot's own lock gone it stays locked, and
    /// it is free once the hold goes.
    #[test]
    fn a_hold_alone_keeps_the_directory_locked_until_it_drops() {
        let dir = fresh_dir("hold");
        let lock = DataDirLock::acquire(&dir).expect("LOCK");
        let Ok(TryHold::Owned(hold)) = lock.try_hold() else { panic!("a free directory") };
        drop(lock);
        let next = File::open(&dir).expect("open");
        let tried = next.try_lock();
        assert!(
            matches!(tried, Err(TryLockError::WouldBlock)),
            "the hold alone keeps the directory locked: {tried:?}"
        );
        drop(hold);
        // A child another test forks holds a copy until its exec: a hang bound.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while next.try_lock().is_err() {
            assert!(std::time::Instant::now() < deadline, "the hold is gone, its lock is not");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// A holder of pid 7 whose `/proc` files are `comm` and `stat`.
    fn holder_of(tag: &str, locks: &str, comm: &[u8], stat: &[u8]) -> Option<LockHolder> {
        let proc = fresh_dir(tag);
        std::fs::create_dir_all(proc.join("7")).expect("pid 7");
        std::fs::write(proc.join("7/comm"), comm).expect("comm");
        std::fs::write(proc.join("7/stat"), stat).expect("stat");
        std::fs::write(proc.join("locks"), locks).expect("locks");
        lock_holder(&proc, "103:02:99")
    }

    const MINE: &str = "3: FLOCK  ADVISORY  READ 7 103:02:99 0 EOF\n";

    /// A waiter's line, another lock's, another inode's and another device's name no holder.
    #[test]
    fn a_holder_is_the_flock_at_the_directorys_own_inode() {
        let others = "1: POSIX  ADVISORY  WRITE 5 103:02:99 0 EOF\n\
                      2: FLOCK  ADVISORY  WRITE 5 103:02:98 0 EOF\n\
                      4: FLOCK  ADVISORY  WRITE 5 103:03:99 0 EOF\n\
                      2: -> FLOCK  ADVISORY  WRITE 5 103:02:99 0 EOF\n";
        let holder = |locks: &str| holder_of("proc", locks, b"flock\n", b"7 (flock) S 1 7");
        assert_eq!(holder(others), None);
        let living = HolderProcess::Living("flock".to_owned());
        let mine = holder(&format!("{others}{MINE}"));
        assert_eq!(mine, Some(LockHolder { pid: 7, process: living }));
    }

    /// A table that is asked for a page of the kernel's a `read` at least:
    /// each `read` more is one more place for a pass to miss a line.
    struct Table<'a>(&'a [u8]);

    impl Read for Table<'_> {
        fn read(&mut self, piece: &mut [u8]) -> io::Result<usize> {
            assert!(piece.len() >= 4_096, "a read of {} bytes", piece.len());
            self.0.read(piece)
        }
    }

    /// The pid a run of tables shows, each a pass of its own, and the passes
    /// that were made.
    fn over(tables: &[&str], at: &str) -> (Option<u32>, usize) {
        let mut passes = 0;
        let pid = holder_pid(
            || {
                passes += 1;
                Ok(Table(tables[(passes - 1).min(tables.len() - 1)].as_bytes()))
            },
            at,
        );
        (pid, passes)
    }

    /// A pass can miss a lock that is held throughout, so a holder is looked
    /// for again, a bounded number of times, and never past the one it is in.
    #[test]
    fn a_holder_one_pass_misses_is_found_by_the_next() {
        const OTHERS: &str = "1: FLOCK  ADVISORY  WRITE 5 103:02:98 0 EOF\n";
        let passes_max = PROC_LOCKS_PASSES_MAX as usize;
        assert_eq!(over(&[MINE], "103:02:99"), (Some(7), 1));
        assert_eq!(over(&[OTHERS, MINE], "103:02:99"), (Some(7), 2));
        let mut late = vec![OTHERS; passes_max - 1];
        late.push(MINE);
        assert_eq!(over(&late, "103:02:99"), (Some(7), passes_max));
        assert_eq!(over(&[OTHERS], "103:02:99"), (None, passes_max), "a btrfs directory's");
    }

    /// The bytes read are bounded over the passes together, and a line that
    /// bound cuts names no holder: its inode may be the head of another.
    #[test]
    fn the_bytes_of_every_pass_are_one_budget() {
        let budget = usize::try_from(PROC_LOCKS_READ_BYTES_MAX).expect("fits");
        let filler = "1: POSIX  ADVISORY  WRITE 5 103:02:98 0 EOF\n";
        let table = |bytes: usize| {
            let lines = filler.repeat(bytes / filler.len());
            format!("{}{lines}", " ".repeat(bytes - lines.len()))
        };
        let half = table(budget / 2);
        let after = format!("{half}{MINE}");
        assert_eq!(over(&[&half, MINE], "103:02:99").0, Some(7));
        assert_eq!(over(&[&half, &after], "103:02:99").0, None, "past the budget");
        let cut_at = MINE.find("103:02:99").expect("its inode") + "103:02:9".len();
        let cut = format!("{}{MINE}", table(budget - cut_at));
        assert_eq!(over(&[&cut], "103:02:9").0, None, "a cut line's inode");
        assert_eq!(over(&[&cut[1..]], "103:02:99").0, None, "nor its own, unproven whole");
    }

    /// Living, ended and not reaped, and not shown are three answers, each by
    /// what `/proc` says, and none is guessed from a name that is not text.
    #[test]
    fn a_holders_process_is_named_as_proc_shows_it() {
        let living = |comm: &[u8], stat: &[u8]| {
            holder_of("living", MINE, comm, stat).expect("held").to_string()
        };
        assert_eq!(living(b"flock\n", b"7 (flock) S 1 7"), "held by pid 7 (flock)");
        assert_eq!(living(b"a) Z\n", b"7 (a) Z) S 1 7"), "held by pid 7 (a) Z)");
        assert_eq!(living(b"\xff\n", b"7 (\xff) D 1 7"), r"held by pid 7 (\xff)");
        assert_eq!(living(b"a\nb\n", b"7 (a\\nb) R 1 7"), r"held by pid 7 (a\nb)");
        for ended in [b"7 (infinityd) Z 1 7", b"7 (infinityd) X 1 7"] {
            let ended = living(b"infinityd\n", ended);
            let said = "held by pid 7 (infinityd), ended and not reaped";
            assert!(ended.starts_with(said), "{ended}");
        }
        let gone = MINE.replace("READ 7", "WRITE 8");
        let gone = holder_of("gone", &gone, b"", b"").expect("held");
        assert_eq!(gone, LockHolder { pid: 8, process: HolderProcess::NotShown });
        assert!(gone.to_string().contains("no process of that number is shown here"), "{gone}");
    }

    /// A ring's hold is of one directory, and a cell's log is in the one its
    /// configuration names: where they are two, the log has no lock on it.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_ring_over_another_directory_than_the_logs_is_refused() {
        use inf_foundation::CellId;
        use inf_foundation::bounded::{Cap, CapCensus, CapFill};
        use inf_runtime::{
            CellLoop, ExecutorLayout, LoopConfig, RingEntries, TimerSet, UringConfig, UringDriver,
        };
        const OWNERS: Cap = Cap::entries::<1>("data-dir-lock-owners", CapFill::Serving);
        let (dir, other) = (fresh_dir("held-ring"), fresh_dir("other-ring"));
        let lock = DataDirLock::acquire(&dir).expect("LOCK");
        drop(DataDirLock::acquire(&other).expect("another"));
        let Ok(TryHold::Owned(hold)) = lock.try_hold() else { panic!("a free directory") };
        let driver =
            UringDriver::pinned(RingEntries::of::<8>(), UringConfig::from_lookup(|_| None), hold)
                .expect("ring");
        let (census, serve_mark) = CapCensus::new(CellId(0));
        let timers = TimerSet::build(OWNERS, &census).expect("the timer set");
        let executor = ExecutorLayout::new(&census).build().expect("no class");
        let pool = inf_alloc::BufferPool::new(4, 4096);
        let (clock, config) = (inf_foundation::time::StdClock::new(), LoopConfig::default());
        let cell = CellLoop::new(driver, clock, pool, config, serve_mark, timers, executor);
        let pinned = cell.pinned().expect("pinned");
        assert!(still_owned(pinned, &dir).is_ok());
        let refused = still_owned(pinned, &other);
        let Err(err @ DataDirLockError::NotTheHeldOne { .. }) = refused else {
            panic!("a log recovers over a directory its ring does not hold: {refused:?}")
        };
        let text = err.to_string();
        let names = [&dir, &other].map(|dir| text.contains(&dir.display().to_string()));
        assert_eq!(names, [true; 2], "{text}");
    }

    /// A path that names another directory, or none, by the time of the first
    /// check mints no hold: what the files are opened by is not what is locked.
    #[test]
    fn a_directory_the_path_no_longer_names_is_refused() {
        let dir = fresh_dir("replaced");
        let lock = DataDirLock::acquire(&dir).expect("LOCK");
        std::fs::rename(&dir, dir.with_extension("moved")).expect("rename");
        let gone = lock.try_hold().expect_err("no directory");
        assert!(gone.to_string().contains("names no directory"), "{gone}");
        let lock = DataDirLock::acquire(&dir).expect("LOCK, of a new one");
        std::fs::rename(&dir, dir.with_extension("again")).expect("rename");
        std::fs::create_dir(&dir).expect("another");
        let other = lock.try_hold().expect_err("another directory");
        assert!(other.to_string().contains("names another directory"), "{other}");
        let unread =
            "; refused before its first read of the log, nothing of it changed (fail-stop)";
        assert!(other.to_string().ends_with(unread), "{other}");
    }
}
