//! The disk's side of a tier file's three driver operations (ADR-0255 D7,
//! ADR-0242 D7): an open, an exclusive create, a directory's full sync, and
//! the close of a descriptor the driver answered with. The driver calls each
//! at the moment the operation takes effect; the disk holds what the kernel
//! would: a table of descriptors no handle owns, and which names a sync
//! covered.
//!
//! **What a create promises.** A descriptor and a name, neither durable. The
//! bytes wait for a barrier on the descriptor, the name for a directory sync
//! issued after the create's end.
//!
//! **What a failed directory sync takes** (ADR-0255 D8). Every name of the
//! directory not yet durable, one made after the sync was sent included: the
//! kernel reports the error once and its buffers read clean, so a later sync
//! answers `Ok` and has written none of them. They stay in the OS view and a
//! cut loses them, whichever call made them and whichever syncs again. A
//! directory made in it is such a name, lost with all it holds. The disk is
//! harsher here than ext4 with a journal, XFS and btrfs: a commit that fails
//! ends each of them, and no later change is taken until it is mounted again.

use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use inf_foundation::{DirFd, TierIoMode};

use super::calls::{CallResult, DiskCall, DiskFile};
use super::{
    DIR_FD_BASE, DiskState, FILE_FD_BASE, FdOwner, MetaOp, OpenFile, SimDisk, SyncMark, eio,
    fd_number, file_fd_index,
};
use crate::fs::SegmentFs;
use crate::tier::{TierBarrier, TierOp};

impl DiskState {
    /// The directory open on `dir`: `EBADF` for a closed descriptor, `EINVAL`
    /// for a file's.
    pub(super) fn directory(&self, dir: DirFd) -> io::Result<&PathBuf> {
        #[allow(clippy::disallowed_methods, reason = "driver: the simulated disk's own table")]
        let number = i64::from(dir.raw());
        self.dir_fds.get(&number).ok_or_else(|| {
            let errno = if number >= DIR_FD_BASE { libc::EBADF } else { libc::EINVAL };
            io::Error::from_raw_os_error(errno)
        })
    }

    /// The path `name` has in the directory open on `dir`: `EBADF` where that
    /// descriptor is no open directory, `EINVAL` for a name of more than one
    /// component, which no caller has.
    fn at_directory(&self, dir: DirFd, name: &[u8]) -> io::Result<PathBuf> {
        let directory =
            self.directory(dir).map_err(|_| io::Error::from_raw_os_error(libc::EBADF))?;
        if name.is_empty() || name.contains(&b'/') {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        Ok(directory.join(std::ffi::OsStr::from_bytes(name)))
    }

    /// `err` as the number the kernel would answer an open or a create with:
    /// its own where it has one, and for an injected refusal the one
    /// [`SimDisk::answer_opens_with`] set.
    fn open_error(&self, err: &io::Error) -> io::Error {
        let errno = match err.raw_os_error() {
            Some(errno) => errno,
            None if err.kind() == io::ErrorKind::AlreadyExists => libc::EEXIST,
            None if err.kind() == io::ErrorKind::NotFound => libc::ENOENT,
            None if self.dead_check().is_err() => libc::EIO,
            None => self.open_errno.unwrap_or(libc::EIO),
        };
        io::Error::from_raw_os_error(errno)
    }

    /// A new descriptor of `ino`, which no handle owns.
    fn driver_descriptor(&mut self, open: OpenFile) -> RawFd {
        let index = self.open_fd(open);
        fd_number(FILE_FD_BASE + index as i64)
    }
}

impl SimDisk {
    /// Driver tier: a `TierOpen`'s end. `name`, a file of the directory open
    /// on `dir`, is opened in `mode` to be read, and the descriptor is the
    /// consumer's to close by an operation. `tier_open_fail` fires here.
    ///
    /// # Errors
    /// `ENOENT` for no such file, `EBADF` for a closed `dir`, the injected
    /// refusal's number ([`Self::answer_opens_with`]), `EIO` on a dead disk.
    pub fn driver_open_tier(&self, dir: DirFd, name: &[u8], mode: TierIoMode) -> io::Result<RawFd> {
        let mut state = self.state.borrow_mut();
        let opened = state.dead_check().and_then(|()| {
            let path = state.at_directory(dir, name)?;
            if inf_foundation::fault::fire(crate::fault::TIER_OPEN_FAIL) {
                return Err(crate::fault::injected(crate::fault::TIER_OPEN_FAIL));
            }
            let ino = state.ino_of(&path)?;
            Ok((ino, DiskFile::of(&path)))
        });
        match opened {
            Ok((ino, logged)) => Ok(state.driver_descriptor(OpenFile {
                ino,
                direct: mode == TierIoMode::Direct,
                logged,
                created: false,
                owner: FdOwner::Opened,
            })),
            Err(err) => Err(state.open_error(&err)),
        }
    }

    /// Driver tier: a `TierCreate`'s end. The file is
    /// [`create_tier`](SegmentFs::create_tier)'s, its two fault points and its
    /// call-log entry included; the descriptor is the consumer's to close by
    /// an operation.
    ///
    /// # Errors
    /// `EEXIST` for a name that stands, `EBADF` for a closed `dir`, an
    /// injected refusal's number ([`Self::answer_opens_with`]), `EIO` on a
    /// dead disk. An error does not say that no name was left.
    pub fn driver_create_tier(
        &self,
        dir: DirFd,
        name: &[u8],
        mode: TierIoMode,
    ) -> io::Result<RawFd> {
        let path = self.state.borrow().at_directory(dir, name)?;
        let created = self.create_tier(&path, mode);
        // Dropped before `created`, whose own drop closes the handle's
        // descriptor: the driver's is another of the file and keeps it.
        let mut state = self.state.borrow_mut();
        match &created {
            Ok(_) => {
                let open = OpenFile {
                    ino: state.ino_of(&path)?,
                    direct: mode == TierIoMode::Direct,
                    logged: DiskFile::of(&path),
                    created: true,
                    owner: FdOwner::Created,
                };
                Ok(state.driver_descriptor(open))
            }
            Err(err) => Err(state.open_error(err)),
        }
    }

