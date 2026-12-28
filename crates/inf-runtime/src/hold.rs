//! The hold of a data directory (ADR-0222 D1, D3): the flocked directory as
//! [`OwnerHold`], and [`Pinned`], a ring that keeps it.
//!
//! A flock ends with the last reference to its open file description. Each
//! ring of a life holds the directory's locked description in its
//! registered-file table from before its first request, and the kernel drops
//! a ring's files only after its last request has ended. So the lock of a
//! dead life is free only when nothing its rings were asked to write can
//! land any more.
//!
//! The types carry the order. A [`Pinned`] over a directory is made only by
//! a driver of this crate that has registered the hold; the one way to a
//! `&Pinned` is the loop that owns that driver
//! ([`CellLoop::pinned`](crate::CellLoop::pinned)); and a cell's recovery
//! takes one and asks it whether the path still names the directory.

#[allow(clippy::disallowed_types, reason = "boot: the data directory's hold, before serving")]
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use inf_foundation::CellId;

use crate::reactor::LoopSeal;

/// Which directory a path names, against the one it was opened by.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PathNames {
    /// The same one.
    Same,
    /// Another one.
    Another,
    /// None: the path is gone.
    Nothing,
}

/// A directory by its inode, and the path it was opened by. No descriptor:
/// only the hold and its rings keep the directory's lock.
#[derive(Debug)]
pub struct NamedDirectory {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl NamedDirectory {
    /// The open `directory`, opened by `path`.
    ///
    /// # Errors
    /// `directory`'s `fstat` failing.
    #[allow(clippy::disallowed_types, reason = "boot: the data directory's hold, before serving")]
    pub fn of(path: &Path, directory: &File) -> io::Result<NamedDirectory> {
        let held = directory.metadata()?;
        Ok(NamedDirectory { path: path.to_path_buf(), device: held.dev(), inode: held.ino() })
    }

    /// The path it was opened by.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The directory as `/proc/locks` writes it, `<major>:<minor>:<inode>`,
    /// the device in hexadecimal; none where there is no such file.
    #[must_use]
    pub fn proc_locks_name(&self) -> Option<String> {
        #[cfg(target_os = "linux")]
        let name = {
            let (major, minor) = (libc::major(self.device), libc::minor(self.device));
            Some(format!("{major:02x}:{minor:02x}:{}", self.inode))
        };
        #[cfg(not(target_os = "linux"))]
        let name = None;
        name
    }

    /// Which directory the path names by now (ADR-0222 D1's third fact):
    /// files are opened by path, so a boot whose lock is on another inode
    /// than the path's holds nothing of what it opens. One `stat`.
    ///
    /// # Errors
    /// The path's `stat` failing, the path being gone apart.
    pub fn still_named(&self) -> io::Result<PathNames> {
        #[allow(clippy::disallowed_methods, reason = "boot: which directory the path names")]
        let named = std::fs::metadata(&self.path);
        match named {
            Ok(named) if (named.dev(), named.ino()) == (self.device, self.inode) => {
                Ok(PathNames::Same)
            }
            Ok(_) => Ok(PathNames::Another),
            Err(gone) if gone.kind() == io::ErrorKind::NotFound => Ok(PathNames::Nothing),
            Err(err) => Err(err),
        }
    }
}

/// A data directory's lock, owned (ADR-0222 D3): shared by the node's cells,
/// each of which registers it in its ring. Over no directory in the
/// simulator, which has none.
#[derive(Clone, Debug)]
#[allow(clippy::disallowed_types, reason = "boot: the data directory's hold, before serving")]
pub struct OwnerHold(Option<Arc<(File, Arc<NamedDirectory>)>>);

impl OwnerHold {
    /// A hold by its maker's word: that the directory is flocked exclusive on
    /// the descriptor given, the wait for its last owner over, and its path
    /// found to name it. Only `inf-server`'s `DataDirLock::try_hold` can say
    /// that, and only the simulator has no directory to say it of.
    #[must_use]
    #[allow(clippy::disallowed_types, reason = "boot: the data directory's hold, before serving")]
    pub fn raw(directory: Option<(File, NamedDirectory)>) -> OwnerHold {
        OwnerHold(directory.map(|(file, named)| Arc::new((file, Arc::new(named)))))
    }

    /// The locked descriptor, for a driver to register; none over no
    /// directory.
    #[cfg(all(target_os = "linux", feature = "uring"))]
    pub(crate) fn descriptor(&self) -> Option<std::os::fd::RawFd> {
        self.0.as_ref().map(|held| held.0.as_raw_fd())
    }
}

/// A driver whose ring keeps the data directory's hold until its last
/// request ends, or over no directory. A cell's recovery takes it. It owns
/// no descriptor: what keeps the lock is the ring's own entry.
#[derive(Debug)]
pub struct Pinned(Option<Arc<NamedDirectory>>);

impl Pinned {
    /// The pin of a driver of this crate: `hold` is in its ring, or every
    /// file write it makes ends inside the call that makes it.
    #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "uring")))]
    pub(crate) fn over(hold: &OwnerHold) -> Pinned {
        Pinned(hold.0.as_ref().map(|held| Arc::clone(&held.1)))
    }

