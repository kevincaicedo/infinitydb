//! An image on its way to a MANIFEST: each step takes the receipt the one
//! before it minted, so a step that forgets its barrier does not compile
//! (ADR-0221 D1, D4, D6). Receipts move; none is copied, and one constructor
//! makes each.

use inf_foundation::KeyHashId;
use inf_log::fs::{SegmentDir, SegmentFile};
use inf_log::root::{ObjectKind, ObjectName, RootAdd};
use inf_log::{Lsn, Manifest, SegmentId, TierNsManifest};
use inf_runtime::{Completion, CompletionResult, CompletionToken, IoOp, TokenClass};

use crate::durable::{DurableThrough, ImageEnd};

/// A whole and durable `.ick`, as its rename named it.
#[derive(Clone, Copy, Debug)]
pub(super) struct RenamedIck {
    pub(super) id: u64,
    pub(super) begin: Lsn,
    pub(super) end: ImageEnd,
    pub(super) bytes: u64,
    /// When, for the gauges its name's barrier moves.
    pub(super) unix_ms: u64,
}

/// A finished image whose `.ick` is renamed and whose name no barrier covers.
#[derive(Debug)]
pub(crate) struct PendingImage(RenamedIck);

/// One whose name its directory's barrier covered.
#[derive(Debug)]
pub(crate) struct NamedImage(PendingImage);

/// `Image` behind a barrier that was asked, with the handle the driver syncs,
/// a file or a [`SegmentDir`]: that barrier's completion alone opens it.
pub(crate) struct Queued<Image, Handle> {
    image: Image,
    #[allow(dead_code, reason = "ownership only: the fd lives as long as the driver op")]
    handle: Handle,
    token: CompletionToken,
}

/// `Image` behind a barrier that landed.
pub(crate) struct Synced<Image>(Image);

/// A `ManifestSync` barrier's reaped success: what opens its receipt.
pub(crate) struct Landed(CompletionToken);

impl Landed {
    pub(crate) fn of(c: &Completion) -> Option<Landed> {
        let CompletionResult::Synced = c.result else { return None };
        (c.token.class() == TokenClass::ManifestSync).then_some(Landed(c.token))
    }
}

impl<Image, File: SegmentFile> Queued<Image, SegmentDir<File>> {
    /// Asks the full sync of `dir`, for a name made in it: the one constructor
    /// over a directory. It ends in the class every step's barrier does
    /// (ADR-0261 D1).
    pub(super) fn ask_dir(
        image: Image,
        dir: SegmentDir<File>,
        token: CompletionToken,
        push: impl FnOnce(IoOp),
    ) -> Queued<Image, SegmentDir<File>> {
        push(IoOp::DirSync { fd: dir.dir_fd().expect("std tier has fds"), token });
        Queued { image, handle: dir, token }
    }
}

impl<Image, File: SegmentFile> Queued<Image, File> {
    /// Asks `file`'s data barrier: the one constructor over a file.
    pub(super) fn ask(
        image: Image,
        file: File,
        token: CompletionToken,
        push: impl FnOnce(IoOp),
    ) -> Queued<Image, File> {
        let fd = file.raw_fd().expect("std tier has fds");
        push(IoOp::Fdatasync { fd, token });
        Queued { image, handle: file, token }
    }
}

impl<Image, Handle> Queued<Image, Handle> {
    /// One barrier is in flight, so the completion is its own.
    pub(super) fn landed(self, landed: Landed) -> Synced<Image> {
        debug_assert_eq!(self.token, landed.0, "another barrier's completion");
        Synced(self.image)
    }

    /// The canaries': a failed barrier's image, as if it had landed.
    #[cfg(any(inf_canary_swap_dir_believed, inf_canary_swap_stage_believed))]
    pub(super) fn believed(self) -> Synced<Image> {
        Synced(self.image)
    }

    /// The canary's: a failed barrier's image, for the same barrier again.
    #[cfg(inf_canary_swap_retry_believed)]
    pub(super) fn unproven(self) -> Image {
        self.image
    }
}

