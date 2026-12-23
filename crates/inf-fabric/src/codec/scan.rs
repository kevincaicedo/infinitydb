//! A `.SCAN` leg on the wire (ADR-0237 A2): [`ScanPosition`], one encoding
//! of a place in a cell's record table, which the leg and its answer share;
//! and [`ScanReply`], the answer: an end, where the walk stopped, and the
//! body the leg sent asked for. One writer, [`ScanReplyWriter`] and its
//! whole form [`encode_scan_reply`]; two typed doors over one head reader,
//! [`decode_scan_reply`] for a documents leg and [`decode_scan_count_reply`]
//! for a `COUNT(*)` leg, so neither drain reads the other's body.
//!
//! The codec refuses a shape no scan leg sends (A2.4); whether a position
//! is the live table's and the counts true is the peer's.
// ADR-0144 D2/D3: a decoder scope; docs/lint-scopes.tsv names its tier per lint family.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use core::num::{NonZeroU32, NonZeroU64};

use inf_foundation::varint;

use super::{
    CodecError, HeadOverGap, ITEM_INLINE, ITEM_STUB, InlineRefused, ItemBody, ItemRefused,
    LegPosition, PAGE_ITEM_BYTES_MIN, PageReplyWriter, Reader, encode_position, page_item_len,
    varint_len,
};
use crate::limits::SCAN_REPLY_HEAD_BYTES_MAX;

/// No position: the walk starts at the table's first home group.
pub(super) const SCAN_AT_NONE: u8 = 0;
const SCAN_AT_BOUNDARY: u8 = 1;
const SCAN_AT_IN_GROUP: u8 = 2;

// A scan reply's ends, outside the page and count replies' (0 to 5, 8 to
// 12), so a body read by another leg's reader is `InvalidTag` at byte 0.
const SCAN_END_EXHAUSTED: u8 = 16;
const SCAN_END_BUDGET: u8 = 17;
const SCAN_END_RESTART: u8 = 18;
const SCAN_END_BUSY: u8 = 19;

/// A place in one cell's record table (ADR-0141 A1.1; ADR-0241 D4.1): before
/// a home group, nothing of it walked, or inside a home's chain before one
/// slot, cut under an epoch. `instance` is the issuing table's stamp, never
/// 0 (ADR-0213 D1), so a cell's start is no position: it is `None`. Width:
/// `stride` is a `u32` where a table's is a `usize`; no table within the
/// envelope has 2^32 groups, so none issues a stride past it, and a leg
/// sent a stride past the live mask answers `Restart`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ScanPosition {
    Boundary { instance: NonZeroU64, home: u64 },
    InGroup { instance: NonZeroU64, home: u64, epoch: u64, stride: u32, slot: u8 },
}

/// Why a scan leg ended (ADR-0237 A2.3).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ScanEnd {
    /// The cell's table is walked to its end: no `next`.
    Exhausted,
    /// A budget, or the soft mark at a home-group boundary: `next` names
    /// where the walk stopped.
    Budget,
    /// Its position is not the live table's: nothing read, nothing carried.
    Restart,
    /// The cell's parked set is full: nothing walked, nothing carried.
    Busy,
}

/// A scan leg's answer, the bytes of its `Reply`: its end, where a next leg
/// on its cell starts, and its body, [`ScanItems`] or [`ScanCounts`].
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ScanReply<B> {
    pub end: ScanEnd,
    pub next: Option<ScanPosition>,
    pub body: B,
}

/// One match of a documents leg: a record at `(b"", pk)`, a point's form.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct ScanItem<'a> {
    pub pk: &'a [u8],
    pub body: ItemBody<'a>,
}

/// A documents leg's body: its matches in walk order.
pub type ScanItems<'a> = Vec<ScanItem<'a>>;

/// A `COUNT(*)` leg's body: the records the residual matched, and the
/// records live at the read whose home the leg walked.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub struct ScanCounts {
    pub matched: u32,
    pub examined: u32,
}

