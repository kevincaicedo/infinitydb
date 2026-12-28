#![allow(
    clippy::disallowed_methods,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
//! A creation that fails past its `create_new` can leave a name, and the next
//! creation of that name answers `AlreadyExists`. The std file system takes
//! the name back; a rotor removes one its own refused creation left, no other,
//! and answers every error but a refusal for space to its caller.

use std::cell::Cell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use inf_log::fs::mem::{MemFile, MemFs};
use inf_log::fs::{OpenedDir, SegmentDir, SegmentFile, SegmentFs, StdSegmentFs};
use inf_log::{
    FrameBuilder, FrameLayout, FrameStamp, LogError, NsId, RecordView, SealedDisposal,
    SegmentConfig, SegmentId, SegmentIoMode, SegmentRotor, segment_file_name,
};

#[path = "common/rotor_geometry.rs"]
mod rotor_geometry;
use rotor_geometry::geometry;

const SEGMENT_BYTES: u32 = 16 << 10;

/// What a file system's next operations answer.
#[derive(Default)]
struct Faults {
    /// A creation makes its name and then answers this errno.
    create_then: Cell<Option<i32>>,
    /// A directory is refused with this errno.
    open_dir: Cell<Option<i32>>,
    /// A removal is refused with this errno.
    remove: Cell<Option<i32>>,
    /// A file's allocation is unread, this errno answered.
    allocation: Cell<Option<i32>>,
}

/// A file whose allocation may be unread.
struct LeavingFile {
    inner: MemFile,
    faults: Rc<Faults>,
}

impl SegmentFile for LeavingFile {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.inner.write_at(offset, data)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read_at(offset, buf)
    }

    fn file_size(&self) -> io::Result<u64> {
        self.inner.file_size()
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.inner.truncate(len)
    }

    fn sync_data(&mut self) -> io::Result<()> {
        self.inner.sync_data()
    }

    fn raw_fd(&self) -> Option<std::os::fd::RawFd> {
        self.inner.raw_fd()
    }

    fn fully_allocated(&self) -> io::Result<bool> {
        answer(&self.faults.allocation)?;
        self.inner.fully_allocated()
    }
}

/// [`MemFs`] with a failing step behind a creation, a directory's open, a
/// removal and a file's allocation.
#[derive(Clone)]
struct LeavingFs {
    inner: MemFs,
    faults: Rc<Faults>,
}

fn answer(errno: &Cell<Option<i32>>) -> io::Result<()> {
    errno.get().map_or(Ok(()), |errno| Err(io::Error::from_raw_os_error(errno)))
}

impl LeavingFs {
    fn file(&self, inner: MemFile) -> LeavingFile {
        LeavingFile { inner, faults: Rc::clone(&self.faults) }
    }
}

impl SegmentFs for LeavingFs {
    type File = LeavingFile;
    type DirStream = <MemFs as SegmentFs>::DirStream;

    fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
        self.inner.create_dir_all(dir)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.inner.sync_dir(dir)
    }

    fn open_listing(&self, dir: &Path) -> io::Result<OpenedDir<Self::DirStream>> {
        self.inner.open_listing(dir)
    }

    fn create_segment(&self, path: &Path, prealloc_bytes: u64) -> io::Result<LeavingFile> {
        if self.faults.create_then.get().is_some() {
            self.inner.create_meta(path)?;
            answer(&self.faults.create_then)?;
        }
        Ok(self.file(self.inner.create_segment(path, prealloc_bytes)?))
    }

    fn create_meta(&self, path: &Path) -> io::Result<LeavingFile> {
        Ok(self.file(self.inner.create_meta(path)?))
    }

    fn create_meta_direct(&self, path: &Path) -> io::Result<LeavingFile> {
        Ok(self.file(self.inner.create_meta_direct(path)?))
    }

    fn open_dir(&self, dir: &Path) -> io::Result<SegmentDir<LeavingFile>> {
        answer(&self.faults.open_dir)?;
        Ok(self.inner.open_dir(dir)?.map(|inner| self.file(inner)))
    }

    fn open_write(&self, path: &Path) -> io::Result<LeavingFile> {
        Ok(self.file(self.inner.open_write(path)?))
    }

    fn open_read(&self, path: &Path) -> io::Result<LeavingFile> {
        Ok(self.file(self.inner.open_read(path)?))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        answer(&self.faults.remove)?;
        self.inner.remove_file(path)
    }
}

/// A segment's path.
fn path_of(id: u32) -> PathBuf {
    PathBuf::from("shard-0/log").join(segment_file_name(SegmentId(id)))
}