// A barrier that failed proves nothing about what it was asked over, then or
// asked again, so it gives back no image that waits behind it: a retry's own
// barrier is asked over what was made anew (ADR-0221 D4).

impl<File> Queued<PendingImage, File> {
    /// The `.ick`'s name may be lost: what its attempt leaves.
    pub(super) fn failed(self) -> AbandonedImage {
        self.image.abandoned()
    }
}

impl<File> Queued<StagedImage, File> {
    /// `MANIFEST.new`'s bytes may be lost: the image as the gate covered it.
    pub(super) fn failed(self) -> CoveredImage {
        self.image.0
    }
}

impl<File> Queued<RenamedImage, File> {
    /// The MANIFEST's rename may be lost: the image as the gate covered it.
    pub(super) fn failed(self) -> CoveredImage {
        self.image.0
    }
}

/// One whose name its directory's barrier did not cover: no MANIFEST may name
/// it, and its marker is the next attempt's.
#[derive(Debug)]
pub(crate) struct AbandonedImage {
    id: u64,
    begin: Lsn,
}

impl AbandonedImage {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// The begin marker's position, for the next attempt.
    pub(crate) fn begin(&self) -> Lsn {
        self.begin
    }
}

/// One the log is durable through the end of: what a MANIFEST may name.
#[derive(Debug)]
pub(crate) struct CoveredImage {
    id: u64,
    begin: Lsn,
    /// The durable watermark's segment where it was covered.
    through: SegmentId,
}

/// One whose MANIFEST is written as `MANIFEST.new`.
pub(crate) struct StagedImage(CoveredImage);

/// One whose MANIFEST is renamed into place.
pub(crate) struct RenamedImage(CoveredImage);

impl PendingImage {
    /// The rename's receipt.
    pub(super) fn renamed(ick: RenamedIck) -> PendingImage {
        PendingImage(ick)
    }

    pub(crate) fn id(&self) -> u64 {
        self.0.id
    }

    /// What is left of it once nothing will name it.
    pub(super) fn abandoned(self) -> AbandonedImage {
        AbandonedImage { id: self.0.id, begin: self.0.begin }
    }
}

impl Synced<PendingImage> {
    /// Its directory's barrier landed.
    pub(super) fn named(self) -> NamedImage {
        NamedImage(self.0)
    }
}

impl NamedImage {
    pub(super) fn ick(&self) -> RenamedIck {
        self.0.0
    }

    /// The gate: the image back where the log is not yet durable through its
    /// end. What it captured past the durable log, a power cut takes.
    pub(super) fn cover(self, durable: Option<DurableThrough>) -> Result<CoveredImage, NamedImage> {
        let RenamedIck { id, begin, end, .. } = self.ick();
        let Some(durable) = durable.filter(|&durable| end.covered_by(durable)) else {
            return Err(self);
        };
        // Release assert: the marker's seq is at or below the end, so its
        // frame is durable. Were it not, the MANIFEST would list no segment
        // and the next boot refuse it. Per-checkpoint, free.
        assert!(begin.segment <= durable.segment(), "a covered image's list names a segment");
        Ok(CoveredImage { id, begin, through: durable.segment() })
    }
}

impl CoveredImage {
    pub(super) fn id(&self) -> u64 {
        self.id
    }

