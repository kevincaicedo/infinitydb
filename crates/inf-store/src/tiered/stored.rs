//! What a boot asks of a record already stored: the format's bounds and
//! half this life's ring, and no namespace setting (ADR-0062 D3). A write
//! asks the same and, besides, its namespace's settings.

use super::extent::{AdmittedExtent, inline_record_max_in};
use super::*;

/// The bounds of a stored record. Built from the address space alone, so a
/// namespace setting is out of its reach: one lowered after the record was
/// written governs later writes and leaves the record as it is (ADR-0062
/// D3). Half the ring is the one bound here that a setting still moves,
/// because each boot derives the ring from `MEM-BUDGET` and
/// `MAINTAIN-SLICE` (ADR-0102 D3).
#[derive(Copy, Clone, Debug)]
pub(super) struct StoredBounds {
    inline_record_max: usize,
}

/// A stored inline record a boot may place. Only
/// [`StoredBounds::inline`] makes one, and replay's arm takes nothing else,
/// so a record admitted as a new write does not reach it.
#[derive(Copy, Clone, Debug)]
pub(super) struct StoredInline<'a>(AdmittedInline<'a>);

impl<'a> StoredInline<'a> {
    pub(super) fn image(self) -> AdmittedInline<'a> {
        self.0
    }
}

/// [`StoredInline`] of an extent reference, made by
/// [`StoredBounds::extent`] alone.
#[derive(Copy, Clone, Debug)]
pub(super) struct StoredExtent<'a>(AdmittedExtent<'a>);

impl<'a> StoredExtent<'a> {
    pub(super) fn image(self) -> AdmittedExtent<'a> {
        self.0
    }
}

impl StoredBounds {
    pub(super) fn of(space: &AddressSpace) -> StoredBounds {
        StoredBounds { inline_record_max: inline_record_max_in(space) }
    }

    /// The inline record of `key` and `value`, with its encoded length.
    pub(super) fn inline<'a>(
        self,
        key: &'a [u8],
        value: &'a [u8],
    ) -> Result<StoredInline<'a>, LengthRefusal> {
        LengthRefusal::check(LengthBound::Value, value.len(), crate::record::MAX_VAL_LEN)?;
        let len = self.encoded_len(key, value, RecordKind::String { raw: false })?;
        Ok(StoredInline(AdmittedInline { key, value, len }))
    }

    /// The extent reference `ext` under `key`, with its encoded length.
    /// Whether its admission cost is representable is
    /// [`extent_admission_cost`](TieredTable::extent_admission_cost)'s.
    pub(super) fn extent(
        self,
        key: &[u8],
        ext: ExtentRef,
    ) -> Result<StoredExtent<'_>, LengthRefusal> {
        // Length-only: a reference encodes to exactly this many bytes.
        let reference = [0; crate::record::EXTENT_REF_LEN];
        let len = self.encoded_len(key, &reference, RecordKind::StringExtent)?;
        Ok(StoredExtent(AdmittedExtent { key, ext, len }))
    }

    /// The encoded length of a record a slot of this ring can hold.
    fn encoded_len(
        self,
        key: &[u8],
        value: &[u8],
        kind: RecordKind,
    ) -> Result<usize, LengthRefusal> {
        LengthRefusal::check(LengthBound::Key, key.len(), crate::record::MAX_KEY_LEN)?;
        // Length-only: the version never changes the encoded length.
        let len = RecordSpec { key, value, version: 0, expire_at_ms: None, kind }.encoded_len();
        LengthRefusal::check(LengthBound::InlineRecord, len, self.inline_record_max)?;
        Ok(len)
    }
}
