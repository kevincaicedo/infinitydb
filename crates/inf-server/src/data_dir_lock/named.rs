//! The data directory's own entry (ADR-0243 D2): no word of a boot stands in
//! a directory a power cut can take, so each component the boot makes is
//! synced in its parent before the next is made and before `LOCK` is.

use std::io;
use std::path::{Path, PathBuf};

use super::LOCK_FILE;

/// What making and naming a directory asks of the file system.
pub(super) trait Names {
    /// Whether `path` names something.
    fn there(&mut self, path: &Path) -> io::Result<bool>;
    /// Makes the directory `path`.
    fn make(&mut self, path: &Path) -> io::Result<()>;
    /// Whether this process may open the directory `path`, as its sync asks.
    fn openable(&mut self, path: &Path) -> io::Result<()>;
    /// Syncs the directory that holds `dir`'s entry, opened as its `..`: no
    /// spelling of the path, and no link in it, names another.
    fn sync_parent(&mut self, dir: &Path) -> io::Result<()>;
    /// Whether `dir` is another file system's root: no boot made it, and its
    /// entry is no directory's.
    fn mounted(&mut self, dir: &Path) -> io::Result<bool>;
}

/// Proof that no power cut takes the data directory's entry, nor any this
/// boot or one stopped before its `LOCK` made above it. `LOCK`'s open takes
/// it, so a `LOCK` found says that an earlier boot had one.
pub(super) struct DataDirNamed {
    /// The directory found whose parent this process may not open: its entry
    /// is its maker's to have synced.
    pub(super) of_its_maker: Option<PathBuf>,
}

impl DataDirNamed {
    /// Makes `data_dir` where it is absent, each missing component from the
    /// top, and syncs what a boot may have made.
    ///
    /// The deepest directory found may be one such: a boot stopped between a
    /// directory and its sync leaves that one alone in doubt, and no `LOCK`.
    ///
    /// # Errors
    /// Any call's; each refuses the boot, but for the parent of the found
    /// directory where this process may not open it. Nothing is made in a
    /// directory whose sync could not be asked, so each boot there refuses:
    /// one that made its own would leave the next a directory found.
    pub(super) fn of(names: &mut impl Names, data_dir: &Path) -> io::Result<DataDirNamed> {
        let mut missing: Vec<&Path> = Vec::new();
        let mut found = Path::new(".");
        // Bound: the path's components.
        for component in data_dir.ancestors().filter(|path| !path.as_os_str().is_empty()) {
            if names.there(component)? {
                found = component;
                break;
            }
            missing.push(component);
        }
        let mut of_its_maker = None;
        // Canary: a directory's own entry is synced by nothing.
        let trusted = cfg!(inf_canary_data_dir_unnamed)
            || missing.is_empty() && names.there(&data_dir.join(LOCK_FILE))?
            || names.mounted(found)?;
        if !trusted {
            match names.sync_parent(found) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    of_its_maker = Some(found.to_path_buf());
                }
                Err(err) => return Err(err),
            }
        }
        for component in missing.into_iter().rev() {
            let holder = component.parent().filter(|path| !path.as_os_str().is_empty());
            names.openable(holder.unwrap_or(Path::new(".")))?;
            match names.make(component) {
                Ok(()) => {}
                // `a/..` where `a` was missing too.
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
            if !cfg!(inf_canary_data_dir_unnamed) {
                names.sync_parent(component)?;
            }
        }
        Ok(DataDirNamed { of_its_maker })
    }
}

/// The host's file system.
pub(super) struct Host;

impl Names for Host {
    fn there(&mut self, path: &Path) -> io::Result<bool> {
        #[allow(clippy::disallowed_methods, reason = "boot: data-directory lock before serving")]
        let found = path.try_exists();
        found
    }

    fn make(&mut self, path: &Path) -> io::Result<()> {
        #[allow(clippy::disallowed_methods, reason = "boot: data-directory lock before serving")]
        let made = std::fs::create_dir(path);
        made
    }

    fn openable(&mut self, path: &Path) -> io::Result<()> {
        inf_runtime::open_directory(path).map(drop)
    }

    fn sync_parent(&mut self, dir: &Path) -> io::Result<()> {
        inf_runtime::open_directory(&dir.join(".."))?.sync_all()
    }

    fn mounted(&mut self, dir: &Path) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;
        #[allow(clippy::disallowed_methods, reason = "boot: data-directory lock before serving")]
        let (own, parent) = (dir.metadata()?, dir.join("..").metadata());
        // A parent that can not be read is `sync_parent`'s to answer for.
        Ok(parent.is_ok_and(|parent| parent.dev() != own.dev()))
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: real filesystem fixtures")]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    const DIR: &str = "/srv/a/b/c";