    /// The pin of a driver with no directory (the simulator's, whose writes
    /// are the harness's to resolve before the next boot opens a file). A
    /// hold over a directory comes back: only its ring's driver pins it.
    ///
    /// # Errors
    /// `hold` is over a directory.
    pub fn over_no_directory(hold: OwnerHold) -> Result<Pinned, OwnerHold> {
        if hold.0.is_some() { Err(hold) } else { Ok(Pinned(None)) }
    }

    /// Whether the path still names the held directory (ADR-0222 D1): asked
    /// as a cell begins its recovery, after the device probe, which lies
    /// between the first check and the ring. One `stat`; always
    /// [`PathNames::Same`] over no directory, with no system call (L7).
    ///
    /// # Errors
    /// As [`NamedDirectory::still_named`].
    pub fn still_named(&self) -> io::Result<PathNames> {
        self.0.as_ref().map_or(Ok(PathNames::Same), |held| held.still_named())
    }

    /// The held directory's path; none over no directory.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.0.as_ref().map(|held| held.path())
    }
}

/// What the kernel still has of a cell's own memory for a request of its
/// ring: the bytes a [`StableBytes`](crate::StableBytes) or a
/// [`StableBytesMut`](crate::StableBytesMut) names, or those of a
/// [`StableName`](crate::StableName), until the request ends.
#[must_use]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CellMemory {
    /// No request is over it.
    Free,
    /// A file write or read, or a tier file's open or create, has not been
    /// reaped.
    InFlight,
}

/// Ends the process where a panic unwinds out of the frame that owns a cell's
/// loop and its plane. Declared there after both, it drops before either: a
/// closed ring ends no file request, so what one reads or fills is the cell's
/// until the process has ended. A deeper frame's own locals drop before it, so
/// none of them drops such memory: [`CellLoop::release`](crate::CellLoop::release),
/// which takes the plane, keeps it from its own drop.
#[must_use]
pub struct EndsOnPanic {
    cell: CellId,
    end: fn(CellId) -> !,
}

impl EndsOnPanic {
    /// Ends the process by `end`, for a panic of `cell`'s thread.
    pub fn of(cell: CellId, end: fn(CellId) -> !) -> EndsOnPanic {
        EndsOnPanic { cell, end }
    }
}

impl Drop for EndsOnPanic {
    fn drop(&mut self) {
        // Canary: the panic unwinds the loop and the plane.
        if std::thread::panicking() && !cfg!(inf_canary_cell_panic_unwinds) {
            (self.end)(self.cell)
        }
    }
}

/// A driver a durable cell can recover over.
pub trait HoldsRing {
    /// The driver's pin, to the loop that owns the driver; none where the
    /// driver was built without a hold (a memory-only node).
    fn pin(&self, seal: &LoopSeal) -> Option<&Pinned>;

    /// Gives the hold back at a clean stop, so the next boot's first try finds
    /// the directory free (ADR-0222 D4). A driver with a file write or sync
    /// still in its ring keeps the hold: the kernel gives it back once the
    /// last of them has ended, and the next boot waits for that. Asked only by
    /// the loop's release, which takes the loop: nothing submits after it. The
    /// answer says whether the memory of the loop's cell may be freed.
    fn release_hold(&mut self, seal: &LoopSeal) -> CellMemory;
}

/// The file system a directory is on, as far as ADR-0222 D6 reads it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FileSystem {
    /// ext2, ext3 or ext4.
    Ext,
    Xfs,
    Btrfs,
    Tmpfs,
    /// A directory's lock lives on the mount's own inode here.
    Overlay,
    /// The daemon holds the writes, not the ring.
    Fuse,
    /// A killed thread's synchronous direct write goes on.
    Nfs,
    /// A type the rule does not read, by its `f_type`.
    Other(u64),
    /// This platform has no `fstatfs` type to ask.
    NotAsked,
}

impl FileSystem {
    /// The file system of an `f_type` (linux/magic.h).
    #[must_use]
    pub const fn of_type(f_type: u64) -> FileSystem {
        match f_type {
            0xef53 => FileSystem::Ext,
            0x5846_5342 => FileSystem::Xfs,
            0x9123_683e => FileSystem::Btrfs,
            0x0102_1994 => FileSystem::Tmpfs,
            0x794c_7630 => FileSystem::Overlay,
            0x6573_5546 => FileSystem::Fuse,
            0x6969 => FileSystem::Nfs,
            other => FileSystem::Other(other),
        }
    }
}

