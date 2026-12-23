//! The simulated disk's call log: the calls an oracle times and matches,
//! each logged by the call that performs it, so the code an oracle judges
//! neither writes an entry nor can skip one. A point that fires inside a
//! logged call (`ckpt_create_fail`) is that call's entry, its result
//! `Injected`; a point that fires before the disk is called leaves no
//! entry: a rename onto `MANIFEST` that `manifest_rename_fail` refuses
//! never reaches the disk.
//!
//! Six calls are logged: a checkpoint's staging create (`create_meta` or
//! `create_meta_direct` on a `ckpt-NNNNNN.ick.new` name), with its result
//! and whether the name exists after it; a rename onto a shard's
//! `MANIFEST`, the recovery unit's commit point; a handle's final close
//! (`SimFile::close_reporting`), where `tier_close_fail` fires; a retired
//! tier file's unlink (`unlink_tier`), where `tier_unlink_fail` fires; a
//! tier file's create (`create_tier`), where `tier_create_fail` and
//! `tier_create_post_fail` fire, with whether the name exists after it;
//! and a `remove_file` on a tier file's name. Each entry carries the
//! harness's last [`DiskMark`]: the phase that ran and its injected time,
//! so an oracle spaces two creates by the time the harness gave, never by
//! a clock the cell under test keeps.
//!
//! Beside those six the log holds what a step trace is written from, each
//! on a file of a [`DiskFile`] family: a tail segment's create; a write to
//! a tail segment, `ROOT` or `ROOT.new`, with its byte span; a data
//! barrier on a file of any family; a directory's barrier; a rename from
//! or onto a family's name, with the name it had; and a `remove_file` on a
//! family's name. A call the dead switch refuses, or one on a closed fd,
//! leaves no entry: it never reached a file.
//!
//! Not logged, though each changes the disk: a write to a file outside the
//! tail and the root, a truncate (a tier file's cut at its reseal), a
//! handle's plain drop, a directory's create, and a create under `ROOT`,
//! `ROOT.new`, `META.new` or a checkpoint's final name. An extent
//! (`blob-NNNNNN.iblob`) is of no family: its create and its `unlink_tier`
//! are logged under the tier's calls, its other calls are not.
//!
//! The log is read by cursor ([`CallCursor`]). A reader opens one, takes
//! the entries past it, and the harness releases the entries every open
//! cursor has passed once a step ([`SimDisk::release_calls`](super::SimDisk::release_calls)),
//! so the log holds unread entries only, however long the run. A call
//! made while it holds [`SIM_DISK_CALLS_UNREAD_MAX`] is counted, not kept.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use inf_foundation::CellId;
use inf_foundation::time::Nanos;

use super::DiskState;
use crate::limits::SIM_DISK_CALLS_UNREAD_MAX;

/// What the harness was running when the disk logged a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskPhase {
    /// One iteration of this cell's loop.
    Cell(CellId),
    /// The control thread's inbox: the catalog's swap and the unlinks cells
    /// handed it, which the simulator drains once a step.
    Control,
    /// The control thread's retirement worker, which the simulator runs
    /// once a step after the cells' iterations.
    Worker,
}

/// The harness's mark: the phase it runs and the injected time it gave
/// that phase. Every call logged after [`SimDisk::mark`](super::SimDisk::mark)
/// carries it, until the next mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskMark {
    pub phase: DiskPhase,
    pub at: Nanos,
}

/// A logged call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskCall {
    /// A checkpoint's staging file created. `left_file`: the name exists
    /// after the call, whatever its result.
    CheckpointCreate { left_file: bool },
    /// A rename onto a shard's `MANIFEST` (the path logged is the target).
    ManifestRename,
    /// A handle's final close: the path logged is the first name that
    /// reached its inode at the close, empty when none did.
    FinalClose,
    /// A retired tier file's unlink (`SegmentFs::unlink_tier`): the path
    /// logged is the one asked for, its result `NotFound` when no file had
    /// the name.
    UnlinkTier,
    /// A tier file's create (`SegmentFs::create_tier`). `left_file`: the
    /// name exists after the call, whatever its result.
    CreateTier { left_file: bool },
    /// A `remove_file` on a tier file's name (`tier-NNNNNN.itier`): the
    /// boot sweeps' removes, and any tier-file unlink not made through
    /// `unlink_tier`.
    RemoveTier,
    /// A tail segment's create (`create_segment` and its unsynced and
    /// direct forms, on a `seg-NNNNNN.ilog` name). `left_file`: the name
    /// exists after the call, whatever its result.
    SegmentCreate { left_file: bool },
    /// A write to a tail segment, `ROOT` or `ROOT.new`: the bytes
    /// `[offset_bytes, end_bytes)`. `through`: a write-through. `durable`:
    /// its bytes are durable at its completion with no barrier, true of a
    /// write-through that succeeded over sectors a barrier had committed and
    /// of no other write. The path logged is the first name that reaches
    /// the inode at the call, empty when none does.
    Write { file: DiskFile, offset_bytes: u64, end_bytes: u64, through: bool, durable: bool },
    /// A data barrier on a file of a family (`sync_data`, the driver's
    /// `fdatasync` on a file fd), logged at its end: every write made before
    /// it was sent is durable. `left_bytes` spans, from the first to past the
    /// last, the bytes it left volatile, written while it was at the device;
    /// `None` when it left none. The path logged is as a write's.
    Sync { file: DiskFile, left_bytes: Option<(u64, u64)> },
    /// A directory's barrier (`sync_dir`, a barrier on a directory fd),
    /// logged at its end: it covers the names changed before it was sent
    /// ([`SimDisk::name_durable`](super::SimDisk::name_durable)). The path
    /// logged is the directory.
    DirectorySync,
    /// A rename from or onto a family's name, other than one onto
    /// `MANIFEST`: the path logged is the target, and the entry's
    /// `source` the name the file had.
    Rename,
    /// A `remove_file` on a family's name other than a tier file's.
    Remove { file: DiskFile },
}

