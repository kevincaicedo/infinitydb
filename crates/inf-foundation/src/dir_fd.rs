//! A directory's descriptor, which is no file's: `fsync(2)` promises a new or
//! renamed entry for a full sync of its directory alone, so the one operation
//! that takes this type is a full one. The driver's operations and the log's
//! filesystem seam both name it: one type, below both.

use std::os::fd::RawFd;

/// The descriptor a directory is open on.
///
/// It stands where a file's cannot, and the other way round:
///
/// ```compile_fail
/// use inf_foundation::DirFd;
/// let _: std::os::fd::RawFd = DirFd::new(3);
/// ```
///
/// Its number is a driver's to read, `clippy.toml` holding every other reader
/// off: a number that reaches a file's operation is synced for its data alone.
/// Made of a file's descriptor it loses none of the file's bytes, whose sync is
/// then a full one, but a kernel answers `Ok` and promises no name: the one that
/// `SegmentDir` hands out is of a directory the seam opened.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct DirFd(RawFd);

impl DirFd {
    /// Of the number a directory is open on.
    #[must_use]
    pub const fn new(fd: RawFd) -> DirFd {
        DirFd(fd)
    }

    /// The number, for the driver's own call.
    #[must_use]
    pub const fn raw(self) -> RawFd {
        self.0
    }
}