/// A rotor over its first segment, its files opened in `io_mode`.
fn lab_in(io_mode: SegmentIoMode) -> (LeavingFs, SegmentRotor<LeavingFs>) {
    let fs = LeavingFs { inner: MemFs::new(), faults: Rc::default() };
    let log = PathBuf::from("shard-0/log");
    fs.create_dir_all(&log).expect("the log directory");
    let cfg = SegmentConfig {
        segment_bytes: SEGMENT_BYTES,
        io_mode,
        recycle_slots: 1,
        ..Default::default()
    };
    let rotor = SegmentRotor::create_fresh(fs.clone(), log, geometry(cfg)).expect("rotor");
    (fs, rotor)
}

/// A rotor over its first segment, and the next one's path.
fn lab() -> (LeavingFs, SegmentRotor<LeavingFs>, PathBuf) {
    let (fs, rotor) = lab_in(SegmentIoMode::Buffered);
    (fs, rotor, path_of(1))
}

/// Frames on the synchronous tier until the rotor is past segment `id`; the
/// first one it has no slot for.
fn past(rotor: &mut SegmentRotor<LeavingFs>, id: u32, layout: FrameLayout) -> Result<(), LogError> {
    while rotor.active_segment() <= SegmentId(id) {
        let mut frame = FrameBuilder::new();
        let value = [0x5A; 200];
        frame.append(&RecordView::StringPostImage { ns: NsId(1), key: b"key", value: &value });
        let slot = rotor.begin_frame(frame.frame_len(), 0)?;
        let stamp = FrameStamp { epoch: 1, seq: 1, covered_lsn: 0 };
        let bytes = frame.finalize(slot.first_record_lsn(), stamp, layout);
        rotor.commit_frame(slot, bytes)?;
    }
    Ok(())
}

/// A creation refused for space past its name leaves the name; the next one,
/// the space back, takes it. In both tiers' creations.
#[test]
fn a_rotor_removes_the_name_its_own_refused_creation_left() {
    for deferred in [false, true] {
        let (fs, mut rotor, next) = lab();
        let mut maintain = || match deferred {
            true => rotor.maintain_deferred(0).map(|(report, _)| report),
            false => rotor.maintain(0),
        };
        fs.faults.create_then.set(Some(libc::ENOSPC));
        assert!(maintain().expect("a refusal for space").prealloc_failed);
        assert_eq!(fs.open_read(&next).expect("VACUOUS left-name").file_size().expect("size"), 0);
        fs.faults.create_then.set(None);
        let made = maintain().expect("the name is its own");
        assert_eq!(made.preallocated, Some(SegmentId(1)), "deferred {deferred}");
        let size = fs.open_read(&next).expect("made").file_size().expect("size");
        assert_eq!(size, u64::from(SEGMENT_BYTES), "deferred {deferred}");
        assert!(!rotor.space_exhausted());
    }
}

/// A name no creation of this rotor's was refused over is someone else's: an
/// error, and the file stays.
#[test]
fn a_taken_name_nobody_refused_is_an_error() {
    let (fs, mut rotor, next) = lab();
    fs.create_meta(&next).expect("taken").write_at(0, b"theirs").expect("bytes");
    let refused = rotor.maintain_deferred(0).err().expect("taken");
    let taken = |source: &io::Error| source.kind() == io::ErrorKind::AlreadyExists;
    assert!(matches!(&refused, LogError::Io { source, .. } if taken(source)), "{refused:?}");
    assert_eq!(fs.open_read(&next).expect("kept").file_size().expect("size"), 6, "removed");
    assert!(!rotor.space_exhausted(), "a taken name is no refusal for space");
}

/// The same where a rotation meets it: the name stays, and is no more the
/// rotor's at the next MAINTAIN.
#[test]
fn a_taken_name_a_rotation_meets_is_an_error() {
    let (fs, mut rotor, next) = lab();
    fs.create_meta(&next).expect("taken").write_at(0, b"theirs").expect("bytes");
    let refused = past(&mut rotor, 0, FrameLayout::Packed).expect_err("taken");
    let taken = |source: &io::Error| source.kind() == io::ErrorKind::AlreadyExists;
    assert!(matches!(&refused, LogError::Io { source, .. } if taken(source)), "{refused:?}");
    assert!(!rotor.space_exhausted(), "a rotation's taken name closed the cell");
    assert!(rotor.maintain_deferred(0).is_err(), "still taken");
    assert_eq!(fs.open_read(&next).expect("kept").file_size().expect("size"), 6, "removed");
}

