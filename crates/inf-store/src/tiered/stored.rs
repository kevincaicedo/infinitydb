//! What a boot asks of a record already stored: the format's bounds and
//! the longest record the tail takes, and no other setting (ADR-0062 D3).
//! A write asks the same and, besides, its namespace's settings.

use super::extent::AdmittedExtent;
use super::*;

/// The bounds of a stored record. Built from the tail's bound alone, so any
/// other namespace setting is out of its reach: one lowered after the
/// record was written governs later writes and leaves the record as it is
/// (ADR-0062 D3). The tail's bound (ADR-0257 D1) is the one here that a
/// setting still moves, because each boot derives its ring from
/// `MEM-BUDGET` and `MAINTAIN-SLICE` (ADR-0102 D2).
#[derive(Copy, Clone, Debug)]
pub(super) struct StoredBounds {
    record_len_max: RecordLenMax,
}

/// A stored inline record a boot may place. Only
/// [`StoredBounds::inline`] makes one, and replay's arm takes nothing else,
/// so a record admitted as a new write does not reach it.
#[derive(Debug)]
pub(super) struct StoredInline<'a>(AdmittedInline<'a>);

impl<'a> StoredInline<'a> {
    /// The record's length, as the tail takes it.
    pub(super) fn len(&self) -> &PlaceableLen {
        &self.0.len
    }

    pub(super) fn image(self) -> AdmittedInline<'a> {
        self.0
    }
}

/// [`StoredInline`] of an extent reference, made by
/// [`StoredBounds::extent`] alone.
#[derive(Debug)]
pub(super) struct StoredExtent<'a>(AdmittedExtent<'a>);

impl<'a> StoredExtent<'a> {
    /// The reference record's length, as the tail takes it.
    pub(super) fn len(&self) -> &PlaceableLen {
        &self.0.len
    }

    pub(super) fn image(self) -> AdmittedExtent<'a> {
        self.0
    }
}

impl StoredBounds {
    pub(super) fn of(record_len_max: RecordLenMax) -> StoredBounds {
        StoredBounds { record_len_max }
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

    /// The encoded length of a record this tail takes.
    fn encoded_len(
        self,
        key: &[u8],
        value: &[u8],
        kind: RecordKind,
    ) -> Result<PlaceableLen, LengthRefusal> {
        LengthRefusal::check(LengthBound::Key, key.len(), crate::record::MAX_KEY_LEN)?;
        // Length-only: the version never changes the encoded length.
        let len = RecordSpec { key, value, version: 0, expire_at_ms: None, kind }.encoded_len();
        self.record_len_max.placeable(len).ok_or_else(|| {
            let limit = self.record_len_max.bytes();
            LengthRefusal { bound: LengthBound::InlineRecord, len: len as u64, limit }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{HEADER_LEN, MAX_KEY_LEN, MAX_VAL_LEN};

    /// Each bound at its value and one past it.
    #[test]
    fn a_stored_record_is_taken_up_to_each_bound() {
        let wide = StoredBounds::of(RecordLenMax::FORMAT);
        let refusal = |bound, len: usize, limit: usize| {
            Some(LengthRefusal { bound, len: len as u64, limit: limit as u64 })
        };
        let inline =
            |bounds: StoredBounds, key: &[u8], value: &[u8]| bounds.inline(key, value).err();
        let ext = ExtentRef { extent_id: 7, offset: 0, len: u64::MAX };

        let key = [b'k'; MAX_KEY_LEN + 1];
        assert_eq!(inline(wide, &key[1..], b""), None);
        assert!(wide.extent(&key[1..], ext).is_ok(), "no blob maximum is asked");
        let over = refusal(LengthBound::Key, MAX_KEY_LEN + 1, MAX_KEY_LEN);
        assert_eq!(inline(wide, &key, b""), over);
        assert_eq!(wide.extent(&key, ext).err(), over);

        let value = vec![0; MAX_VAL_LEN + 1];
        assert_eq!(inline(wide, b"k", &value[1..]), None);
        let over = refusal(LengthBound::Value, MAX_VAL_LEN + 1, MAX_VAL_LEN);
        assert_eq!(inline(wide, b"k", &value), over);

        let half = 1 << 12;
        let bounds = StoredBounds::of(RecordLenMax::in_ring(2 * half as u64));
        let most = half - HEADER_LEN - 1;
        let taken = bounds.inline(b"k", &value[..most]).expect("half the ring");
        assert_eq!(taken.len().bytes(), half);
        let image = taken.image();
        assert_eq!((image.key, image.value.len()), (&b"k"[..], most));
        let over = refusal(LengthBound::InlineRecord, half + 1, half);
        assert_eq!(inline(bounds, b"k", &value[..=most]), over);
    }
}
