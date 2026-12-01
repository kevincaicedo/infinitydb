//! A creation that fails past its `create_new` can leave a name, and the next
//! creation of that name answers `AlreadyExists`. The std file system takes
//! the name back; a rotor removes one its own refused creation left, no other,
//! and answers every error but a refusal for space to its caller.

use std::cell::Cell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use inf_log::fs::mem::{MemFile, MemFs};
use inf_log::fs::{OpenedDir, SegmentFile, SegmentFs, StdSegmentFs};
use inf_log::{LogError, SegmentConfig, SegmentId, SegmentRotor, segment_file_name};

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
}

/// [`MemFs`] with a failing step behind a creation, a directory's open and a
/// removal.
#[derive(Clone)]
struct LeavingFs {
    inner: MemFs,
    faults: Rc<Faults>,
}

fn answer(errno: &Cell<Option<i32>>) -> io::Result<()> {
    errno.get().map_or(Ok(()), |errno| Err(io::Error::from_raw_os_error(errno)))
}

impl SegmentFs for LeavingFs {
    type File = MemFile;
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

    fn create_segment(&self, path: &Path, prealloc_bytes: u64) -> io::Result<MemFile> {
        if self.faults.create_then.get().is_some() {
            self.inner.create_meta(path)?;
            answer(&self.faults.create_then)?;
        }
        self.inner.create_segment(path, prealloc_bytes)
    }

    fn create_meta(&self, path: &Path) -> io::Result<MemFile> {
        self.inner.create_meta(path)
    }

    fn create_meta_direct(&self, path: &Path) -> io::Result<MemFile> {
        self.inner.create_meta_direct(path)
    }

    fn open_dir(&self, dir: &Path) -> io::Result<MemFile> {
        answer(&self.faults.open_dir)?;
        self.inner.open_dir(dir)
    }

    fn open_write(&self, path: &Path) -> io::Result<MemFile> {
        self.inner.open_write(path)
    }

    fn open_read(&self, path: &Path) -> io::Result<MemFile> {
        self.inner.open_read(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        answer(&self.faults.remove)?;
        self.inner.remove_file(path)
    }
}

/// A rotor over its first segment, and the next one's path.
fn lab() -> (LeavingFs, SegmentRotor<LeavingFs>, PathBuf) {
    let fs = LeavingFs { inner: MemFs::new(), faults: Rc::default() };
    let log = PathBuf::from("shard-0/log");
    fs.create_dir_all(&log).expect("the log directory");
    let cfg = SegmentConfig { segment_bytes: SEGMENT_BYTES, ..Default::default() };
    let rotor = SegmentRotor::create_fresh(fs.clone(), log.clone(), geometry(cfg)).expect("rotor");
    (fs, rotor, log.join(segment_file_name(SegmentId(1))))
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

/// The kernel refuses `O_DIRECT` once it has made the name. Linux's message
/// queues are the file system here that refuses it: each direct creation there
/// takes its name back.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_direct_open_takes_the_name_back() {
    use inf_log::{SegmentIoMode, TierIoMode};
    let path = PathBuf::from(format!("/dev/mqueue/inf-left-name-{}", std::process::id()));
    if let Err(err) = StdSegmentFs.create_meta(&path) {
        eprintln!("not run: no message-queue file system to create on: {err}");
        return;
    }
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
