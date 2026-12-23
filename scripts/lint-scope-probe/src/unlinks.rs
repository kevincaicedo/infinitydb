//! ADR-0243 D2: an unlink or a rename of the filesystem seam is a lint error
//! unless its site names the receipt it stands behind. Each entry of clippy.toml's unlink
//! family draws its lint, with its exact path, at one plant here. Compile only.
use std::path::Path;

use inf_log::TierFileMeta;
use inf_log::blob::ExtentId;
use inf_log::fs::{DueUnlink, SegmentFs, StdSegmentFs};

pub fn remove_file(p: &Path) {
    let _ = StdSegmentFs.remove_file(p); // PLANT clippy::disallowed_methods inf_log::fs::SegmentFs::remove_file
}

pub fn unlink_tier(p: &Path) {
    let _ = StdSegmentFs.unlink_tier(p); // PLANT clippy::disallowed_methods inf_log::fs::SegmentFs::unlink_tier
}

pub fn remove_listed(p: &Path) {
    let _ = inf_log::fs::remove_listed(&StdSegmentFs, p); // PLANT clippy::disallowed_methods inf_log::fs::remove_listed
}

pub fn unlink_tier_file(meta: &TierFileMeta) {
    let _ = inf_log::flush::unlink_tier_file(&StdSegmentFs, meta); // PLANT clippy::disallowed_methods inf_log::flush::unlink_tier_file
}

pub fn unlink_extent_file(p: &Path, id: ExtentId) {
    let _ = inf_log::blob::unlink_extent_file(&StdSegmentFs, p, id); // PLANT clippy::disallowed_methods inf_log::blob::unlink_extent_file
}

pub fn unlink_quarantined_file(p: &Path, id: ExtentId) {
    let _ = inf_log::blob::unlink_quarantined_file(&StdSegmentFs, p, id); // PLANT clippy::disallowed_methods inf_log::blob::unlink_quarantined_file
}

pub fn cut_segments(p: &Path) {
    let _ = inf_log::cut_segments(&StdSegmentFs, p, &[], inf_log::LogEnd::Tail); // PLANT clippy::disallowed_methods inf_log::scan::cut_segments
}

pub fn due_unlink(p: &Path) {
    let _ = DueUnlink::of(p.to_path_buf()); // PLANT clippy::disallowed_methods inf_log::fs::DueUnlink::of
}

pub fn rename(p: &Path) {
    let _ = StdSegmentFs.rename(p, p); // PLANT clippy::disallowed_methods inf_log::fs::SegmentFs::rename
}

pub fn quarantine_extent_file(p: &Path, id: ExtentId) {
    let _ = inf_log::blob::quarantine_extent_file(&StdSegmentFs, p, id); // PLANT clippy::disallowed_methods inf_log::blob::quarantine_extent_file
}

pub fn revive_extent_file(p: &Path, id: ExtentId) {
    let _ = inf_log::blob::revive_extent_file(&StdSegmentFs, p, id); // PLANT clippy::disallowed_methods inf_log::blob::revive_extent_file
}
