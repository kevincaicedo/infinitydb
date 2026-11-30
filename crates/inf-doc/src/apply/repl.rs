//! What a planned edit writes in its range's place (ADR-0217 D9). A `Repl` is
//! made by a [`ReplBudget`] alone, which counts its bytes against the write's
//! body cap before they exist. The planned edits are disjoint and each removes
//! its own range, so their replacements sum to at most the output: the count
//! refuses nothing the output's own check admits.

use super::{ApplyError, Number, encode_number};
use crate::cursor::{MatchArr, MatchStr, TapeRange};
use crate::emit;
use crate::path::EntryMeter;
use crate::tape::TAG_ARR;

/// A replacement. An op's operand is borrowed, however many sites take it.
pub(super) struct Repl<'a> {
    bytes: Bytes<'a>,
}

enum Bytes<'a> {
    /// Part of the request or a constant: a removal's is empty.
    Borrowed(&'a [u8]),
    /// A new member: its key, its header written with the output, and its
    /// value.
    Member {
        key: &'a [u8],
        value: &'a [u8],
    },
    /// An array of these elements, its header written with the output.
    Window(Box<[u8]>),
    Number {
        encoded: [u8; emit::I64_MAX_LEN],
        len: usize,
    },
    /// Boxed, as a window is: what the count admitted is what the plan holds.
    Owned(Box<[u8]>),
}

impl Repl<'_> {
    pub(super) fn len(&self) -> usize {
        match &self.bytes {
            Bytes::Borrowed(bytes) => bytes.len(),
            Bytes::Member { key, value } => member_len(key, value),
            Bytes::Window(elements) => emit::CONTAINER_OPEN_LEN + elements.len(),
            Bytes::Number { len, .. } => *len,
            Bytes::Owned(bytes) => bytes.len(),
        }
    }

    pub(super) fn write_into(&self, out: &mut Vec<u8>) {
        match &self.bytes {
            Bytes::Borrowed(bytes) => out.extend_from_slice(bytes),
            Bytes::Member { key, value } => {
                emit::str(out, key);
                out.extend_from_slice(value);
            }
            Bytes::Window(elements) => {
                let len_at = emit::begin(out, TAG_ARR);
                out.extend_from_slice(elements);
                emit::end(out, len_at);
            }
            Bytes::Number { encoded, len } => out.extend_from_slice(&encoded[..*len]),
            Bytes::Owned(bytes) => out.extend_from_slice(bytes),
        }
    }
}

fn member_len(key: &[u8], value: &[u8]) -> usize {
    emit::str_header_len(key.len()).saturating_add(key.len()).saturating_add(value.len())
}

/// The replacement bytes a plan may still hold.
pub(super) struct ReplBudget {
    left: usize,
}

impl ReplBudget {
    pub(super) fn new(body_bytes_max: usize) -> ReplBudget {
        ReplBudget { left: body_bytes_max }
    }

    pub(super) fn left(&self) -> usize {
        self.left
    }

    fn take(&mut self, bytes: usize) -> Result<(), ApplyError> {
        self.left = self.left.checked_sub(bytes).ok_or(ApplyError::TooLarge)?;
        Ok(())
    }

    /// A removal: no bytes, so nothing to count.
    pub(super) fn removal<'a>(&self) -> Repl<'a> {
        Repl { bytes: Bytes::Borrowed(&[]) }
    }

    pub(super) fn borrowed<'a>(&mut self, bytes: &'a [u8]) -> Result<Repl<'a>, ApplyError> {
        self.take(bytes.len())?;
        Ok(Repl { bytes: Bytes::Borrowed(bytes) })
    }

    pub(super) fn member<'a>(
        &mut self,
        key: &'a [u8],
        value: &'a [u8],
    ) -> Result<Repl<'a>, ApplyError> {
        self.take(member_len(key, value))?;
        Ok(Repl { bytes: Bytes::Member { key, value } })
    }

    pub(super) fn number<'a>(&mut self, number: Number) -> Result<Repl<'a>, ApplyError> {
        let mut encoded = [0; emit::I64_MAX_LEN];
        let len = encode_number(number, &mut encoded);
        self.take(len)?;
        Ok(Repl { bytes: Bytes::Number { encoded, len } })
    }

    /// `old` with `payload` behind it, the old string's copy charged.
    pub(super) fn appended<'a>(
        &mut self,
        old: MatchStr<'_>,
        payload: &[u8],
        meter: &mut EntryMeter,
    ) -> Result<Repl<'a>, ApplyError> {
        let len = old.len() + payload.len();
        let bytes_len = emit::str_header_len(len) + len;
        self.take(bytes_len)?;
        let mut bytes = Vec::with_capacity(bytes_len);
        emit::str_header(&mut bytes, len);
        old.copy_into(&mut bytes, meter)?;
        bytes.extend_from_slice(payload);
        Ok(Repl { bytes: Bytes::Owned(bytes.into_boxed_slice()) })
    }

    /// An array of the elements in `range` of `array`, their copy charged.
    pub(super) fn window<'a>(
        &mut self,
        array: MatchArr<'_>,
        range: TapeRange,
        meter: &mut EntryMeter,
    ) -> Result<Repl<'a>, ApplyError> {
        let len = (range.end - range.begin) as usize;
        self.take(emit::CONTAINER_OPEN_LEN + len)?;
        let mut elements = Vec::with_capacity(len);
        #[allow(clippy::disallowed_methods, reason = "raw: each byte copied is charged")]
        array.copy_range_into(range, &mut elements, meter)?;
        Ok(Repl { bytes: Bytes::Window(elements.into_boxed_slice()) })
    }

    /// A merge's bytes, which its own bound held to [`Self::left`].
    pub(super) fn merged<'a>(&mut self, bytes: Box<[u8]>) -> Result<Repl<'a>, ApplyError> {
        self.take(bytes.len())?;
        Ok(Repl { bytes: Bytes::Owned(bytes) })
    }
}
