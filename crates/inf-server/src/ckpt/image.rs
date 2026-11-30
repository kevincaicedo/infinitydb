//! An image on its way to a MANIFEST: each step takes the receipt the one
//! before it minted, so a step that forgets its barrier does not compile
//! (ADR-0221 D1, D4, D6). Receipts move; none is copied, and one constructor
//! makes each.

use inf_foundation::KeyHashId;
use inf_log::{Lsn, Manifest, SegmentId, TierNsManifest};

use crate::durable::ImageEnd;

/// A finished image whose `.ick` is renamed and whose name no barrier covers.
#[derive(Debug)]
pub(crate) struct PendingImage {
    id: u64,
    begin: Lsn,
    end: ImageEnd,
    /// The `.ick`'s bytes.
    bytes: u64,
}

/// One whose name its directory's barrier covered.
#[derive(Debug)]
pub(crate) struct NamedImage(PendingImage);

/// One the log is durable through the end of: what a MANIFEST may name.
#[derive(Debug)]
pub(crate) struct CoveredImage {
    id: u64,
    begin: Lsn,
}

impl PendingImage {
    /// The rename's receipt: the `.ick` is whole and durable, and named.
    pub(super) fn renamed(id: u64, begin: Lsn, end: ImageEnd, bytes: u64) -> PendingImage {
        PendingImage { id, begin, end, bytes }
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// The begin marker's position: an abandoned attempt's, for the next.
    pub(crate) fn begin(&self) -> Lsn {
        self.begin
    }

    /// Its directory's barrier landed.
    pub(super) fn named(self) -> NamedImage {
        NamedImage(self)
    }
}

impl NamedImage {
    pub(super) fn bytes(&self) -> u64 {
        self.0.bytes
    }

    /// The gate: the image back where the log is not yet durable through its
    /// end. What it captured past the durable log, a power cut takes.
    pub(super) fn cover(self, durable_seq: u64) -> Result<CoveredImage, NamedImage> {
        if !self.0.end.covered_by(durable_seq) {
            return Err(self);
        }
        let PendingImage { id, begin, end: _, bytes: _ } = self.0;
        Ok(CoveredImage { id, begin })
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

    /// The MANIFEST that names it, the only one a product path writes.
    pub(super) fn manifest(
        &self,
        active: SegmentId,
        tiers: Vec<TierNsManifest>,
        key_hash_id: KeyHashId,
    ) -> Manifest {
        Manifest {
            ckpt_id: self.id,
            begin_lsn: self.begin,
            segments: (self.floor().0..=active.0).map(SegmentId).collect(),
            tiers,
            key_hash_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Covered at its end and past it, and at nothing below.
    #[test]
    fn an_image_is_covered_from_its_end_on() {
        let begin = Lsn::new(SegmentId(3), 40);
        for end in [1, 2, 7, u64::MAX] {
            for seq in [0, 1, end.saturating_sub(1), end, end.saturating_add(1), u64::MAX] {
                let named = PendingImage::renamed(5, begin, ImageEnd::at(end), 4096).named();
                match named.cover(seq) {
                    Ok(image) => {
                        assert!(seq >= end, "covered through {end} at {seq}");
                        assert_eq!((image.id(), image.floor()), (5, SegmentId(3)));
                    }
                    Err(named) => {
                        assert!(seq < end, "not covered through {end} at {seq}");
                        assert!(named.cover(end).is_ok(), "the same image, once it is");
                    }
                }
            }
        }
    }
}