/// The file families whose writes, barriers, renames and removes the log
/// holds, each read off a file's name alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskFile {
    /// A tail segment, `seg-NNNNNN.ilog`.
    Segment,
    /// A shard's root, `ROOT`.
    Root,
    /// A root's staged replacement, `ROOT.new`.
    RootStaging,
    /// The catalog's envelope, `META`.
    Meta,
    /// The envelope's staged replacement, `META.new`.
    MetaStaging,
    /// A checkpoint image, `ckpt-NNNNNN.ick`.
    Checkpoint,
    /// A checkpoint's staging file, `ckpt-NNNNNN.ick.new`.
    CheckpointStaging,
    /// A tier file, `tier-NNNNNN.itier`.
    Tier,
}

/// A shard's root and its staged replacement. No code writes either yet:
/// the names are the simulated disk's until the root's codec owns them.
const ROOT_FILE: &str = "ROOT";
const ROOT_STAGING_FILE: &str = "ROOT.new";

impl DiskFile {
    /// The family `path`'s file name is of; `None` for every other name.
    #[must_use]
    pub fn of(path: &Path) -> Option<DiskFile> {
        let name = path.file_name()?.to_str()?;
        if crate::segment::parse_segment_file_name(name).is_some() {
            return Some(DiskFile::Segment);
        }
        if crate::ckpt::parse_ick_file_name(name).is_some() {
            return Some(DiskFile::Checkpoint);
        }
        if is_checkpoint_staging(path) {
            return Some(DiskFile::CheckpointStaging);
        }
        if is_tier_file(path) {
            return Some(DiskFile::Tier);
        }
        match name {
            ROOT_FILE => Some(DiskFile::Root),
            ROOT_STAGING_FILE => Some(DiskFile::RootStaging),
            crate::meta::META_FILE => Some(DiskFile::Meta),
            crate::meta::META_STAGING_FILE => Some(DiskFile::MetaStaging),
            _ => None,
        }
    }

    /// Whether the log holds each write to a file of the family: the
    /// tail's and the root's, whose bytes a trace places. An object's
    /// writes are not logged; its barrier is.
    #[must_use]
    pub(super) fn logs_writes(self) -> bool {
        match self {
            DiskFile::Segment | DiskFile::Root | DiskFile::RootStaging => true,
            DiskFile::Meta
            | DiskFile::MetaStaging
            | DiskFile::Checkpoint
            | DiskFile::CheckpointStaging
            | DiskFile::Tier => false,
        }
    }
}

/// How a logged call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallResult {
    Ok,
    /// A fault point fired inside the call; its name.
    Injected(&'static str),
    /// The call failed otherwise; the error's kind.
    Failed(io::ErrorKind),
}

impl CallResult {
    /// The result of a call that ran, no point having fired in it.
    #[must_use]
    pub(crate) fn of<T>(result: &io::Result<T>) -> CallResult {
        match result {
            Ok(_) => CallResult::Ok,
            Err(err) => CallResult::Failed(err.kind()),
        }
    }
}

/// One entry of the call log. `mark` is `None` for a call made before the
/// harness's first mark; `source` is a rename's old name, `None` for every
/// other call and for a rename onto `MANIFEST`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoggedCall {
    pub call: DiskCall,
    pub path: PathBuf,
    pub source: Option<PathBuf>,
    pub result: CallResult,
    pub mark: Option<DiskMark>,
}

/// The log: its current mark, the entries no release has dropped, each
/// open cursor's place and the calls it could not hold. A power cut keeps
/// it: it is the harness's record of what the disk was asked, not disk
/// state.
///
/// A place is an index over every call the log ever kept, so a release
/// moves no cursor. The cursors are as many as the harness's live readers:
/// each is closed by its handle's drop.
#[derive(Clone, Debug, Default)]
pub(super) struct CallLog {
    mark: Option<DiskMark>,
    /// The entries held; the first is call `released`.
    entries: Vec<LoggedCall>,
    /// Entries dropped by a release: the index of `entries[0]`.
    released: u64,
    /// Each open cursor's place, by the cursor's id.
    cursors: BTreeMap<u64, u64>,
    cursors_opened: u64,
    unlogged: u64,
    /// The dead switch refuses every call until the cut.
    dead: bool,
}

impl CallLog {
    pub(super) fn mark(&mut self, mark: DiskMark) {
        self.mark = Some(mark);
    }

    pub(super) fn dead(&mut self, dead: bool) {
        self.dead = dead;
    }