/// A body of a scan reply: what the one writer writes after the head and
/// what the shared shape reads of it.
pub trait ScanBody: sealed::Sealed {
    /// The body's bytes after the head's end and `next`.
    fn body_len(&self) -> usize;
    /// Appends the body.
    fn write_body(&self, out: &mut Vec<u8>);
    /// Whether the body holds anything a refused leg may not carry.
    fn carries(&self) -> bool;
    /// Whether the body is one a leg writes, as its reader admits it
    /// (ADR-0237 A2.4): a stub alone, a match one of what was examined.
    fn well_formed(&self) -> bool;
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::ScanItems<'_> {}
    impl Sealed for super::ScanCounts {}
}

impl ScanBody for ScanItems<'_> {
    fn body_len(&self) -> usize {
        let mut len = varint_len(self.len() as u64);
        for item in self {
            len = len.saturating_add(item.encoded_len());
        }
        len
    }

    fn write_body(&self, out: &mut Vec<u8>) {
        varint::encode_u64(self.len() as u64, out);
        for item in self {
            encode_position(LegPosition { key: b"", pk: item.pk }, out);
            match item.body {
                ItemBody::Inline(bytes) => {
                    out.push(ITEM_INLINE);
                    super::encode_bytes(bytes, out);
                }
                ItemBody::Stub { stored_len } => {
                    out.push(ITEM_STUB);
                    out.extend_from_slice(&stored_len.to_le_bytes());
                }
            }
        }
    }

    fn carries(&self) -> bool {
        !self.is_empty()
    }

    fn well_formed(&self) -> bool {
        let stub = self.iter().any(|item| matches!(item.body, ItemBody::Stub { .. }));
        !stub || self.len() == 1
    }
}

impl ScanBody for ScanCounts {
    fn body_len(&self) -> usize {
        4 + 4
    }

    fn write_body(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.matched.to_le_bytes());
        out.extend_from_slice(&self.examined.to_le_bytes());
    }

    fn carries(&self) -> bool {
        self.matched > 0 || self.examined > 0
    }

    fn well_formed(&self) -> bool {
        self.matched <= self.examined
    }
}

impl ScanItem<'_> {
    /// The bytes the writer writes for this item, at `(b"", pk)`.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        let body = match self.body {
            ItemBody::Inline(bytes) => Some(bytes.len()),
            ItemBody::Stub { .. } => None,
        };
        page_item_len(0, self.pk.len(), body)
    }
}

/// The bytes an optional position takes: its tag and its fields.
pub(super) fn scan_at_len(at: Option<ScanPosition>) -> usize {
    match at {
        None => 1,
        Some(ScanPosition::Boundary { .. }) => 1 + 8 + 8,
        Some(ScanPosition::InGroup { .. }) => 1 + 8 + 8 + 8 + 4 + 1,
    }
}

/// The one writer of an optional position, a leg's `at` and a reply's
/// `next` alike (A2.1).
pub(super) fn encode_scan_at(at: Option<ScanPosition>, out: &mut Vec<u8>) {
    match at {
        None => out.push(SCAN_AT_NONE),
        Some(ScanPosition::Boundary { instance, home }) => {
            out.push(SCAN_AT_BOUNDARY);
            out.extend_from_slice(&instance.get().to_le_bytes());
            out.extend_from_slice(&home.to_le_bytes());
        }
        Some(ScanPosition::InGroup { instance, home, epoch, stride, slot }) => {
            out.push(SCAN_AT_IN_GROUP);
            out.extend_from_slice(&instance.get().to_le_bytes());
            out.extend_from_slice(&home.to_le_bytes());
            out.extend_from_slice(&epoch.to_le_bytes());
            out.extend_from_slice(&stride.to_le_bytes());
            out.push(slot);
        }
    }
}