/// While space is refused, an error of any other class is answered: a
/// creation's, the left name's removal's.
#[test]
fn an_error_of_another_class_is_answered_while_space_is_refused() {
    for (create, remove) in [(Some(libc::EMFILE), None), (None, Some(libc::EACCES))] {
        let (fs, mut rotor, _) = lab();
        fs.faults.create_then.set(Some(libc::ENOSPC));
        assert!(rotor.maintain_deferred(0).expect("a refusal for space").0.prealloc_failed);
        if create.is_some() {
            fs.remove_file(&PathBuf::from("shard-0/log").join(segment_file_name(SegmentId(1))))
                .expect("no name left");
        }
        fs.faults.create_then.set(create);
        fs.faults.remove.set(remove);
        let refused = rotor.maintain_deferred(0).err().expect("another class");
        let want = create.or(remove);
        assert!(
            matches!(&refused, LogError::Io { source, .. } if source.raw_os_error() == want),
            "{refused:?}"
        );
        assert!(rotor.space_exhausted());
    }
}

/// A creation whose directory handle is refused takes its name back, so the
/// next one makes it.
#[test]
fn a_refused_directory_handle_takes_the_fresh_name_back() {
    let (fs, mut rotor, next) = lab();
    fs.faults.open_dir.set(Some(libc::EMFILE));
    let refused = rotor.maintain_deferred(0).err().expect("refused");
    assert!(matches!(&refused, LogError::Io { .. }), "{refused:?}");
    assert!(fs.open_read(&next).is_err(), "the refused handle's creation left its name");
    fs.faults.open_dir.set(None);
    let (made, barrier) = rotor.maintain_deferred(0).expect("made");
    assert_eq!(made.preallocated, Some(SegmentId(1)));
    assert!(barrier.is_some());
}

/// The left name's own removal refused for space is a refusal for space: a
/// copy-on-write or quota file system needs room to unlink. The name is the
/// rotor's still, so its removal is asked again and the next one is made.
#[test]
fn a_left_names_removal_refused_for_space_is_no_error() {
    for errno in [libc::ENOSPC, libc::EDQUOT] {
        let (fs, mut rotor, next) = lab();
        fs.faults.create_then.set(Some(libc::ENOSPC));
        assert!(rotor.maintain_deferred(0).expect("a refusal for space").0.prealloc_failed);
        fs.open_read(&next).expect("VACUOUS left-name");
        fs.faults.create_then.set(None);
        fs.faults.remove.set(Some(errno));
        let (report, _) = rotor.maintain_deferred(0).expect("a removal refused for space");
        assert!(report.prealloc_failed, "errno {errno}");
        assert!(rotor.space_exhausted(), "errno {errno}");
        fs.faults.remove.set(None);
        let (made, _) = rotor.maintain_deferred(0).expect("made");
        assert_eq!(made.preallocated, Some(SegmentId(1)), "errno {errno}");
        assert!(!rotor.space_exhausted(), "errno {errno}");
    }
}

/// A rotation's own creation of the refused segment ends the refusal: the
/// rotor may remove that name no more, as frames are written under it.
#[test]
fn a_refusal_ends_when_a_rotation_makes_its_segment() {
    let (fs, mut rotor, _) = lab();
    fs.faults.create_then.set(Some(libc::ENOSPC));
    assert!(rotor.maintain(0).expect("a refusal for space").prealloc_failed);
    assert!(rotor.space_exhausted(), "VACUOUS refused");
    fs.faults.create_then.set(None);
    past(&mut rotor, 0, FrameLayout::Packed).expect("the rotation makes it");
    assert_eq!(rotor.stats().inline_preallocs, 1, "VACUOUS inline");
    assert!(!rotor.space_exhausted(), "the live segment is named refused");
}

/// A rotation's creation refused for space is a refusal as MAINTAIN's is: the
/// cell closes, and the name it left is the rotor's own.
#[test]
fn a_rotations_refused_creation_closes_the_rotor_and_its_name_is_its_own() {
    let (fs, mut rotor, next) = lab();
    fs.faults.create_then.set(Some(libc::ENOSPC));
    let refused = past(&mut rotor, 0, FrameLayout::Packed).expect_err("refused");
    assert!(matches!(refused, LogError::NoSpace { segment: SegmentId(1) }), "{refused:?}");
    assert_eq!(fs.open_read(&next).expect("VACUOUS left-name").file_size().expect("size"), 0);
    assert!(rotor.space_exhausted(), "the rotation's refusal closes no admission");
    fs.faults.create_then.set(None);
    past(&mut rotor, 0, FrameLayout::Packed).expect("the name is its own");
    assert!(!rotor.space_exhausted());
}

/// A creation whose allocation cannot be read takes its name back, in MAINTAIN
/// and in a rotation, so the next one makes it.
#[test]
fn a_creation_whose_allocation_is_unread_takes_its_name_back() {
    for rotates in [false, true] {
        let (fs, mut rotor) = lab_in(SegmentIoMode::Direct);
        fs.faults.allocation.set(Some(libc::EIO));
        let refused = match rotates {
            true => past(&mut rotor, 0, FrameLayout::Aligned).err(),
            false => rotor.maintain_deferred(0).err(),
        };
        let refused = refused.expect("refused");
        assert!(matches!(&refused, LogError::Io { .. }), "{refused:?}");
        assert!(fs.open_read(&path_of(1)).is_err(), "rotates {rotates}: left its name");
        fs.faults.allocation.set(None);
        past(&mut rotor, 0, FrameLayout::Aligned).expect("the name is free");
    }
}