/// The file system of the open `directory` itself, its superblock's: no path
/// and no mount table to read wrong (ADR-0222 D6).
///
/// # Errors
/// `fstatfs` failing.
#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_types, reason = "boot: the data directory's hold, before serving")]
pub fn file_system_of(directory: &File) -> io::Result<FileSystem> {
    // SAFETY: an all-zero `statfs` is a valid value of a plain C struct; the
    // descriptor is open for the call, borrowed from `directory`; the pointer
    // is to a live, writable `statfs` of this frame.
    let read = unsafe {
        let mut read: libc::statfs = std::mem::zeroed();
        if libc::fstatfs(directory.as_raw_fd(), &raw mut read) != 0 {
            return Err(io::Error::last_os_error());
        }
        read
    };
    // The kernel's magic numbers are 32-bit; the field's type is the target's.
    #[allow(clippy::unnecessary_cast, reason = "the width of `f_type` is the target's")]
    Ok(FileSystem::of_type(u64::from(read.f_type as u32)))
}

/// As Linux's, which alone has an `f_type` to ask.
///
/// # Errors
/// None here.
#[cfg(not(target_os = "linux"))]
#[allow(clippy::disallowed_types, reason = "boot: the data directory's hold, before serving")]
pub fn file_system_of(_directory: &File) -> io::Result<FileSystem> {
    Ok(FileSystem::NotAsked)
}

/// Opens a data directory for its lock: `O_DIRECTORY`, symbolic links
/// followed.
///
/// # Errors
/// The open's.
#[allow(clippy::disallowed_types, reason = "boot: the data directory's hold, before serving")]
pub fn open_directory(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(path)
}

/// Opens, or makes, the lock file `name` in the open `directory`, for reading
/// and writing: relative to it, so both locks are of one directory whatever
/// the path names by now (ADR-0222 D1).
///
/// # Errors
/// `openat` failing.
#[allow(clippy::disallowed_types, reason = "boot: the data directory's hold, before serving")]
pub fn open_lock_at(directory: &File, name: &std::ffi::CStr) -> io::Result<File> {
    use std::os::fd::{FromRawFd, OwnedFd};
    const FLAGS: libc::c_int = libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC;
    const MODE: libc::c_uint = 0o666;
    // SAFETY: the descriptor is open for the call, borrowed from `directory`;
    // `name` is NUL-terminated and lives past it; `O_CREAT` is given its mode
    // in the width the variadic call promotes to.
    let opened = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), FLAGS, MODE) };
    if opened < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` answered a descriptor no one else owns.
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(opened) }))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: a hold over no directory")]
mod tests {
    use super::*;

    /// Each file system by its `f_type`: a wrong constant is one refused or
    /// served against the rule.
    #[test]
    fn each_file_system_of_the_table_is_read_by_its_own_type() {
        let table = [
            (0xef53, FileSystem::Ext),
            (0x5846_5342, FileSystem::Xfs),
            (0x9123_683e, FileSystem::Btrfs),
            (0x0102_1994, FileSystem::Tmpfs),
            (0x794c_7630, FileSystem::Overlay),
            (0x6573_5546, FileSystem::Fuse),
            (0x6969, FileSystem::Nfs),
            (0x2fc1_2fc1, FileSystem::Other(0x2fc1_2fc1)),
            (0, FileSystem::Other(0)),
        ];
        for (f_type, read) in table {
            assert_eq!(FileSystem::of_type(f_type), read, "{f_type:#x}");
        }
    }

    /// Two file systems' roots have one inode number, so a directory mounted
    /// over is told by its device.
    #[test]
    fn a_directory_is_its_device_and_its_inode() {
        let path = std::env::temp_dir();
        let open = open_directory(&path).expect("open");
        let NamedDirectory { device, inode, .. } = NamedDirectory::of(&path, &open).expect("fstat");
        let named = |device, inode| {
            let path = path.clone();
            NamedDirectory { path, device, inode }.still_named().expect("stat")
        };
        assert_eq!(named(device, inode), PathNames::Same);
        assert_eq!(
            named(device ^ 1, inode),
            PathNames::Another,
            "the same inode of another device"
        );
        assert_eq!(
            named(device, inode ^ 1),
            PathNames::Another,
            "another inode of the same device"
        );
    }

    #[test]
    fn a_pin_with_no_directory_is_only_over_a_hold_with_none() {
        let pinned = Pinned::over_no_directory(OwnerHold::raw(None)).expect("no directory");
        assert_eq!(pinned.still_named().expect("no call"), PathNames::Same);
    }
}