impl<'a> Reader<'a> {
    /// The one reader of an optional position: `instance` 0 is no stamp's.
    pub(super) fn scan_at(&mut self) -> Result<Option<ScanPosition>, CodecError> {
        let tag = self.u8()?;
        if tag == SCAN_AT_NONE {
            return Ok(None);
        }
        if tag != SCAN_AT_BOUNDARY && tag != SCAN_AT_IN_GROUP {
            return Err(CodecError::InvalidTag(tag));
        }
        let instance = NonZeroU64::new(self.u64_le()?).ok_or(CodecError::ScanInstanceZero)?;
        let home = self.u64_le()?;
        if tag == SCAN_AT_BOUNDARY {
            return Ok(Some(ScanPosition::Boundary { instance, home }));
        }
        let epoch = self.u64_le()?;
        let stride = self.u32_le()?;
        let slot = self.u8()?;
        Ok(Some(ScanPosition::InGroup { instance, home, epoch, stride, slot }))
    }

    /// A scan leg's fields after its program: `at`, `work` (0 refused),
    /// `items` (0 a count leg).
    pub(super) fn scan_leg_tail(
        &mut self,
    ) -> Result<(Option<ScanPosition>, NonZeroU32, Option<NonZeroU32>), CodecError> {
        let at = self.scan_at()?;
        let work = NonZeroU32::new(self.u32_le()?).ok_or(CodecError::ScanWorkZero)?;
        let items = NonZeroU32::new(self.u32_le()?);
        Ok((at, work, items))
    }

    /// A scan reply's head: its end and `next`.
    fn scan_head(&mut self) -> Result<(ScanEnd, Option<ScanPosition>), CodecError> {
        let end = match self.u8()? {
            SCAN_END_EXHAUSTED => ScanEnd::Exhausted,
            SCAN_END_BUDGET => ScanEnd::Budget,
            SCAN_END_RESTART => ScanEnd::Restart,
            SCAN_END_BUSY => ScanEnd::Busy,
            other => return Err(CodecError::InvalidTag(other)),
        };
        Ok((end, self.scan_at()?))
    }
}

fn end_tag(end: ScanEnd) -> u8 {
    match end {
        ScanEnd::Exhausted => SCAN_END_EXHAUSTED,
        ScanEnd::Budget => SCAN_END_BUDGET,
        ScanEnd::Restart => SCAN_END_RESTART,
        ScanEnd::Busy => SCAN_END_BUSY,
    }
}

/// A reply's head bytes: its end, `next`, and for a documents body its
/// item count's varint.
fn head_len(next: Option<ScanPosition>) -> usize {
    1usize.saturating_add(scan_at_len(next))
}

/// Appends `reply`'s bytes: its end, `next`, then its body. The whole form
/// of [`ScanReplyWriter`] for a body in hand, and a count leg's one writer.
pub fn encode_scan_reply<B: ScanBody>(reply: &ScanReply<B>, out: &mut Vec<u8>) {
    debug_assert_eq!(head_shape(reply.end, reply.next, reply.body.carries()), Ok(()), "its shape");
    // The writer asserts what the reader refuses (ADR-0237 A2.4).
    debug_assert!(reply.body.well_formed(), "a scan reply's body no leg writes");
    out.push(end_tag(reply.end));
    encode_scan_at(reply.next, out);
    reply.body.write_body(out);
}

/// The bytes [`encode_scan_reply`] writes for `reply`.
#[must_use]
pub fn scan_reply_len<B: ScanBody>(reply: &ScanReply<B>) -> usize {
    head_len(reply.next).saturating_add(reply.body.body_len())
}