    /// A file system of directories alone, whose entries are durable from
    /// their parent's sync on, and whose calls end at the `stop`th.
    #[derive(Clone, Default)]
    struct Recorder {
        live: BTreeSet<PathBuf>,
        durable: BTreeSet<PathBuf>,
        lock: bool,
        calls: Vec<String>,
        stop: Option<usize>,
        /// A call of this boot failed: the boot ends there, asking nothing more.
        failed: bool,
        /// The directory this process may write in and not open.
        closed: Option<PathBuf>,
        broken: bool,
        mounted: Option<PathBuf>,
        /// The directory last asked for its sync's descriptor.
        opened: Option<PathBuf>,
    }

    impl Recorder {
        /// `found` and all above it are there and durable.
        fn holding(found: &str) -> Recorder {
            let live: BTreeSet<PathBuf> =
                Path::new(found).ancestors().map(Path::to_path_buf).collect();
            Recorder { durable: live.clone(), live, ..Recorder::default() }
        }

        fn call(&mut self, what: String) -> io::Result<()> {
            assert!(!self.failed, "{what} after a call that failed");
            if self.stop == Some(self.calls.len()) {
                self.failed = true;
                return Err(io::Error::other("stopped"));
            }
            self.calls.push(what);
            Ok(())
        }

        /// The boot up to its `LOCK`: no entry is in doubt as it is made.
        fn boot(&mut self) -> io::Result<DataDirNamed> {
            self.failed = false;
            let named = DataDirNamed::of(self, Path::new(DIR))?;
            self.call("lock".into())?;
            let in_doubt: Vec<_> = self.live.difference(&self.durable).collect();
            assert!(in_doubt.is_empty(), "LOCK over an entry a cut can take: {in_doubt:?}");
            assert!(self.live.contains(Path::new(DIR)), "LOCK in no directory");
            self.lock = true;
            Ok(named)
        }
    }

    impl Names for Recorder {
        fn there(&mut self, path: &Path) -> io::Result<bool> {
            Ok(self.live.contains(path) || self.lock && path == Path::new(DIR).join(LOCK_FILE))
        }

        fn make(&mut self, path: &Path) -> io::Result<()> {
            self.call(format!("make {}", path.display()))?;
            let holder = path.parent().expect("a parent");
            assert!(self.live.contains(holder), "made in no directory");
            let named = if holder == Path::new("") { Path::new(".") } else { holder };
            assert_eq!(self.opened.as_deref(), Some(named), "its holder was not asked for");
            assert!(self.live.insert(path.to_path_buf()), "made twice");
            Ok(())
        }

        fn openable(&mut self, path: &Path) -> io::Result<()> {
            assert!(self.live.contains(path), "{} is not there", path.display());
            self.opened = Some(path.to_path_buf());
            if self.closed.as_deref() == Some(path) {
                self.failed = true;
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        }

        fn sync_parent(&mut self, dir: &Path) -> io::Result<()> {
            if self.closed.as_deref() == Some(dir.parent().unwrap_or(dir)) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            self.call(format!("sync {}/..", dir.display()))?;
            if self.broken {
                self.failed = true;
                return Err(io::Error::other("the sync failed"));
            }
            let parent = dir.parent().unwrap_or(dir);
            let entries = self.live.iter().filter(|path| path.parent() == Some(parent)).cloned();
            self.durable.extend(entries);
            Ok(())
        }

        fn mounted(&mut self, dir: &Path) -> io::Result<bool> {
            Ok(self.mounted.as_deref() == Some(dir))
        }
    }

    #[test]
    fn each_component_is_synced_in_its_parent_before_the_next_and_before_lock() {
        let rows: [(&str, bool, &[&str]); 5] = [
            ("/srv/a/b/c", true, &["lock"]),
            ("/srv/a/b/c", false, &["sync /srv/a/b/c/..", "lock"]),
            (
                "/srv/a/b",
                false,
                &["sync /srv/a/b/..", "make /srv/a/b/c", "sync /srv/a/b/c/..", "lock"],
            ),
            (
                "/srv/a",
                false,
                &[
                    "sync /srv/a/..",
                    "make /srv/a/b",
                    "sync /srv/a/b/..",
                    "make /srv/a/b/c",
                    "sync /srv/a/b/c/..",
                    "lock",
                ],
            ),
            (
                "/srv",
                false,
                &[
                    "sync /srv/..",
                    "make /srv/a",
                    "sync /srv/a/..",
                    "make /srv/a/b",
                    "sync /srv/a/b/..",
                    "make /srv/a/b/c",
                    "sync /srv/a/b/c/..",
                    "lock",
                ],
            ),
        ];
        for (found, lock, want) in rows {
            let mut names = Recorder { lock, ..Recorder::holding(found) };
            assert!(names.boot().expect("a boot").of_its_maker.is_none(), "{found}");
            assert_eq!(names.calls, want, "found {found}, LOCK {lock}");
        }
    }

