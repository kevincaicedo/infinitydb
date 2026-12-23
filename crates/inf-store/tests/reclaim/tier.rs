//! A tiered real-filesystem leg's custody of its tier files, one copy for
//! every leg: the sealed files' handles parked as the flush hands them out
//! and each dropped before its file is unlinked, and the residual the reclaim
//! oracle reads, the tier files the flush still owns.

use std::path::PathBuf;

use inf_log::TierFlush;
use inf_log::flush::unlink_tier_file;
use inf_log::fs::SegmentFs;
use inf_store::TieredTable;

/// The plane's custody of the sealed files' handles, its cold-read file
/// table: a retired file's handle is dropped before its unlink, so the
/// file's blocks return at the unlink, not when the pipeline drops.
pub struct Parked<F: SegmentFs> {
    handles: Vec<(u32, F::File)>,
}

impl<F: SegmentFs> Default for Parked<F> {
    fn default() -> Self {
        Self { handles: Vec::new() }
    }
}

impl<F: SegmentFs> Parked<F> {
    /// One publication's retirement, after its manifest: parks the handles
    /// `flush` hands out, then for each file the table commits to retire,
    /// detaches it, drops its handle and unlinks it. The unlinked paths.
    pub fn retire(
        &mut self,
        fs: &F,
        table: &mut TieredTable,
        flush: &mut TierFlush<F>,
    ) -> Vec<PathBuf> {
        self.handles.extend(flush.take_sealed_handles());
        let ids = table.commit_retirement();
        let mut unlinked = Vec::with_capacity(ids.len());
        for id in ids {
            let meta = flush.detach_sealed(id).expect("retired files are sealed");
            self.handles.retain(|(parked, _)| *parked != id);
            unlink_tier_file(fs, &meta).expect("unlink");
            unlinked.push(meta.path);
        }
        unlinked
    }
}

/// The tier files `flush` still owns, its sealed ones and its active one:
/// the residual a leg's reclaim oracle allows under its root.
#[cfg(unix)]
pub fn residual<F: SegmentFs>(flush: &TierFlush<F>) -> Vec<PathBuf> {
    let mut residual: Vec<PathBuf> = flush.sealed().iter().map(|meta| meta.path.clone()).collect();
    residual.extend(flush.active().map(|(_, _, _, _, path)| path.to_path_buf()));
    residual
}