/// Decodes a documents leg's reply, read under the `work` and `items` the
/// leg was sent. **Total**: any bytes and bounds answer a reply or a typed
/// error; the item list is sized only after the bytes prove they hold that
/// many items, so a hostile count is `Truncated`, never an allocation.
///
/// # Errors
/// The bytes first (`Truncated`, `BadVarint`, `InvalidTag`, `TrailingBytes`,
/// `ScanInstanceZero`), then A2.4's rows in order.
pub fn decode_scan_reply(
    bytes: &[u8],
    work: NonZeroU32,
    items: NonZeroU32,
) -> Result<ScanReply<ScanItems<'_>>, CodecError> {
    let mut reader = Reader { buf: bytes };
    let (end, next) = reader.scan_head()?;
    let count = reader.varint()?;
    let count = usize::try_from(count)
        .ok()
        .filter(|&count| count <= reader.buf.len() / PAGE_ITEM_BYTES_MIN)
        .ok_or(CodecError::Truncated)?;
    let mut body = Vec::with_capacity(count);
    let mut keyed = false;
    for _ in 0..count {
        let at = reader.position()?;
        keyed |= !at.key.is_empty();
        let item_body = match reader.u8()? {
            ITEM_INLINE => ItemBody::Inline(reader.bytes()?),
            ITEM_STUB => ItemBody::Stub { stored_len: reader.u64_le()? },
            other => return Err(CodecError::InvalidTag(other)),
        };
        body.push(ScanItem { pk: at.pk, body: item_body });
    }
    if !reader.buf.is_empty() {
        return Err(CodecError::TrailingBytes);
    }
    head_shape(end, next, !body.is_empty())?;
    let stubs = body.iter().filter(|item| matches!(item.body, ItemBody::Stub { .. })).count();
    if stubs > 0 && body.len() != 1 {
        return Err(CodecError::StubNotAlone);
    }
    if keyed {
        return Err(CodecError::ScanItemKeyed);
    }
    // Each item is an occupied slot the walk examined, a unit of its work.
    let over = |bound: NonZeroU32| body.len() as u64 > u64::from(bound.get());
    if over(items) || over(work) {
        return Err(CodecError::ScanOffBudget);
    }
    Ok(ScanReply { end, next, body })
}

/// Decodes a `COUNT(*)` leg's reply, read under the `work` it was sent.
/// **Total**, and its shape fixed, so nothing is allocated.
///
/// # Errors
/// The bytes first, then A2.4's rows in order.
pub fn decode_scan_count_reply(
    bytes: &[u8],
    work: NonZeroU32,
) -> Result<ScanReply<ScanCounts>, CodecError> {
    let mut reader = Reader { buf: bytes };
    let (end, next) = reader.scan_head()?;
    let matched = reader.u32_le()?;
    let examined = reader.u32_le()?;
    if !reader.buf.is_empty() {
        return Err(CodecError::TrailingBytes);
    }
    let body = ScanCounts { matched, examined };
    head_shape(end, next, body.carries())?;
    if examined > work.get() {
        return Err(CodecError::ScanOffBudget);
    }
    if matched > examined {
        return Err(CodecError::MatchedOverExamined);
    }
    Ok(ScanReply { end, next, body })
}

/// A2.4's head rows, in order: a refused leg carries nothing; an open one
/// names where it stopped; an exhausted one names nothing.
fn head_shape(end: ScanEnd, next: Option<ScanPosition>, carries: bool) -> Result<(), CodecError> {
    match end {
        ScanEnd::Restart | ScanEnd::Busy if next.is_some() || carries => {
            Err(CodecError::RefusedLegCarries)
        }
        ScanEnd::Budget if next.is_none() => Err(CodecError::OpenLegWithoutFrontier),
        ScanEnd::Exhausted if next.is_some() => Err(CodecError::ExhaustedWithPosition),
        ScanEnd::Exhausted | ScanEnd::Budget | ScanEnd::Restart | ScanEnd::Busy => Ok(()),
    }
}

/// A documents leg's reply written in steps into one frame the caller
/// reuses, as [`PageReplyWriter`] writes a page: a gap of
/// [`SCAN_REPLY_HEAD_BYTES_MAX`], each match at `(b"", pk)` charged to the
/// allowance before a byte of it is written, then the head right-aligned in
/// the gap. The reply is `out[start..]`, in [`encode_scan_reply`]'s layout.
pub struct ScanReplyWriter<'b> {
    items: PageReplyWriter<'b>,
}