    /// A boot stopped between any two calls, and the next one stopped too:
    /// the third makes `LOCK` over no entry in doubt.
    #[test]
    fn a_stopped_boots_entry_is_synced_by_the_next() {
        let mut stops = 0;
        for found in ["/srv/a/b", "/srv/a", "/srv"] {
            for first in 0..8 {
                for second in 0..8 {
                    let mut names = Recorder { stop: Some(first), ..Recorder::holding(found) };
                    let one = names.boot();
                    (names.calls, names.stop) = (Vec::new(), Some(second));
                    let two = names.boot();
                    stops += u32::from(one.is_err()) + u32::from(two.is_err());
                    (names.calls, names.stop) = (Vec::new(), None);
                    names.boot().expect("the third boot");
                    assert!(names.lock);
                }
            }
        }
        assert!(stops > 100, "VACUOUS: {stops} stops");
    }

    /// A found directory whose parent is not this process's is its maker's; a
    /// directory the boot made has no such excuse, and no failed sync has.
    #[test]
    fn a_found_directorys_closed_parent_alone_is_excused() {
        let closed = |path: &str| Some(PathBuf::from(path));
        let mut names = Recorder { closed: closed("/srv/a/b"), ..Recorder::holding(DIR) };
        let named = names.boot().expect("its maker's");
        assert_eq!(named.of_its_maker, closed("/srv/a/b/c"));

        // Each boot alike: none makes the directory the next would find.
        for found in ["/srv/a/b", "/srv/a"] {
            let mut names = Recorder { closed: closed(found), ..Recorder::holding(found) };
            for boot in ["first", "second", "third"] {
                let refused = names.boot().err().unwrap_or_else(|| panic!("the {boot} went on"));
                assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
                assert_eq!(names.live, Recorder::holding(found).live, "the {boot} boot made one");
                assert!(!names.lock);
            }
        }

        for found in [DIR, "/srv/a"] {
            let mut names = Recorder { broken: true, ..Recorder::holding(found) };
            assert!(names.boot().is_err(), "a failed sync over {found}");
            assert!(!names.lock);
        }
    }

    /// A path of one name is made in the working directory, which has a name
    /// of its own: the empty one opens nothing.
    #[test]
    fn a_relative_path_is_made_in_the_working_directory() {
        for dir in ["one", "one/two"] {
            let mut names = Recorder::holding(".");
            DataDirNamed::of(&mut names, Path::new(dir)).expect("made");
            assert!(names.live.contains(Path::new(dir)), "{dir}");
        }
    }

    /// A mount's root has no entry in a directory, and its parent may have no
    /// sync at all: nothing is asked of it.
    #[test]
    fn a_mounted_directory_is_asked_nothing() {
        let mounted = Some(PathBuf::from(DIR));
        let mut names = Recorder { mounted, broken: true, ..Recorder::holding(DIR) };
        names.boot().expect("a boot in a mounted directory");
        assert_eq!(names.calls, ["lock"]);
    }

    /// The host tells a mount's root from a directory in it: `/dev` is one on
    /// Linux and on macOS, and a directory this test made is none.
    #[test]
    fn the_host_knows_a_mounts_root() {
        let plain = std::env::temp_dir().join(format!("inf-plain-{}", std::process::id()));
        DataDirNamed::of(&mut Host, &plain).expect("made");
        assert!(!Host.mounted(&plain).expect("read"));
        assert!(Host.mounted(Path::new("/dev")).expect("read"));
        assert!(!Host.mounted(Path::new("/")).expect("read"), "its own parent");
    }

    #[test]
    fn the_host_makes_every_spelling() {
        let root = std::env::temp_dir().join(format!("inf-named-{}", std::process::id()));
        for tail in ["one", "two/three/four", "five/../six", "seven/./eight/"] {
            let dir = root.join(tail);
            DataDirNamed::of(&mut Host, &dir).unwrap_or_else(|err| panic!("{tail}: {err}"));
            assert!(dir.is_dir(), "{tail}");
            DataDirNamed::of(&mut Host, &dir).unwrap_or_else(|err| panic!("{tail} again: {err}"));
        }
    }
}