    /// The image as a root's `ckpt` adds it. The gate made this receipt, so
    /// the image's name is covered by its directory's barrier and the tail
    /// is durable through its end: what an add of an image states
    /// (ADR-0225 D5).
    pub(crate) fn root_add(&self) -> RootAdd {
        #[allow(
            clippy::disallowed_methods,
            reason = "receipt: the add of an image the gate covered (ADR-0225 D5)"
        )]
        let add = RootAdd::new(ObjectKind::Image, ObjectName::from_u64(self.id));
        add
    }

    /// The begin marker's position: the start a `ckpt` of the image states
    /// for a section that had none later.
    pub(crate) fn begin(&self) -> Lsn {
        self.begin
    }

    /// A covered image as a test of the root's commit states one.
    #[cfg(test)]
    pub(crate) fn covered_for_tests(id: u64, begin: Lsn) -> CoveredImage {
        CoveredImage { id, begin, through: begin.segment }
    }

    /// Its MANIFEST is written; nothing of it is durable.
    pub(super) fn staged(self) -> StagedImage {
        StagedImage(self)
    }

    /// The segment the log is kept from: the begin marker's.
    pub(super) fn floor(&self) -> SegmentId {
        self.begin.segment
    }

    /// The MANIFEST that names it, the only one a product path writes. Its
    /// list runs from the begin's segment through the durable watermark's,
    /// never one whose directory entry no barrier covered: a power cut takes
    /// that name and the boot refuses the list. A segment after it is the tail
    /// a boot accepts (ADR-0221 D5).
    pub(super) fn manifest(&self, tiers: Vec<TierNsManifest>, key_hash_id: KeyHashId) -> Manifest {
        // Canary: the list ends at the begin's segment.
        let through =
            if cfg!(inf_canary_manifest_lists_begin) { self.floor() } else { self.through };
        Manifest {
            ckpt_id: self.id,
            begin_lsn: self.begin,
            segments: (self.floor().0..=through.0).map(SegmentId).collect(),
            tiers,
            key_hash_id,
        }
    }
}

impl Synced<StagedImage> {
    /// Its durable MANIFEST is renamed.
    pub(super) fn renamed(self) -> RenamedImage {
        RenamedImage(self.0.0)
    }

    /// The rename failed.
    pub(super) fn covered(self) -> CoveredImage {
        self.0.0
    }
}

impl Synced<RenamedImage> {
    /// The unit's image, its MANIFEST durably named.
    pub(super) fn committed(&self) -> &CoveredImage {
        &self.0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A watermark in a segment before the begin's covers no image: the list
    /// would be empty.
    #[test]
    #[should_panic(expected = "a covered image's list names a segment")]
    fn a_watermark_behind_the_begin_is_no_cover() {
        let begin = Lsn::new(SegmentId(3), 40);
        let ick = RenamedIck { id: 9, begin, end: ImageEnd::at(1), bytes: 4096, unix_ms: 1 };
        let named = Synced(PendingImage::renamed(ick)).named();
        let _ = named.cover(Some(DurableThrough::at(1, SegmentId(2))));
    }

    /// Covered at its end and past it, and at nothing below, nor by a log no
    /// barrier of this life covered; its list runs to the watermark's segment.
    #[test]
    fn an_image_is_covered_from_its_end_on() {
        let begin = Lsn::new(SegmentId(3), 40);
        let at = |seq| Some(DurableThrough::at(seq, SegmentId(5)));
        for end in [1, 2, 7, u64::MAX] {
            for seq in [0, 1, end.saturating_sub(1), end, end.saturating_add(1), u64::MAX] {
                let end_seq = ImageEnd::at(end);
                let ick = RenamedIck { id: 9, begin, end: end_seq, bytes: 4096, unix_ms: 1 };
                let named = Synced(PendingImage::renamed(ick)).named();
                let named = named.cover(None).expect_err("no barrier completed");
                match named.cover(at(seq)) {
                    Ok(image) => {
                        assert!(seq >= end, "covered through {end} at {seq}");
                        let manifest = image.manifest(Vec::new(), KeyHashId::from_u64(7));
                        assert_eq!((manifest.ckpt_id, manifest.begin_lsn), (9, begin));
                        assert_eq!(manifest.segments, [3, 4, 5].map(SegmentId));
                        assert_eq!(manifest.begin_lsn.segment, image.floor());
                    }
                    Err(named) => {
                        assert!(seq < end, "not covered through {end} at {seq}");
                        assert!(named.cover(at(end)).is_ok(), "the same image, once it is");
                    }
                }
            }
        }
    }
}