impl<'b> ScanReplyWriter<'b> {
    /// A writer that appends to `out`, whose items may carry
    /// `items_bytes_max` encoded bytes.
    pub fn begin(out: &'b mut Vec<u8>, items_bytes_max: usize) -> ScanReplyWriter<'b> {
        let items = PageReplyWriter::begin(out, SCAN_REPLY_HEAD_BYTES_MAX, items_bytes_max);
        ScanReplyWriter { items }
    }

    /// An inline match at `(b"", pk)`, as [`PageReplyWriter::inline_item`].
    ///
    /// # Errors
    /// [`InlineRefused`], as [`PageReplyWriter::inline_item`]'s.
    pub fn inline_item<E>(
        &mut self,
        pk: &[u8],
        stored_len: usize,
        body: impl FnOnce(&mut Vec<u8>) -> Result<(), E>,
    ) -> Result<(), InlineRefused<E>> {
        self.items.inline_item(LegPosition { key: b"", pk }, stored_len, body)
    }

    /// A stub at `(b"", pk)`: the leg's first match over its allowance.
    ///
    /// # Errors
    /// [`ItemRefused`]: the reply holds an item, or the stub is past the
    /// allowance; nothing of it is written.
    pub fn stub_item(&mut self, pk: &[u8], stored_len: u64) -> Result<(), ItemRefused> {
        self.items.stub_item(LegPosition { key: b"", pk }, stored_len)
    }

    /// The items' encoded bytes the reply may still carry.
    #[must_use]
    pub fn room(&self) -> usize {
        self.items.room
    }

    /// Writes the head right-aligned in the gap; the reply's first byte.
    ///
    /// # Errors
    /// [`HeadOverGap`]: no head of a scan reply is past its gap, so only a
    /// broken writer reaches it.
    pub fn finish(self, end: ScanEnd, next: Option<ScanPosition>) -> Result<usize, HeadOverGap> {
        let items = self.items.items;
        debug_assert_eq!(head_shape(end, next, items > 0), Ok(()), "a scan leg's shape");
        let len = head_len(next).saturating_add(varint_len(items as u64));
        self.items.place_head(len, |out| {
            out.push(end_tag(end));
            encode_scan_at(next, out);
            varint::encode_u64(items as u64, out);
        })
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::super::{
        CODEC_VERSION, CountEnd, CountReply, HEADER_LEN, LegEnd, OP_BATCH, Op, PageReply, decode,
        decode_count_reply, decode_page_reply, encode, encode_count_reply, encode_page_reply,
        encoded_len,
    };
    use super::*;
    use crate::limits::REPLY_CHUNK_BYTES_MAX;
    use crate::msg::FabricToken;

    fn nz(v: u32) -> NonZeroU32 {
        NonZeroU32::new(v).unwrap()
    }

    fn stamp(v: u64) -> NonZeroU64 {
        NonZeroU64::new(v).unwrap()
    }

    const IN_GROUP: ScanPosition =
        ScanPosition::InGroup { instance: NonZeroU64::MIN, home: 9, epoch: 3, stride: 2, slot: 15 };

    fn leg_frame(at: Option<ScanPosition>, work: u32, items: u32) -> Vec<u8> {
        let leg =
            QueryLeg::Scan { program: b"p", at, work: nz(work), items: NonZeroU32::new(items) };
        let mut out = Vec::new();
        encode(&Op::QueryOp { token: FabricToken(1), leg }, &mut out);
        out
    }

    use super::super::QueryLeg;

    /// A scan leg round-trips at each `at` tag, a count leg and a documents
    /// leg of 1,000, at a work of 1 and of `u32::MAX`; each refusal of its
    /// bytes is typed, and it never rides a batch.
    #[test]
    fn a_scan_leg_round_trips_at_each_position_and_its_refusals_are_typed() {
        let boundary = ScanPosition::Boundary { instance: stamp(u64::MAX), home: 0 };
        for at in [None, Some(boundary), Some(IN_GROUP)] {
            for (work, items) in [(1, 0), (u32::MAX, 1_000), (2_048, 1)] {
                let frame = leg_frame(at, work, items);
                let op = decode(&frame).unwrap();
                assert_eq!(encoded_len(&op), frame.len(), "its measure is its length");
                let mut again = Vec::new();
                encode(&op, &mut again);
                assert_eq!(again, frame);
            }
        }
        let frame = leg_frame(Some(IN_GROUP), 17, 0);
        let fields = HEADER_LEN + 8 + 1 + 2;
        assert_eq!(frame.len(), fields + 30 + 4 + 4, "token, tag, program, at, work, items");
        let work_at = frame.len() - 8;
        let mut zero = frame.clone();
        zero[work_at..work_at + 4].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(decode(&zero), Err(CodecError::ScanWorkZero));
        let mut unstamped = frame.clone();
        unstamped[fields + 1..fields + 9].copy_from_slice(&0u64.to_le_bytes());
        assert_eq!(decode(&unstamped), Err(CodecError::ScanInstanceZero));
        let mut tag = frame.clone();
        tag[fields] = 3;
        assert_eq!(decode(&tag), Err(CodecError::InvalidTag(3)));
        let mut longer = frame.clone();
        longer.push(0);
        let len = u32::try_from(longer.len() - HEADER_LEN).unwrap();
        longer[4..8].copy_from_slice(&len.to_le_bytes());
        assert_eq!(decode(&longer), Err(CodecError::TrailingBytes));
        let mut spliced = vec![CODEC_VERSION, OP_BATCH, 0, 0, 0, 0, 0, 0, 1];
        spliced.extend_from_slice(&frame);
        let len = u32::try_from(spliced.len() - HEADER_LEN).unwrap();
        spliced[4..8].copy_from_slice(&len.to_le_bytes());
        assert_eq!(decode(&spliced), Err(CodecError::QueryOpInBatch));
    }

    fn docs(end: ScanEnd, next: Option<ScanPosition>, items: ScanItems<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        let reply = ScanReply { end, next, body: items };
        encode_scan_reply(&reply, &mut out);
        assert_eq!(scan_reply_len(&reply), out.len(), "its measure is its length");
        out
    }

    fn counts(end: ScanEnd, next: Option<ScanPosition>, matched: u32, examined: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let reply = ScanReply { end, next, body: ScanCounts { matched, examined } };
        encode_scan_reply(&reply, &mut out);
        assert_eq!(scan_reply_len(&reply), out.len(), "its measure is its length");
        out
    }

    const INLINE: ScanItem<'static> = ScanItem { pk: b"doc:1", body: ItemBody::Inline(b"ab") };
    const STUB: ScanItem<'static> =
        ScanItem { pk: b"doc:2", body: ItemBody::Stub { stored_len: 70_000 } };

    /// Each end of A2.3's table decodes through both doors, and each A2.4
    /// row answers its error: the writer's debug assertion is bypassed by
    /// writing the bytes by hand where it would refuse them.
    #[test]
    fn each_end_decodes_and_each_refusal_row_answers_its_error() {
        let (work, items) = (nz(2_048), nz(100));
        let next = Some(IN_GROUP);
        for (end, next) in [(ScanEnd::Exhausted, None), (ScanEnd::Budget, next)] {
            let bytes = docs(end, next, vec![INLINE]);
            let reply = decode_scan_reply(&bytes, work, items).unwrap();
            assert_eq!((reply.end, reply.next, reply.body), (end, next, vec![INLINE]));
            let stub = docs(end, next, vec![STUB]);
            assert_eq!(decode_scan_reply(&stub, work, items).unwrap().body, vec![STUB]);
            let bytes = counts(end, next, 2, 3);
            let reply = decode_scan_count_reply(&bytes, work).unwrap();
            assert_eq!(reply.body, ScanCounts { matched: 2, examined: 3 });
        }
        for end in [ScanEnd::Restart, ScanEnd::Busy] {
            assert!(decode_scan_reply(&docs(end, None, vec![]), work, items).is_ok());
            assert!(decode_scan_count_reply(&counts(end, None, 0, 0), work).is_ok());
        }
        let hand = |end: u8, next: Option<ScanPosition>, body: &dyn Fn(&mut Vec<u8>)| {
            let mut out = vec![end];
            encode_scan_at(next, &mut out);
            body(&mut out);
            out
        };
        fn one(pk: &'static [u8], key: &'static [u8]) -> impl Fn(&mut Vec<u8>) {
            move |out: &mut Vec<u8>| {
                out.push(1);
                encode_position(LegPosition { key, pk }, out);
                out.push(ITEM_INLINE);
                super::super::encode_bytes(b"ab", out);
            }
        }
        let pair = |m: u32, e: u32| {
            move |out: &mut Vec<u8>| {
                out.extend_from_slice(&m.to_le_bytes());
                out.extend_from_slice(&e.to_le_bytes());
            }
        };
        let rows: [(Vec<u8>, CodecError); 5] = [
            (hand(SCAN_END_RESTART, next, &|o| o.push(0)), CodecError::RefusedLegCarries),
            (hand(SCAN_END_BUSY, None, &one(b"d", b"")), CodecError::RefusedLegCarries),
            (hand(SCAN_END_BUDGET, None, &|o| o.push(0)), CodecError::OpenLegWithoutFrontier),
            (hand(SCAN_END_EXHAUSTED, next, &|o| o.push(0)), CodecError::ExhaustedWithPosition),
            (hand(SCAN_END_EXHAUSTED, None, &one(b"d", b"k")), CodecError::ScanItemKeyed),
        ];
        for (bytes, error) in rows {
            assert_eq!(decode_scan_reply(&bytes, work, items), Err(error));
        }
        let mut crowded = hand(SCAN_END_BUDGET, next, &one(b"d", b""));
        crowded[1 + 30] = 2;
        encode_position(LegPosition { key: b"", pk: b"e" }, &mut crowded);
        crowded.push(ITEM_STUB);
        crowded.extend_from_slice(&9u64.to_le_bytes());
        assert_eq!(decode_scan_reply(&crowded, work, items), Err(CodecError::StubNotAlone));
        let two = docs(ScanEnd::Exhausted, None, vec![INLINE, INLINE]);
        assert_eq!(decode_scan_reply(&two, work, nz(1)), Err(CodecError::ScanOffBudget));
        assert_eq!(decode_scan_reply(&two, nz(1), items), Err(CodecError::ScanOffBudget));
        let counted = [
            (hand(SCAN_END_BUSY, None, &pair(0, 1)), CodecError::RefusedLegCarries),
            (hand(SCAN_END_EXHAUSTED, None, &pair(0, 2_049)), CodecError::ScanOffBudget),
            (hand(SCAN_END_EXHAUSTED, None, &pair(4, 3)), CodecError::MatchedOverExamined),
        ];
        for (bytes, error) in counted {
            assert_eq!(decode_scan_count_reply(&bytes, work), Err(error));
        }
        // Not refused: a count under its work at `Budget` (a soft mark).
        assert!(decode_scan_count_reply(&counts(ScanEnd::Budget, next, 0, 1), work).is_ok());
    }

    /// A page, a count and a scan reply are each other's `InvalidTag` at
    /// their first byte: no drain reads another leg's body.
    #[test]
    fn a_page_a_count_and_a_scan_reply_are_each_others_invalid_tag() {
        let mut page = Vec::new();
        encode_page_reply(
            &PageReply { end: LegEnd::Exhausted, frontier: None, items: vec![] },
            &mut page,
        );
        let mut count = Vec::new();
        let reply =
            CountReply { end: CountEnd::Exhausted, position: None, matched: 0, examined: 0 };
        encode_count_reply(&reply, &mut count);
        let scan = docs(ScanEnd::Exhausted, None, vec![]);
        let scan_count = counts(ScanEnd::Exhausted, None, 0, 0);
        let (work, items) = (nz(2_048), nz(100));
        assert_eq!(decode_page_reply(&scan), Err(CodecError::InvalidTag(SCAN_END_EXHAUSTED)));
        assert_eq!(decode_count_reply(&scan_count, work), Err(CodecError::InvalidTag(16)));
        assert_eq!(decode_scan_reply(&page, work, items), Err(CodecError::InvalidTag(page[0])));
        assert_eq!(decode_scan_count_reply(&count, work), Err(CodecError::InvalidTag(count[0])));
    }

    /// A reply whose items fill one chunk less its head, with an in-group
    /// `next`, is one chunk: the writer's gap is the head's bound.
    #[test]
    fn a_full_reply_with_an_in_group_next_is_one_chunk() {
        let mut out = Vec::new();
        let allowance = REPLY_CHUNK_BYTES_MAX - SCAN_REPLY_HEAD_BYTES_MAX;
        let mut writer = ScanReplyWriter::begin(&mut out, allowance);
        let stored = allowance - page_item_len(0, 5, Some(0)) - 2;
        writer
            .inline_item(b"doc:1", stored, |out| {
                out.resize(out.len() + stored, b'x');
                Ok::<(), ()>(())
            })
            .unwrap();
        let start = writer.finish(ScanEnd::Budget, Some(IN_GROUP)).unwrap();
        assert!(out.len() <= REPLY_CHUNK_BYTES_MAX, "one chunk");
        let reply = decode_scan_reply(&out[start..], nz(2_048), nz(1)).unwrap();
        assert_eq!(reply.next, Some(IN_GROUP));
        assert_eq!(reply.body.len(), 1);
    }

    /// Each seed reaches its path: the legs through `decode`, the replies
    /// through the fuzz target's fifth arm (`work`, `items`, the reply).
    #[test]
    fn the_scan_seeds_reach_the_accepted_path_and_each_refusal() {
        macro_rules! seed {
            ($name:literal) => {
                include_bytes!(concat!("../../fuzz/seeds/fabric_codec/", $name)).as_slice()
            };
        }
        assert!(decode(seed!("scan_leg")).is_ok());
        assert!(decode(seed!("scan_leg_in_group")).is_ok());
        assert_eq!(decode(seed!("scan_leg_work_zero")), Err(CodecError::ScanWorkZero));
        let arm = |bytes: &[u8]| -> Result<(), CodecError> {
            let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
            let work = nz(word(0));
            match NonZeroU32::new(word(4)) {
                Some(items) => decode_scan_reply(&bytes[8..], work, items).map(|_| ()),
                None => decode_scan_count_reply(&bytes[8..], work).map(|_| ()),
            }
        };
        for ok in [seed!("scan_reply"), seed!("scan_reply_count"), seed!("scan_reply_restart")] {
            assert_eq!(arm(ok), Ok(()));
        }
        let refused = [
            (seed!("scan_reply_instance_zero"), CodecError::ScanInstanceZero),
            (seed!("scan_reply_refused_carries"), CodecError::RefusedLegCarries),
            (seed!("scan_reply_open_no_next"), CodecError::OpenLegWithoutFrontier),
            (seed!("scan_reply_exhausted_next"), CodecError::ExhaustedWithPosition),
            (seed!("scan_reply_stub_crowded"), CodecError::StubNotAlone),
            (seed!("scan_reply_keyed"), CodecError::ScanItemKeyed),
            (seed!("scan_reply_off_budget"), CodecError::ScanOffBudget),
            (seed!("scan_reply_matched_over"), CodecError::MatchedOverExamined),
        ];
        for (bytes, error) in refused {
            assert_eq!(arm(bytes), Err(error));
        }
    }
}