    /// Driver tier: one op of a staged flush round, sent and ended now.
    ///
    /// # Errors
    /// As its own call's.
    pub fn driver_round_op(&self, op: TierOp<'_>) -> io::Result<()> {
        match op {
            TierOp::Write { fd, offset, bytes } => self.driver_write_at(fd, offset, bytes),
            TierOp::Barrier(TierBarrier::File(fd)) => self.driver_fdatasync(fd),
            TierOp::Barrier(TierBarrier::Dir(dir)) => self.driver_sync_directory(dir),
        }
    }

    /// Driver tier: a `DirSync` sent and ended now.
    ///
    /// # Errors
    /// As [`Self::driver_sync_directory_sent`].
    pub fn driver_sync_directory(&self, fd: DirFd) -> io::Result<()> {
        self.driver_sync_directory_sent(fd, self.sync_mark())
    }

    /// Driver tier: the end of a `DirSync` sent at `mark` on the directory
    /// open on `fd`. What was named there before the mark is durable, and
    /// nothing named after it. `tier_dir_sync_fail` fires here and takes every
    /// name not yet durable (the module's text).
    ///
    /// # Errors
    /// `EBADF` for a closed descriptor, `EINVAL` for a file's, `EIO` for the
    /// injected failure and on a dead disk.
    pub fn driver_sync_directory_sent(&self, fd: DirFd, mark: SyncMark) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        state.tick_op().map_err(|_| eio())?;
        let dir = state.directory(fd)?.clone();
        if inf_foundation::fault::fire(crate::fault::TIER_DIR_SYNC_FAIL) {
            // No cut can make a dropped create any more: the file goes where
            // nothing else holds it.
            for dropped in state.pending_meta.remove(&dir).unwrap_or_default() {
                if let MetaOp::Create { ino, .. } = dropped.op {
                    state.release_if_orphan(ino);
                }
            }
            state.forget_dirs_of(&dir);
            let injected = CallResult::Injected(crate::fault::TIER_DIR_SYNC_FAIL);
            state.calls.record(DiskCall::DirectorySync, &dir, injected);
            return Err(eio());
        }
        state.sync_directory(&dir, mark);
        Ok(())
    }

    /// Holds every `DirSync` on a directory whose path `named` accepts until
    /// the hold is lifted with `None`, the driver submitting it only then. It
    /// was sent at the entry that pushed it, so it covers no name made while it
    /// was held. Armed apart from the files' holds
    /// ([`hold_barriers`](Self::hold_barriers)), which keep no directory's
    /// sync. One whose directory closes while it is held names nothing: the
    /// driver submits it at once and it answers `EBADF`.
    pub fn hold_directory_syncs(&self, named: Option<fn(&Path) -> bool>) {
        self.state.borrow_mut().hold_directories = named;
    }

    /// Whether a sync of the directory open on `dir` is held now.
    #[must_use]
    pub fn directory_sync_held(&self, dir: DirFd) -> bool {
        let state = self.state.borrow();
        let Some(named) = state.hold_directories else { return false };
        state.directory(dir).is_ok_and(|path| named(path))
    }

    /// Holds every `TierCreate` of a path `named` accepts until the hold is
    /// lifted with `None`: no name and no descriptor until the driver submits
    /// it. One whose directory closes while it is held answers `EBADF`, as a
    /// held sync of it does.
    pub fn hold_creates(&self, named: Option<fn(&Path) -> bool>) {
        self.state.borrow_mut().hold_creates = named;
    }

    /// Whether a create of `name` in the directory open on `dir` is held now.
    #[must_use]
    pub fn create_held(&self, dir: DirFd, name: &[u8]) -> bool {
        let state = self.state.borrow();
        let Some(named) = state.hold_creates else { return false };
        state.at_directory(dir, name).is_ok_and(|path| named(&path))
    }

    /// Driver tier: a `Close` of a descriptor the driver answered with. The
    /// file goes where no name and no other descriptor holds it.
    ///
    /// # Errors
    /// `EBADF`, counted in [`Self::closed_fd_ops`], for a descriptor closed
    /// before and for one a handle owns, whose own close would be the second.
    pub fn driver_close(&self, fd: RawFd) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        let index = file_fd_index(fd)?;
        let open = state.open_files.get(&index).filter(|open| open.owner != FdOwner::Handle);
        let ours = open.map(|open| open.ino);
        let Some(ino) = ours else {
            state.closed_fd_ops += 1;
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        };
        state.open_files.remove(&index);
        state.release_if_orphan(ino);
        Ok(())
    }

    /// Whether `fd` is of this disk's file descriptors, open or closed.
    #[must_use]
    pub fn is_file_fd(&self, fd: RawFd) -> bool {
        file_fd_index(fd).is_ok()
    }

    /// Descriptors the driver answered with and no `Close` has ended: a
    /// run's rest reads zero where none is lost.
    #[must_use]
    pub fn driver_descriptors(&self) -> usize {
        let state = self.state.borrow();
        state.open_files.values().filter(|open| open.owner != FdOwner::Handle).count()
    }

    /// The number an injected refusal of a `TierOpen` or a `TierCreate`
    /// answers with from now on (`EMFILE`, `ENOSPC`, `ENOENT`); `EIO` until
    /// one is set.
    pub fn answer_opens_with(&self, errno: i32) {
        self.state.borrow_mut().open_errno = Some(errno);
    }
}