/// A recycled segment's rename stands where its directory handle is refused:
/// the pool has let the file go, and the caller stops. The fresh name, the
/// control, is taken back.
#[test]
fn a_refused_directory_handle_leaves_a_recycled_segments_name() {
    for recycled in [true, false] {
        let (fs, mut rotor) = lab_in(SegmentIoMode::Direct);
        assert_eq!(rotor.maintain(0).expect("made").preallocated, Some(SegmentId(1)));
        past(&mut rotor, 0, FrameLayout::Aligned).expect("rotated");
        if recycled {
            let pooled = rotor.forget_sealed(SegmentId(0));
            assert_eq!(pooled, SealedDisposal::Recycled, "VACUOUS pooled");
        }
        fs.faults.open_dir.set(Some(libc::EMFILE));
        let refused = rotor.maintain_deferred(0).err().expect("refused");
        assert!(matches!(&refused, LogError::Io { .. }), "{refused:?}");
        assert_eq!(fs.open_read(&path_of(2)).is_ok(), recycled, "recycled {recycled}");
        assert_eq!(fs.open_read(&path_of(0)).is_err(), recycled, "VACUOUS renamed");
    }
}

/// The kernel refuses `O_DIRECT` once it has made the name. Linux's message
/// queues are the file system here that refuses it: each direct creation there
/// takes its name back. A host without them fails: nothing else here reads that
/// the three creations open plain first.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_direct_open_takes_the_name_back() {
    use inf_log::{SegmentIoMode, TierIoMode};
    let path = PathBuf::from(format!("/dev/mqueue/inf-left-name-{}", std::process::id()));
    StdSegmentFs.create_meta(&path).expect("VACUOUS refused-open: no /dev/mqueue to create on");
    let refused = StdSegmentFs.open_segment_append(&path, SegmentIoMode::Direct);
    StdSegmentFs.remove_file(&path).expect("the probe");
    let refused = refused.expect_err("VACUOUS refused-open: message queues take O_DIRECT");
    assert_eq!(refused.raw_os_error(), Some(libc::EINVAL), "{refused}");
    type Create = fn(&StdSegmentFs, &Path) -> io::Result<<StdSegmentFs as SegmentFs>::File>;
    let creations: [(&str, Create); 3] = [
        ("segment", |fs, path| fs.create_segment_direct(path, 4096)),
        ("tier", |fs, path| fs.create_tier(path, TierIoMode::Direct)),
        ("checkpoint", |fs, path| fs.create_meta_direct(path)),
    ];
    for (name, create) in creations {
        let err = create(&StdSegmentFs, &path).expect_err("refused");
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL), "{name}: {err}");
        let left = StdSegmentFs.remove_file(&path);
        assert!(left.is_err(), "{name}: the refused open left its name");
    }
}

/// The std creations, a later step of each refused (`set_len` past `i64::MAX`):
/// no name is left, and the same name is then made.
#[test]
fn a_std_creation_that_fails_past_its_name_takes_it_back() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("segment-left-name");
    StdSegmentFs.create_dir_all(&dir).expect("dir");
    type Create = fn(&StdSegmentFs, &Path, u64) -> io::Result<<StdSegmentFs as SegmentFs>::File>;
    let creations: [(&str, Create); 3] = [
        ("synced", |fs, path, bytes| fs.create_segment(path, bytes)),
        ("unsynced", |fs, path, bytes| fs.create_segment_unsynced(path, bytes)),
        ("direct", |fs, path, bytes| fs.create_segment_direct(path, bytes)),
    ];
    for (name, create) in creations {
        let path = dir.join(name);
        StdSegmentFs.remove_file(&path).ok();
        // A file system without `O_DIRECT` refuses the open itself.
        let supported = match create(&StdSegmentFs, &path, 4096) {
            Ok(_) => true,
            Err(err) => {
                assert_eq!(name, "direct", "{err}");
                assert!(StdSegmentFs.open_read(&path).is_err(), "{name}: the refused open's name");
                false
            }
        };
        StdSegmentFs.remove_file(&path).ok();
        if !supported {
            continue;
        }
        create(&StdSegmentFs, &path, u64::MAX).expect_err("no file is that long");
        assert!(
            StdSegmentFs.open_read(&path).is_err(),
            "{name}: the failed creation left its name"
        );
        create(&StdSegmentFs, &path, 4096).expect("the name is free");
        StdSegmentFs.remove_file(&path).expect("the file");
    }
}
