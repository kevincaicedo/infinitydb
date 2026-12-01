//! An image on its way to a MANIFEST: each step takes the receipt the one
//! before it minted, so a step that forgets its barrier does not compile
//! (ADR-0221 D1, D4, D6). Receipts move; none is copied, and one constructor
//! makes each.

use inf_foundation::KeyHashId;
use inf_log::{Lsn, Manifest, SegmentId, TierNsManifest};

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

/// One the log is durable through the end of: what a MANIFEST may name.
#[derive(Debug)]
pub(crate) struct CoveredImage {
    id: u64,
    begin: Lsn,
    /// The durable watermark's segment where it was covered.
    through: SegmentId,
}

impl PendingImage {
    /// The rename's receipt.
    pub(super) fn renamed(ick: RenamedIck) -> PendingImage {
        PendingImage(ick)
    }

    pub(crate) fn id(&self) -> u64 {
        self.0.id
    }

    /// The begin marker's position: an abandoned attempt's, for the next.
    pub(crate) fn begin(&self) -> Lsn {
        self.0.begin
    }

    /// Its directory's barrier landed.
    pub(super) fn named(self) -> NamedImage {
        NamedImage(self)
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
        // The marker's seq is at or below the end, so its frame is durable.
        debug_assert!(begin.segment <= durable.segment(), "the watermark is past the begin");
        Ok(CoveredImage { id, begin, through: durable.segment() })
    }
}

impl CoveredImage {
    pub(super) fn id(&self) -> u64 {
        self.id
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

#[cfg(test)]
mod tests {
    use super::*;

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
                let named = PendingImage::renamed(ick).named();
                let named = named.cover(None).expect_err("no barrier completed");
                match named.cover(at(seq)) {
                    Ok(image) => {
                        assert!(seq >= end, "covered through {end} at {seq}");
                        let manifest = image.manifest(Vec::new(), KeyHashId::from_u64(7));
                        assert_eq!((manifest.ckpt_id, manifest.begin_lsn), (9, begin));
                        assert_eq!(manifest.segments, [3, 4, 5].map(SegmentId));
                        assert_eq!(manifest.floor(), image.floor());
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