    /// Appends one call under the current mark, unless the dead switch
    /// refused it; while the log holds
    /// [`SIM_DISK_CALLS_UNREAD_MAX`] entries the call is counted, not kept.
    pub(super) fn record(&mut self, call: DiskCall, path: &Path, result: CallResult) {
        self.record_from(call, path, None, result);
    }

    /// [`Self::record`] for a rename: `source` is the name the file had.
    pub(super) fn record_from(
        &mut self,
        call: DiskCall,
        path: &Path,
        source: Option<&Path>,
        result: CallResult,
    ) {
        if self.dead {
            return;
        }
        if self.entries.len() >= SIM_DISK_CALLS_UNREAD_MAX {
            self.unlogged += 1;
            return;
        }
        let (path, source, mark) = (path.to_path_buf(), source.map(Path::to_path_buf), self.mark);
        self.entries.push(LoggedCall { call, path, source, result, mark });
    }

    /// The place past the last entry kept.
    fn end(&self) -> u64 {
        self.released + self.entries.len() as u64
    }

    /// Opens a cursor at the oldest entry held (`oldest`) or past the last
    /// one; its id.
    fn open(&mut self, oldest: bool) -> u64 {
        let id = self.cursors_opened;
        self.cursors_opened += 1;
        self.cursors.insert(id, if oldest { self.released } else { self.end() });
        id
    }

    fn close(&mut self, id: u64) {
        self.cursors.remove(&id);
    }

    /// The entries from cursor `id`'s place on, in call order. A release
    /// never passes an open cursor, so its place is at or past `released`.
    fn from(&self, id: u64) -> &[LoggedCall] {
        let place = self.cursors.get(&id).copied().unwrap_or_else(|| self.end());
        let first = usize::try_from(place.saturating_sub(self.released)).unwrap_or(usize::MAX);
        self.entries.get(first..).unwrap_or_default()
    }

    /// Moves cursor `id` past the last entry kept.
    fn pass(&mut self, id: u64) {
        let end = self.end();
        if let Some(place) = self.cursors.get_mut(&id) {
            *place = end;
        }
    }

    /// Drops the entries every open cursor has passed: all of them when no
    /// cursor is open.
    pub(super) fn release(&mut self) {
        let keep_from = self.cursors.values().copied().min().unwrap_or_else(|| self.end());
        let passed = usize::try_from(keep_from.saturating_sub(self.released)).unwrap_or(usize::MAX);
        let passed = passed.min(self.entries.len());
        self.entries.drain(..passed);
        self.released += passed as u64;
    }

    pub(super) fn held(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn unlogged(&self) -> u64 {
        self.unlogged
    }
}

/// A reader's place in the simulated disk's call log
/// ([`SimDisk::call_cursor`](super::SimDisk::call_cursor)). The log keeps
/// every entry at or past an open cursor, so a reader that stops taking
/// fills it: a call made while it holds [`SIM_DISK_CALLS_UNREAD_MAX`]
/// entries is counted, not kept. Dropping the cursor closes it.
#[derive(Debug)]
pub struct CallCursor {
    state: Rc<RefCell<DiskState>>,
    id: u64,
}

impl CallCursor {
    pub(super) fn open(state: &Rc<RefCell<DiskState>>, oldest: bool) -> CallCursor {
        let id = state.borrow_mut().calls.open(oldest);
        CallCursor { state: Rc::clone(state), id }
    }

    /// The entries logged past this cursor, in call order; the cursor
    /// moves past them, so a reader takes each entry once.
    #[must_use]
    pub fn take(&mut self) -> Vec<LoggedCall> {
        let mut state = self.state.borrow_mut();
        let entries = state.calls.from(self.id).to_vec();
        state.calls.pass(self.id);
        entries
    }

    /// The entries logged past this cursor, which stays where it is: a
    /// window's reader, which reads its whole window again at each look.
    #[must_use]
    pub fn peek(&self) -> Vec<LoggedCall> {
        self.state.borrow().calls.from(self.id).to_vec()
    }

    /// Moves the cursor past the last entry logged, reading none.
    pub fn skip(&mut self) {
        self.state.borrow_mut().calls.pass(self.id);
    }
}

impl Drop for CallCursor {
    fn drop(&mut self) {
        self.state.borrow_mut().calls.close(self.id);
    }
}

/// A checkpoint's staging name, `ckpt-NNNNNN.ick.new`.
pub(super) fn is_checkpoint_staging(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(crate::ckpt::parse_ick_staging_file_name)
        .is_some()
}

/// A tier file's name, `tier-NNNNNN.itier`.
pub(super) fn is_tier_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("tier-") && name.ends_with(".itier"))
}

