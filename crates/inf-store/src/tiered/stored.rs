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

/// What a boot places for a stored inline record (ADR-0257 D1, D2): the
/// record, or the reference to an extent the boot writes first.
#[derive(Debug)]
pub(super) enum StoredForm<'a> {
    Inline(StoredInline<'a>),
    Long(StoredLong<'a>),
}

/// A stored inline record longer than the tail takes: its value goes to an
/// extent, and only [`reference`](Self::reference) reaches the tail.
#[derive(Debug)]
pub(super) struct StoredLong<'a> {
    key: &'a [u8],
    value: &'a [u8],
    /// The inline record's encoded length, past the tail's bound.
    record: LengthRefusal,
    /// The reference record's length, as the tail takes it.
    len: PlaceableLen,
}

impl<'a> StoredLong<'a> {
    /// The reference record's length, as the tail takes it.
    pub(super) fn len(&self) -> &PlaceableLen {
        &self.len
    }

    /// The bytes the extent holds.
    pub(super) fn value(&self) -> &'a [u8] {
        self.value
    }

    /// The inline record's encoded length.
    pub(super) fn record_len(&self) -> u64 {
        self.record.len
    }

    /// Why the tail does not take the record, for a table with no machine to
    /// write an extent.
    pub(super) fn refusal(&self) -> LengthRefusal {
        self.record
    }

    /// The reference to `ext`, which holds the value.
    pub(super) fn reference(self, ext: ExtentRef) -> StoredExtent<'a> {
        debug_assert_eq!(ext.len, self.value.len() as u64, "the extent holds the whole value");
        StoredExtent(AdmittedExtent { key: self.key, ext, len: self.len })
    }
}

/// [`StoredInline`] of an extent reference, made by
/// [`StoredBounds::extent`] or of a [`StoredLong`].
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

    /// The form a boot places a stored inline record in: refused past the
    /// format's bounds, and where even a reference is past the tail's.
    #[inline]
    pub(super) fn replayed<'a>(
        self,
        key: &'a [u8],
        value: &'a [u8],
    ) -> Result<StoredForm<'a>, LengthRefusal> {
        match self.inline(key, value) {
            Ok(stored) => Ok(StoredForm::Inline(stored)),
            Err(refusal) => self.long(key, value, refusal).map(StoredForm::Long),
        }
    }

    /// The record `refusal` refused, as a reference: past the tail's bound
    /// the extent takes its value, past any other nothing does.
    #[cold]
    fn long<'a>(
        self,
        key: &'a [u8],
        value: &'a [u8],
        refusal: LengthRefusal,
    ) -> Result<StoredLong<'a>, LengthRefusal> {
        if refusal.bound != LengthBound::InlineRecord {
            return Err(refusal);
        }
        // Refused too, the reference states the record's own length: a key
        // alone fills the bound, or the value is shorter than a reference.
        let len = self.reference_len(key).map_err(|_| refusal)?;
        Ok(StoredLong { key, value, record: refusal, len })
    }

    /// The encoded length of an extent reference under `key`.
    fn reference_len(self, key: &[u8]) -> Result<PlaceableLen, LengthRefusal> {
        // Length-only: a reference encodes to exactly this many bytes.
        let reference = [0; crate::record::EXTENT_REF_LEN];
        self.encoded_len(key, &reference, RecordKind::StringExtent)
    }

    /// The extent reference `ext` under `key`, with its encoded length.
    /// Whether its admission cost is representable is
    /// [`extent_admission_cost`](TieredTable::extent_admission_cost)'s.
    pub(super) fn extent(
        self,
        key: &[u8],
        ext: ExtentRef,
    ) -> Result<StoredExtent<'_>, LengthRefusal> {
        let len = self.reference_len(key)?;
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

    /// A boot places a record at the tail's bound as it is and one a byte
    /// longer as the reference to its extent; past the format's bounds, and
    /// where a reference would not be placed either, it refuses with the
    /// record's own length.
    #[test]
    fn a_boot_takes_a_record_past_the_bound_as_a_reference() {
        let half = 1 << 12;
        let bounds = StoredBounds::of(RecordLenMax::in_ring(2 * half as u64));
        let value = vec![7; MAX_VAL_LEN + 1];
        let most = half - HEADER_LEN - 1;
        let Ok(StoredForm::Inline(stored)) = bounds.replayed(b"k", &value[..most]) else {
            panic!("half the ring is placed as it is")
        };
        assert_eq!(stored.len().bytes(), half);
        for len in [most + 1, MAX_VAL_LEN] {
            let Ok(StoredForm::Long(long)) = bounds.replayed(b"k", &value[..len]) else {
                panic!("{len} bytes take an extent")
            };
            assert_eq!(
                (long.record_len(), long.value().len()),
                ((HEADER_LEN + 1 + len) as u64, len)
            );
            assert_eq!(long.refusal().limit, half as u64);
            let ext = ExtentRef { extent_id: 9, offset: 0, len: len as u64 };
            let own = bounds.extent(b"k", ext).expect("a stored reference");
            assert_eq!(long.len().bytes(), own.len().bytes(), "as the stored one's");
            let (own, long) = (own.image(), long.reference(ext).image());
            assert_eq!((long.key, long.ext), (own.key, own.ext));
        }
        let refused = |key: &[u8], value: &[u8]| {
            let refusal = bounds.replayed(key, value).expect_err("refused");
            (refusal.bound, refusal.len)
        };
        let past = (MAX_VAL_LEN + 1) as u64;
        assert_eq!(refused(b"k", &value), (LengthBound::Value, past), "the format's");
        let key = [b'k'; MAX_KEY_LEN + 1];
        assert_eq!(refused(&key, b"v"), (LengthBound::Key, key.len() as u64), "the format's");
        // No namespace derives a ring this short: the refusal is the type's.
        let short = StoredBounds::of(RecordLenMax::in_ring(256));
        let refusal = short.replayed(&key[..120], &value[..20]).expect_err("nor its reference");
        assert_eq!((refusal.bound, refusal.limit), (LengthBound::InlineRecord, 128));
        assert_eq!(refusal.len, (HEADER_LEN + 120 + 20) as u64, "the record's own length");
    }
}