/// A shard's committed `MANIFEST` name.
pub(super) fn is_manifest(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == crate::manifest::MANIFEST_FILE)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: the calls whose log is asked")]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::fs::sim::SimDisk;
    use crate::fs::{SegmentFile, SegmentFs};

    fn entry(
        call: DiskCall,
        path: &Path,
        result: CallResult,
        mark: Option<DiskMark>,
    ) -> LoggedCall {
        LoggedCall { call, path: path.to_path_buf(), source: None, result, mark }
    }

    fn whole(disk: &SimDisk) -> Vec<LoggedCall> {
        disk.call_cursor_oldest().peek()
    }

    /// Each checkpoint staging create and each rename onto `MANIFEST` is
    /// logged by the call itself, under the mark set before it, with its
    /// result and, for a create, whether the name exists after it; a
    /// staging file's rename onto its image's name is logged with the name
    /// it had, and no create or rename of another name is. A power cut
    /// keeps the log, and a cursor opened at an entry reads from it.
    #[test]
    fn the_disk_logs_staging_creates_and_manifest_renames_under_the_mark() {
        let disk = SimDisk::new();
        let (shard, ckpt) = (Path::new("shard-0"), Path::new("shard-0/ckpt"));
        disk.create_dir_all(ckpt).expect("dirs");
        let (first, second, third) = (
            ckpt.join("ckpt-000001.ick.new"),
            ckpt.join("ckpt-000002.ick.new"),
            ckpt.join("ckpt-000003.ick.new"),
        );
        let (staged, manifest) = (shard.join("MANIFEST.new"), shard.join("MANIFEST"));
        let _unmarked = disk.create_meta(&first).expect("first create");
        let mark = DiskMark { phase: DiskPhase::Cell(CellId(1)), at: Nanos(5_000) };
        disk.mark(mark.phase, mark.at);
        let _direct = disk.create_meta_direct(&second).expect("direct create");
        let _probe = disk.create_meta_direct(&ckpt.join(".direct-probe")).expect("probe");
        let _manifest = disk.create_meta(&staged).expect("staged MANIFEST");
        assert!(disk.create_meta(&first).is_err(), "the name exists");
        disk.refuse_direct_meta();
        assert!(disk.create_meta_direct(&third).is_err(), "O_DIRECT refused");
        let resumed = disk.call_cursor();
        let image = ckpt.join("ckpt-000002.ick");
        disk.rename(&second, &image).expect("publish");
        disk.rename(&staged, &manifest).expect("commit");
        assert!(disk.rename(&staged, &manifest).is_err(), "nothing left to rename");
        disk.power_cut(7);
        let made = DiskCall::CheckpointCreate { left_file: true };
        let none = DiskCall::CheckpointCreate { left_file: false };
        let failed = CallResult::Failed;
        let expected = vec![
            entry(made, &first, CallResult::Ok, None),
            entry(made, &second, CallResult::Ok, Some(mark)),
            entry(made, &first, failed(io::ErrorKind::AlreadyExists), Some(mark)),
            entry(none, &third, failed(io::ErrorKind::Unsupported), Some(mark)),
            LoggedCall {
                source: Some(second.clone()),
                ..entry(DiskCall::Rename, &image, CallResult::Ok, Some(mark))
            },
            entry(DiskCall::ManifestRename, &manifest, CallResult::Ok, Some(mark)),
            entry(DiskCall::ManifestRename, &manifest, failed(io::ErrorKind::NotFound), Some(mark)),
        ];
        assert_eq!(whole(&disk), expected, "a cut keeps the log");
        assert_eq!(resumed.peek(), expected[4..], "a reader resumes at its cursor");
        assert!(disk.call_cursor().peek().is_empty(), "past the end: none");
        assert_eq!(disk.calls_unlogged(), 0);
    }

    /// `ckpt_create_fail` refuses a checkpoint's staging create on both
    /// create calls before the file exists: the error names the point, no
    /// file is left, and the log records each refusal under the mark, then
    /// the create that follows once the point is disarmed. A create of
    /// another name never meets it.
    #[test]
    fn a_refused_staging_create_leaves_no_file_and_is_logged() {
        use inf_foundation::fault::{self, FaultSpec};
        let disk = SimDisk::new();
        let ckpt = Path::new("shard-0/ckpt");
        disk.create_dir_all(ckpt).expect("dirs");
        let (staging, other) =
            (ckpt.join("ckpt-000004.ick.new"), Path::new("shard-0/MANIFEST.new"));
        let mark = DiskMark { phase: DiskPhase::Cell(CellId(0)), at: Nanos(9) };
        disk.mark(mark.phase, mark.at);
        fault::arm(crate::fault::CKPT_CREATE_FAIL, FaultSpec::Always);
        let refused = [disk.create_meta(&staging).err(), disk.create_meta_direct(&staging).err()];
        let other_created = disk.create_meta(other).map(drop);
        let fired = fault::fired(crate::fault::CKPT_CREATE_FAIL);
        fault::disarm_all();
        for err in refused {
            let err = err.expect("the staging create is refused");
            assert!(err.to_string().contains("ckpt_create_fail"), "typed and named: {err}");
        }
        assert_eq!(fired, 2, "engagement: both staging creates met the point");
        assert!(other_created.is_ok(), "another name never meets the point");
        assert!(disk.open_read(&staging).is_err(), "a refused create leaves no file");
        let _created = disk.create_meta_direct(&staging).expect("disarmed, the create runs");
        let point = CallResult::Injected(crate::fault::CKPT_CREATE_FAIL);
        let none = DiskCall::CheckpointCreate { left_file: false };
        let made = DiskCall::CheckpointCreate { left_file: true };
        let expected = vec![
            entry(none, &staging, point, Some(mark)),
            entry(none, &staging, point, Some(mark)),
            entry(made, &staging, CallResult::Ok, Some(mark)),
        ];
        assert_eq!(whole(&disk), expected, "each attempt is a logged create");
    }

    /// A handle's final close: its fd leaves the open table on every
    /// outcome, `tier_close_fail` reports `EIO` after that release, and the
    /// disk logs each close with the inode's first name and its result.
    #[test]
    fn a_final_close_releases_its_fd_then_reports_and_is_logged() {
        use inf_foundation::fault::{self, FaultSpec};
        let disk = SimDisk::new();
        let cold = Path::new("shard-0/cold");
        disk.create_dir_all(cold).expect("dirs");
        let (first, second) = (cold.join("tier-000000.itier"), cold.join("tier-000001.itier"));
        let tier = |path: &Path| path.extension().is_some_and(|ext| ext == "itier");
        let made = disk.create_tier(&first, crate::fs::TierIoMode::Buffered).expect("first");
        let failing = disk.create_tier(&second, crate::fs::TierIoMode::Buffered).expect("second");
        assert_eq!(disk.open_files_named(tier), 2);
        let from = disk.call_cursor();
        let mark = DiskMark { phase: DiskPhase::Cell(CellId(2)), at: Nanos(11) };
        disk.mark(mark.phase, mark.at);
        made.close_reporting().expect("a close no point refuses");
        assert_eq!(disk.open_files_named(tier), 1, "its fd left the open table");
        fault::arm(crate::fault::TIER_CLOSE_FAIL, FaultSpec::Nth(1));
        let refused = failing.close_reporting();
        let fired = fault::fired(crate::fault::TIER_CLOSE_FAIL);
        fault::disarm_all();
        assert_eq!(fired, 1, "engagement: the close met the point");
        let err = refused.expect_err("the armed close reports");
        assert_eq!(err.raw_os_error(), Some(libc::EIO), "EIO, as Linux reports a close");
        assert_eq!(disk.open_files_named(tier), 0, "released before the error is reported");
        let point = CallResult::Injected(crate::fault::TIER_CLOSE_FAIL);
        let expected = vec![
            entry(DiskCall::FinalClose, &first, CallResult::Ok, Some(mark)),
            entry(DiskCall::FinalClose, &second, point, Some(mark)),
        ];
        assert_eq!(from.peek(), expected, "each final close is logged once");
    }

    /// A retired tier file's unlink is logged by the disk on every attempt:
    /// `tier_unlink_fail` fires inside the call, before the name is touched,
    /// so the file stays and the entry names the point; the next attempt
    /// removes it, and one after that answers `NotFound`.
    #[test]
    fn each_tier_unlink_attempt_is_logged_with_its_result() {
        use inf_foundation::fault::{self, FaultSpec};
        let disk = SimDisk::new();
        let cold = Path::new("shard-0/cold");
        disk.create_dir_all(cold).expect("dirs");
        let path = cold.join("tier-000000.itier");
        drop(disk.create_tier(&path, crate::fs::TierIoMode::Buffered).expect("create"));
        let from = disk.call_cursor();
        let mark = DiskMark { phase: DiskPhase::Worker, at: Nanos(21) };
        disk.mark(mark.phase, mark.at);
        fault::arm(crate::fault::TIER_UNLINK_FAIL, FaultSpec::Nth(1));
        let refused = disk.unlink_tier(&path);
        let fired = fault::fired(crate::fault::TIER_UNLINK_FAIL);
        fault::disarm_all();
        assert_eq!(fired, 1, "engagement: the unlink met the point");
        let err = refused.expect_err("the armed unlink refuses");
        assert!(err.to_string().contains("tier_unlink_fail"), "typed and named: {err}");
        assert!(disk.open_read(&path).is_ok(), "a refused unlink leaves the file");
        disk.unlink_tier(&path).expect("disarmed, the unlink removes it");
        let absent = disk.unlink_tier(&path).expect_err("nothing left to unlink");
        assert_eq!(absent.kind(), io::ErrorKind::NotFound);
        let point = CallResult::Injected(crate::fault::TIER_UNLINK_FAIL);
        let expected = vec![
            entry(DiskCall::UnlinkTier, &path, point, Some(mark)),
            entry(DiskCall::UnlinkTier, &path, CallResult::Ok, Some(mark)),
            entry(
                DiskCall::UnlinkTier,
                &path,
                CallResult::Failed(io::ErrorKind::NotFound),
                Some(mark),
            ),
        ];
        assert_eq!(from.peek(), expected, "each attempt is logged once");
    }

    /// A tier file's create is logged by the disk on every attempt, both
    /// create points firing inside the call: `tier_create_fail` before the
    /// file exists (no file left), `tier_create_post_fail` after it is made
    /// and named (the file left, its handle closed); a create of the name
    /// it left answers `EEXIST`; and a `remove_file` of a tier file's name
    /// is logged beside the tier unlinks.
    #[test]
    fn each_tier_create_attempt_is_logged_with_its_result_and_file() {
        use inf_foundation::fault::{self, FaultSpec};
        let disk = SimDisk::new();
        let cold = Path::new("shard-0/cold");
        disk.create_dir_all(cold).expect("dirs");
        let path = cold.join("tier-000003.itier");
        let mark = DiskMark { phase: DiskPhase::Cell(CellId(0)), at: Nanos(5) };
        disk.mark(mark.phase, mark.at);
        let mode = crate::fs::TierIoMode::Buffered;
        fault::arm(crate::fault::TIER_CREATE_FAIL, FaultSpec::Nth(1));
        let before = disk.create_tier(&path, mode).map(drop);
        fault::disarm_all();
        fault::arm(crate::fault::TIER_CREATE_POST_FAIL, FaultSpec::Nth(1));
        let after = disk.create_tier(&path, mode).map(drop);
        fault::disarm_all();
        let again = disk.create_tier(&path, mode).map(drop);
        disk.remove_file(&path).expect("the left file removed");
        assert!(before.expect_err("refused").to_string().contains("tier_create_fail"));
        assert!(after.expect_err("refused").to_string().contains("tier_create_post_fail"));
        assert_eq!(again.expect_err("the name is taken").kind(), io::ErrorKind::AlreadyExists);
        let expected = vec![
            entry(
                DiskCall::CreateTier { left_file: false },
                &path,
                CallResult::Injected(crate::fault::TIER_CREATE_FAIL),
                Some(mark),
            ),
            entry(
                DiskCall::CreateTier { left_file: true },
                &path,
                CallResult::Injected(crate::fault::TIER_CREATE_POST_FAIL),
                Some(mark),
            ),
            entry(
                DiskCall::CreateTier { left_file: true },
                &path,
                CallResult::Failed(io::ErrorKind::AlreadyExists),
                Some(mark),
            ),
            entry(DiskCall::RemoveTier, &path, CallResult::Ok, Some(mark)),
        ];
        assert_eq!(whole(&disk), expected, "each create attempt is logged once");
    }

    /// A tail segment's file, from its create to its remove: each call is
    /// logged by the disk under the mark, on both write tiers, a write
    /// with its byte span and whether it was a write-through; a recycle's
    /// rename carries the name the file had, and a write through the fd
    /// opened by the old name is logged under the new one.
    #[test]
    fn the_disk_logs_a_segments_create_writes_barriers_rename_and_remove() {
        use inf_foundation::FileOffset;
        let disk = SimDisk::new();
        let log = Path::new("shard-0/log");
        disk.create_dir_all(log).expect("dirs");
        let (first, second) = (log.join("seg-000001.ilog"), log.join("seg-000002.ilog"));
        let mark = DiskMark { phase: DiskPhase::Cell(CellId(0)), at: Nanos(9) };
        disk.mark(mark.phase, mark.at);
        let mut file = disk.create_segment(&first, 64).expect("create");
        assert!(disk.create_segment_unsynced(&first, 64).is_err(), "the name exists");
        file.write_at(0, b"abcd").expect("blocking write");
        let fd = file.raw_fd().expect("a file handle has an fd");
        let at = |bytes| FileOffset::new(bytes).expect("an offset in range");
        disk.driver_write_at(fd, at(4), b"ef").expect("driver write");
        disk.driver_write_through(fd, at(6), b"gh").expect("write-through");
        file.sync_data().expect("blocking barrier");
        disk.driver_fdatasync(fd).expect("driver barrier");
        disk.sync_dir(log).expect("directory barrier");
        assert!(disk.sync_dir(Path::new("shard-0/none")).is_err(), "no such directory");
        disk.rename(&first, &second).expect("recycle");
        file.write_at(8, b"i").expect("a write after the rename");
        drop(file);
        disk.remove_file(&second).expect("remove");
        let segment = DiskFile::Segment;
        let write = |offset_bytes, end_bytes, through| DiskCall::Write {
            file: segment,
            offset_bytes,
            end_bytes,
            through,
            durable: false,
        };
        let ok = |call, path: &Path| entry(call, path, CallResult::Ok, Some(mark));
        let expected = vec![
            ok(DiskCall::SegmentCreate { left_file: true }, &first),
            entry(
                DiskCall::SegmentCreate { left_file: true },
                &first,
                CallResult::Failed(io::ErrorKind::AlreadyExists),
                Some(mark),
            ),
            ok(write(0, 4, false), &first),
            ok(write(4, 6, false), &first),
            ok(write(6, 8, true), &first),
            ok(DiskCall::Sync { file: segment, left_bytes: None }, &first),
            ok(DiskCall::Sync { file: segment, left_bytes: None }, &first),
            ok(DiskCall::DirectorySync, log),
            entry(
                DiskCall::DirectorySync,
                Path::new("shard-0/none"),
                CallResult::Failed(io::ErrorKind::NotFound),
                Some(mark),
            ),
            LoggedCall { source: Some(first.clone()), ..ok(DiskCall::Rename, &second) },
            ok(write(8, 9, false), &second),
            ok(DiskCall::Remove { file: segment }, &second),
        ];
        assert_eq!(whole(&disk), expected, "each call on the segment is logged once");
    }

    /// The families beside the tail: a root's and a staged root's writes
    /// and barriers are logged, and the swap with the name it had; an
    /// object's barrier is logged and its writes are not; the catalog's
    /// swap is a rename; a file of no family logs nothing but its
    /// directory's barrier. A barrier through a directory handle is the
    /// directory's.
    #[test]
    fn the_disk_logs_each_family_by_its_name() {
        let disk = SimDisk::new();
        let shard = Path::new("shard-0");
        disk.create_dir_all(&shard.join("ckpt")).expect("dirs");
        let (root, staged) = (shard.join("ROOT"), shard.join("ROOT.new"));
        let (meta, meta_staged) = (shard.join("META"), shard.join("META.new"));
        let image = shard.join("ckpt/ckpt-000001.ick");
        let other = shard.join("LOCK");
        let mut root_file = disk.create_meta(&root).expect("root");
        root_file.write_at(0, b"frame").expect("root write");
        root_file.sync_data().expect("root barrier");
        let mut staged_file = disk.create_meta(&staged).expect("staged root");
        staged_file.write_at(0, b"snap").expect("snapshot write");
        staged_file.sync_data().expect("snapshot barrier");
        disk.rename(&staged, &root).expect("the root's swap");
        let mut meta_file = disk.create_meta(&meta_staged).expect("staged catalog");
        meta_file.write_at(0, b"names").expect("catalog write");
        meta_file.sync_data().expect("catalog barrier");
        disk.rename(&meta_staged, &meta).expect("the catalog's swap");
        let mut image_file = disk.create_meta(&image).expect("image");
        image_file.write_at(0, b"entries").expect("image write");
        image_file.sync_data().expect("image barrier");
        let mut other_file = disk.create_meta(&other).expect("a file of no family");
        other_file.write_at(0, b"x").expect("write");
        other_file.sync_data().expect("barrier");
        disk.open_dir(shard).expect("directory handle").sync_data().expect("its barrier");
        disk.remove_file(&image).expect("remove");
        disk.remove_file(&other).expect("remove");
        let ok = |call, path: &Path| entry(call, path, CallResult::Ok, None);
        let write = |file, end_bytes| DiskCall::Write {
            file,
            offset_bytes: 0,
            end_bytes,
            through: false,
            durable: false,
        };
        let expected = vec![
            ok(write(DiskFile::Root, 5), &root),
            ok(DiskCall::Sync { file: DiskFile::Root, left_bytes: None }, &root),
            ok(write(DiskFile::RootStaging, 4), &staged),
            ok(DiskCall::Sync { file: DiskFile::RootStaging, left_bytes: None }, &staged),
            LoggedCall { source: Some(staged.clone()), ..ok(DiskCall::Rename, &root) },
            ok(DiskCall::Sync { file: DiskFile::MetaStaging, left_bytes: None }, &meta_staged),
            LoggedCall { source: Some(meta_staged.clone()), ..ok(DiskCall::Rename, &meta) },
            ok(DiskCall::Sync { file: DiskFile::Checkpoint, left_bytes: None }, &image),
            ok(DiskCall::DirectorySync, shard),
            ok(DiskCall::Remove { file: DiskFile::Checkpoint }, &image),
        ];
        assert_eq!(whole(&disk), expected, "each family's calls, and no other file's");
    }

    /// A call the dead switch refuses reaches no file and leaves no entry.
    #[test]
    fn a_call_the_dead_switch_refuses_is_not_logged() {
        let disk = SimDisk::new();
        let log = Path::new("shard-0/log");
        disk.create_dir_all(log).expect("dirs");
        let mut file = disk.create_segment(&log.join("seg-000001.ilog"), 8).expect("create");
        let from = disk.call_cursor();
        disk.cut_after_ops(0);
        assert!(file.write_at(0, b"ab").is_err(), "the disk is dead");
        assert!(file.sync_data().is_err(), "the disk is dead");
        assert!(disk.sync_dir(log).is_err(), "the disk is dead");
        let (made, next) = (log.join("seg-000001.ilog"), log.join("seg-000002.ilog"));
        assert!(disk.create_segment(&next, 8).is_err(), "the disk is dead");
        assert!(disk.rename(&made, &next).is_err(), "the disk is dead");
        assert!(disk.remove_file(&made).is_err(), "the disk is dead");
        assert!(disk.create_meta(&log.join("ckpt-000001.ick.new")).is_err(), "dead");
        assert!(from.peek().is_empty(), "a refused call leaves no entry: {:?}", from.peek());
    }

    /// A write-through's entry says whether its bytes are durable: over
    /// sectors no barrier committed they are not, and a cut can take them.
    #[test]
    fn a_write_through_into_a_hole_is_not_logged_durable() {
        let disk = SimDisk::new();
        let log = Path::new("shard-0/log");
        disk.create_dir_all(log).expect("dirs");
        let mut file = disk.create_segment(&log.join("seg-000001.ilog"), 1024).expect("create");
        let fd = file.raw_fd().expect("a file handle has an fd");
        let at = inf_foundation::FileOffset::new(0).expect("an offset in range");
        let mut calls = disk.call_cursor();
        let mut durable = || match calls.take().last().map(|entry| entry.call) {
            Some(DiskCall::Write { through: true, durable, .. }) => durable,
            other => panic!("no write-through logged: {other:?}"),
        };
        disk.driver_write_through(fd, at, &[7; 512]).expect("into a hole");
        assert!(!durable(), "no barrier committed the sector");
        file.sync_data().expect("barrier");
        disk.driver_write_through(fd, at, &[8; 512]).expect("over the committed sector");
        assert!(durable(), "the sector's mapping is committed");
        disk.driver_write_through(fd, at, &[9; 1024]).expect("one sector past it");
        assert!(!durable(), "half of it is a hole");
    }

    /// A barrier an armed fault fails is logged with its error, and what it
    /// would have covered is not durable.
    #[test]
    fn a_failed_barrier_is_logged_with_its_result() {
        let disk = SimDisk::new();
        let log = Path::new("shard-0/log");
        disk.create_dir_all(log).expect("dirs");
        let path = log.join("seg-000001.ilog");
        let mut file = disk.create_segment(&path, 8).expect("create");
        let from = disk.call_cursor();
        disk.inject(&path, crate::fs::sim::DeviceFault::SyncEio, 1).expect("armed");
        assert!(file.sync_data().is_err(), "the armed barrier fails");
        file.sync_data().expect("the next runs");
        let sync = DiskCall::Sync { file: DiskFile::Segment, left_bytes: None };
        let failed = CallResult::Failed(crate::fs::sim::eio().kind());
        let expected =
            vec![entry(sync, &path, failed, None), entry(sync, &path, CallResult::Ok, None)];
        assert_eq!(from.peek(), expected);
        assert_eq!(disk.faults_fired(), 1);
    }

    /// A reader takes each entry once; a release drops what every open
    /// cursor has passed and no more, and moves no cursor; a cursor's drop
    /// lets the release pass its place.
    #[test]
    fn a_release_drops_only_what_every_cursor_has_passed() {
        let disk = SimDisk::new();
        let dir = Path::new("shard-0");
        disk.create_dir_all(dir).expect("dirs");
        let sync = || disk.sync_dir(dir).expect("barrier");
        let mut reader = disk.call_cursor();
        let window = disk.call_cursor();
        sync();
        sync();
        assert_eq!(reader.take().len(), 2, "the reader takes both");
        assert!(reader.take().is_empty(), "and each once");
        disk.release_calls();
        assert_eq!(disk.calls_held(), 2, "the window's cursor has passed neither");
        sync();
        assert_eq!(window.peek().len(), 3, "a window reads its whole span at each look");
        assert_eq!(reader.peek().len(), 1, "a release moves no cursor");
        drop(window);
        disk.release_calls();
        assert_eq!(disk.calls_held(), 1, "the reader has not taken the third");
        reader.skip();
        assert!(reader.peek().is_empty(), "a skip reads none");
        disk.release_calls();
        assert_eq!(disk.calls_held(), 0);
        sync();
        assert_eq!(disk.call_cursor_oldest().peek().len(), 1, "the oldest held, after a release");
        drop(reader);
        disk.release_calls();
        assert_eq!(disk.calls_held(), 0, "no cursor open: a release drops all");
        assert_eq!(disk.calls_unlogged(), 0);
    }

    /// The cap is on the entries held. One below it and at it every call
    /// is kept; the call made while the log holds the cap is counted, not
    /// kept: the log a reader sees is whole or says it is not. A reader
    /// that takes its entries, with a release a step, never reaches it.
    #[test]
    fn a_call_past_the_unread_cap_is_counted_not_kept() {
        let mut log = CallLog::default();
        let path = Path::new("shard-0/MANIFEST");
        let record = |log: &mut CallLog| {
            log.record(DiskCall::ManifestRename, path, CallResult::Ok);
        };
        for _ in 0..SIM_DISK_CALLS_UNREAD_MAX - 1 {
            record(&mut log);
        }
        assert_eq!((log.held(), log.unlogged()), (SIM_DISK_CALLS_UNREAD_MAX - 1, 0));
        record(&mut log);
        assert_eq!((log.held(), log.unlogged()), (SIM_DISK_CALLS_UNREAD_MAX, 0), "at the cap");
        record(&mut log);
        assert_eq!((log.held(), log.unlogged()), (SIM_DISK_CALLS_UNREAD_MAX, 1), "one past it");
        log.release();
        assert_eq!(log.held(), 0, "no cursor open: the release drops all");
        for _ in 0..=SIM_DISK_CALLS_UNREAD_MAX {
            record(&mut log);
            log.release();
        }
        assert_eq!(log.unlogged(), 1, "a log released each step holds no entry");
    }

    /// A cursor that never moves holds every entry past it, whatever the
    /// releases: the log fills at the cap and counts the call past it.
    #[test]
    fn a_reader_that_never_takes_fills_the_log_at_its_cursor() {
        let mut log = CallLog::default();
        let path = Path::new("shard-0/MANIFEST");
        let stuck = log.open(false);
        for _ in 0..=SIM_DISK_CALLS_UNREAD_MAX {
            log.record(DiskCall::ManifestRename, path, CallResult::Ok);
            log.release();
        }
        assert_eq!(log.from(stuck).len(), SIM_DISK_CALLS_UNREAD_MAX, "held at the stuck cursor");
        assert_eq!(log.unlogged(), 1, "the one call past the cap");
        log.close(stuck);
        log.release();
        assert_eq!(log.held(), 0, "its close frees the log");
    }
}
