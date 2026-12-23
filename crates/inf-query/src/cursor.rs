//! The `INF.QL` cursor token (ADR-0142 D4, A2): one encoder, one decoder
//! and one bound. A token is opaque to the client: little-endian
//! fixed-width fields, a CRC32C trailer, and base64 text (RFC 4648 §4,
//! the standard alphabet, `=` padded), one text a token.
//!
//! ```text
//! header (24 B): magic u16 · version u8 (1) · variant u8 · cells u16 · reserved u16 (0)
//!                · ns_id u32 · statement_fp u64 · limit_remaining u32
//! variant 1  IndexMerge : index_id u32 · generation u64 · key_len u16 · key · pk_len u8 · pk
//! variant 2  IndexCount : the same fields · cell u16
//! variant 3  Scan       : run u64 · cell u16 · instance u64 · home u64 · epoch u64
//!                         · in_group u8 · stride u32 · slot u8
//! trailer    : crc32c u32 over everything before it
//! ```
//!
//! The decoder is a [`Cursor`]'s only constructor (parse, don't validate)
//! and pays its checks in this order: the text's length, base64, the
//! decoded length, the trailer, the frame (each a `BadCursor`), then the
//! live values (`StaleCursor`). A scan's token (variant 3, ADR-0241 D4.1)
//! is a table position or a cell's start, `instance`, `home` and
//! `in_group` 0; after its frame, another `run` or namespace id is
//! `ScanRestart`. Its `instance` and `stride` are judged at its leg, against
//! the live table, never here.
//!
//! `limit_remaining` is 0 for a statement without `LIMIT`, and else in
//! `1..=LIMIT`: one encoding a position.

#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use core::num::{NonZeroU16, NonZeroU32};

use inf_foundation::CellId;
use inf_store::{IndexId, IndexKeyType, MAX_KEY_LEN, NsId};

use crate::access::{Access, AccessStep, Projection, edge_len_ok};
use crate::limits::{QL_CURSOR_BYTES_MAX, QL_CURSOR_TEXT_MAX};

mod scan;

pub use scan::{ScanAt, ScanResume, ScanScope, decode_scan, encode_scan};

/// The token's first two bytes, `Q` `C` as a little-endian `u16`
/// (ADR-0142 A2.2): one byte tells a token from every engine format.
pub const CURSOR_MAGIC: u16 = 0x4351;
const VERSION: u8 = 1;
const VARIANT_INDEX_MERGE: u8 = 1;
const VARIANT_INDEX_COUNT: u8 = 2;
const VARIANT_SCAN: u8 = 3;
const HEADER_BYTES: usize = 24;
const TRAILER_BYTES: usize = 4;
/// The shortest frame read past the length check: a header and a trailer.
const FRAME_BYTES_MIN: usize = HEADER_BYTES + TRAILER_BYTES;
/// `statement_fp` is unkeyed (ADR-0142 D4): integrity against mixing
/// cursors, never authentication.
const STATEMENT_FP_SEED: u64 = 0;

/// The unkeyed fingerprint of a statement's text a token carries.
#[must_use]
pub fn statement_fp(statement: &[u8]) -> u64 {
    inf_foundation::hash64(statement, STATEMENT_FP_SEED)
}

/// Which page a token resumes: the statement's access kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorKind {
    /// A scatter page's resume bound `W` (ADR-0141 D4).
    IndexMerge,
    /// A `COUNT(*)` drain's position on its cell.
    IndexCount,
    /// A `.SCAN` drain's position, documents or `COUNT(*)` (variant 3).
    Scan,
}

/// What a token is checked against: the statement and the live catalog
/// and topology, as the coordinator holds them when the token arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorScope {
    pub statement_fp: u64,
    pub kind: CursorKind,
    pub key_type: IndexKeyType,
    pub ns: NsId,
    pub index: IndexId,
    pub generation: u64,
    /// The live cell count.
    pub cells: NonZeroU16,
    /// The statement's `LIMIT`.
    pub limit: Option<NonZeroU32>,
}

impl CursorScope {
    /// The scope of a compiled statement, or `None` for a step no token
    /// pages: a point, or a scan (whose token is not decoded yet).
    #[must_use]
    pub fn of_statement(statement: &[u8], access: &Access, cells: NonZeroU16) -> Option<Self> {
        let AccessStep::IndexRange { index, generation, key_type, .. } = access.step else {
            return None;
        };
        let kind = match access.projection {
            Projection::Documents => CursorKind::IndexMerge,
            Projection::Count => CursorKind::IndexCount,
        };
        Some(CursorScope {
            statement_fp: statement_fp(statement),
            kind,
            key_type,
            ns: access.ns,
            index,
            generation,
            cells,
            limit: access.limit.and_then(NonZeroU32::new),
        })
    }
}

/// A position and what resumes from it: the fields a token carries
/// besides its scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorResume<'a> {
    pub key: &'a [u8],
    pub pk: &'a [u8],
    /// `LIMIT` left; `None` exactly when the statement has none.
    pub limit_remaining: Option<NonZeroU32>,
    /// A count drain's cell; `None` exactly for a merge.
    pub cell: Option<CellId>,
}

/// A decoded token: the decoder is its only constructor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    key: Vec<u8>,
    pk: Vec<u8>,
    limit_remaining: Option<NonZeroU32>,
    cell: Option<CellId>,
}

impl Cursor {
    /// The position `(key, pk)` and what resumes from it.
    #[must_use]
    pub fn resume(&self) -> CursorResume<'_> {
        CursorResume {
            key: &self.key,
            pk: &self.pk,
            limit_remaining: self.limit_remaining,
            cell: self.cell,
        }
    }
}

/// How a token is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorRefusal {
    /// Not a token of this statement's format: nothing is read.
    BadCursor,
    /// A token of a topology, namespace or index binding that is no
    /// longer live.
    StaleCursor,
    /// A scan token of another run or namespace id (ADR-0141 D5, A1.2): the
    /// cursor is void and the statement restarts from its start.
    ScanRestart,
}

/// A refused token and, for the crate's tests, the check that refused it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorError {
    refusal: CursorRefusal,
    cause: Cause,
}

impl CursorError {
    #[must_use]
    pub fn refusal(self) -> CursorRefusal {
        self.refusal
    }
}

/// The check that refused a token, in the decoder's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cause {
    TextTooLong,
    Base64,
    BytesTooShort,
    BytesTooLong,
    Trailer,
    Magic,
    Version,
    Variant,
    Reserved,
    Kind,
    Statement,
    Limit,
    Length,
    Key,
    Pk,
    Cell,
    Cells,
    Namespace,
    Index,
    Generation,
    InGroup,
    Slot,
    Start,
    Run,
}

impl Cause {
    fn bad(self) -> CursorError {
        CursorError { refusal: CursorRefusal::BadCursor, cause: self }
    }

    fn stale(self) -> CursorError {
        CursorError { refusal: CursorRefusal::StaleCursor, cause: self }
    }

    fn restart(self) -> CursorError {
        CursorError { refusal: CursorRefusal::ScanRestart, cause: self }
    }
}

/// A token's text as [`encode`] wrote it, the encoder's twin of
/// [`Cursor`]: `encode` is its only constructor, so a page writes no other
/// text as its cursor, and its length is at most `QL_CURSOR_TEXT_MAX`
/// characters by construction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

/// A position the format cannot carry: a writer that could emit it would
/// emit what the reader refuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unencodable;

/// The token of `resume` under `scope`.
///
/// # Errors
/// [`Unencodable`] when a field is outside what the decoder accepts: a
/// key or pk of a length the format refuses, a `LIMIT` left of another
/// statement's shape, a cell for a merge or none for a count, or a cell
/// past the live count.
pub fn encode(scope: &CursorScope, resume: &CursorResume<'_>) -> Result<Token, Unencodable> {
    if field_cause(scope, resume, scope.cells.get()).is_some() {
        return Err(Unencodable);
    }
    let key_len = u16::try_from(resume.key.len()).map_err(|_| Unencodable)?;
    let pk_len = u8::try_from(resume.pk.len()).map_err(|_| Unencodable)?;
    let mut bytes = Vec::with_capacity(QL_CURSOR_BYTES_MAX);
    bytes.extend_from_slice(&magic_bytes());
    bytes.push(VERSION);
    bytes.push(variant_of(scope.kind));
    bytes.extend_from_slice(&scope.cells.get().to_le_bytes());
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.extend_from_slice(&scope.ns.0.to_le_bytes());
    bytes.extend_from_slice(&scope.statement_fp.to_le_bytes());
    bytes.extend_from_slice(&resume.limit_remaining.map_or(0, NonZeroU32::get).to_le_bytes());
    bytes.extend_from_slice(&scope.index.0.to_le_bytes());
    bytes.extend_from_slice(&scope.generation.to_le_bytes());
    bytes.extend_from_slice(&key_len.to_le_bytes());
    bytes.extend_from_slice(resume.key);
    bytes.push(pk_len);
    bytes.extend_from_slice(resume.pk);
    if let Some(cell) = resume.cell {
        bytes.extend_from_slice(&cell.0.to_le_bytes());
    }
    Ok(seal(bytes))
}

/// The cursor `text` names under `scope`, checked in the module's order.
///
/// # Errors
/// [`CursorRefusal::BadCursor`] for text that is not a token of this
/// statement's format; [`CursorRefusal::StaleCursor`] for one whose cell
/// count, namespace, index or generation is not the live one.
pub fn decode(text: &[u8], scope: &CursorScope) -> Result<Cursor, CursorError> {
    let bytes = unseal(text)?;
    let (frame, _) = bytes.split_last_chunk::<TRAILER_BYTES>().ok_or(Cause::BytesTooShort.bad())?;
    let token = parse_frame(frame, scope).map_err(Cause::bad)?;
    live_cause(&token, scope).map_or(Ok(()), |cause| Err(cause.stale()))?;
    // The plant: the pair's key alone is read back, so the documents under it
    // are repeated or lost by where no document's reference sorts.
    let pk: &[u8] = if cfg!(inf_canary_ql_cursor_key_alone) { &[] } else { token.pk };
    Ok(Cursor {
        key: token.key.to_vec(),
        pk: pk.to_vec(),
        limit_remaining: token.limit_remaining,
        cell: token.cell,
    })
}

/// A token's bytes from its text, its trailer checked: the text's length,
/// base64, the decoded length and the trailer, each a `BadCursor`, in that
/// order. The trailer's 4 bytes end the answer.
fn unseal(text: &[u8]) -> Result<Vec<u8>, CursorError> {
    if text.len() > QL_CURSOR_TEXT_MAX {
        return Err(Cause::TextTooLong.bad());
    }
    // The longest text the length check admits decodes to at most this,
    // so no admitted text reallocates, a refused one included.
    let mut bytes = Vec::with_capacity(QL_CURSOR_TEXT_MAX / 4 * 3);
    base64_decode(text, &mut bytes).map_err(|NotBase64| Cause::Base64.bad())?;
    if bytes.len() < FRAME_BYTES_MIN {
        return Err(Cause::BytesTooShort.bad());
    }
    if bytes.len() > QL_CURSOR_BYTES_MAX {
        return Err(Cause::BytesTooLong.bad());
    }
    let Some((frame, trailer)) = bytes.split_last_chunk::<TRAILER_BYTES>() else {
        return Err(Cause::BytesTooShort.bad());
    };
    if u32::from_le_bytes(*trailer) != trailer_of(frame) {
        return Err(Cause::Trailer.bad());
    }
    Ok(bytes)
}

/// A frame's trailer appended and its text written: the one sealing step of
/// every variant's encoder.
fn seal(mut bytes: Vec<u8>) -> Token {
    let trailer = trailer_of(&bytes);
    bytes.extend_from_slice(&trailer.to_le_bytes());
    debug_assert!(bytes.len() <= QL_CURSOR_BYTES_MAX, "the writer's bound is the reader's");
    let mut text = String::with_capacity(QL_CURSOR_TEXT_MAX);
    base64_encode(&bytes, &mut text);
    debug_assert!(text.len() <= QL_CURSOR_TEXT_MAX, "a token's text is in the reader's bound");
    Token(text)
}

/// A frame's fields, read but not yet compared with the live values.
struct FrameFields<'a> {
    cells: u16,
    ns: u32,
    index: u32,
    generation: u64,
    key: &'a [u8],
    pk: &'a [u8],
    limit_remaining: Option<NonZeroU32>,
    cell: Option<CellId>,
}

/// The frame's checks, each a `BadCursor`: what the token says of itself
/// and of its statement.
fn parse_frame<'a>(frame: &'a [u8], scope: &CursorScope) -> Result<FrameFields<'a>, Cause> {
    let mut at = Reader { rest: frame };
    if at.array()? != magic_bytes() {
        return Err(Cause::Magic);
    }
    if at.u8()? != VERSION {
        return Err(Cause::Version);
    }
    let kind = match at.u8()? {
        VARIANT_INDEX_MERGE => CursorKind::IndexMerge,
        VARIANT_INDEX_COUNT => CursorKind::IndexCount,
        VARIANT_SCAN => CursorKind::Scan,
        _ => return Err(Cause::Variant),
    };
    let cells = at.u16()?;
    if at.u16()? != 0 {
        return Err(Cause::Reserved);
    }
    if kind != scope.kind {
        return Err(Cause::Kind);
    }
    let ns = at.u32()?;
    if at.u64()? != scope.statement_fp {
        return Err(Cause::Statement);
    }
    let limit_remaining = NonZeroU32::new(at.u32()?);
    let index = at.u32()?;
    let generation = at.u64()?;
    let key_len = usize::from(at.u16()?);
    let key = at.take(key_len)?;
    let pk_len = usize::from(at.u8()?);
    let pk = at.take(pk_len)?;
    let cell = match kind {
        CursorKind::IndexMerge => None,
        CursorKind::IndexCount => Some(at.u16()?),
        // The kind equals the scope's, an index statement's.
        CursorKind::Scan => return Err(Cause::Kind),
    };
    if !at.rest.is_empty() {
        return Err(Cause::Length);
    }
    let cell = cell.map(CellId);
    // The cell against the token's own count: the live count is a value
    // checked after the frame (ADR-0142 A2.3).
    let resume = CursorResume { key, pk, limit_remaining, cell };
    if let Some(cause) = field_cause(scope, &resume, cells) {
        return Err(cause);
    }
    Ok(FrameFields { cells, ns, index, generation, key, pk, limit_remaining, cell })
}

/// The rules a position's fields obey under its scope, the encoder's and
/// the decoder's one copy. A count's cell is below `cells`: the live count
/// for the encoder, the token's own for the decoder.
fn field_cause(scope: &CursorScope, resume: &CursorResume<'_>, cells: u16) -> Option<Cause> {
    let limit_ok = match (scope.limit, resume.limit_remaining) {
        (None, None) => true,
        (Some(limit), Some(left)) => left <= limit,
        (None, Some(_)) | (Some(_), None) => false,
    };
    if !limit_ok {
        return Some(Cause::Limit);
    }
    if !edge_len_ok(resume.key.len(), scope.key_type) {
        return Some(Cause::Key);
    }
    if !(1..=MAX_KEY_LEN).contains(&resume.pk.len()) {
        return Some(Cause::Pk);
    }
    let cell_ok = match (scope.kind, resume.cell) {
        (CursorKind::IndexMerge, None) => true,
        (CursorKind::IndexCount, Some(cell)) => cell.0 < cells,
        (CursorKind::IndexMerge, Some(_))
        | (CursorKind::IndexCount, None)
        | (CursorKind::Scan, _) => false,
    };
    (!cell_ok).then_some(Cause::Cell)
}

/// The live values, each a `StaleCursor`. A token's cell is below its own
/// count, so once the count is the live one its `CellId` is a live cell.
fn live_cause(token: &FrameFields<'_>, scope: &CursorScope) -> Option<Cause> {
    if token.cells != scope.cells.get() {
        return Some(Cause::Cells);
    }
    if token.ns != scope.ns.0 {
        return Some(Cause::Namespace);
    }
    // The plant: the binding is not compared, so a cursor of a rebuilt or
    // re-created index pages under the live one.
    if cfg!(inf_canary_ql_cursor_binding_ignored) {
        return None;
    }
    if token.index != scope.index.0 {
        return Some(Cause::Index);
    }
    (token.generation != scope.generation).then_some(Cause::Generation)
}

fn variant_of(kind: CursorKind) -> u8 {
    match kind {
        CursorKind::IndexMerge => VARIANT_INDEX_MERGE,
        CursorKind::IndexCount => VARIANT_INDEX_COUNT,
        CursorKind::Scan => VARIANT_SCAN,
    }
}

/// A bounded reader over a frame: each field a typed refusal when the
/// frame ends first.
struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], Cause> {
        let (field, rest) = self.rest.split_at_checked(len).ok_or(Cause::Length)?;
        self.rest = rest;
        Ok(field)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Cause> {
        let (field, rest) = self.rest.split_first_chunk::<N>().ok_or(Cause::Length)?;
        self.rest = rest;
        Ok(*field)
    }

    fn u8(&mut self) -> Result<u8, Cause> {
        self.array().map(u8::from_le_bytes)
    }

    fn u16(&mut self) -> Result<u16, Cause> {
        self.array().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Result<u32, Cause> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Result<u64, Cause> {
        self.array().map(u64::from_le_bytes)
    }
}

/// The magic's bytes, little-endian as every field.
fn magic_bytes() -> [u8; 2] {
    // The plant: the magic big-endian, so a token begins `QC` backwards.
    if cfg!(inf_canary_cursor_magic_big_endian) {
        CURSOR_MAGIC.to_be_bytes()
    } else {
        CURSOR_MAGIC.to_le_bytes()
    }
}

/// The trailer over `[0, len − 4)`: the engine's one CRC32C (ADR-0142 A2.3).
fn trailer_of(frame: &[u8]) -> u32 {
    #[cfg(inf_canary_cursor_crc_ieee)]
    {
        planted_crc32_ieee(frame)
    }
    #[cfg(not(inf_canary_cursor_crc_ieee))]
    {
        inf_simd::crc32c(frame)
    }
}

/// The plant: the trailer as CRC-32 (IEEE, reflected 0xEDB8_8320).
#[cfg(inf_canary_cursor_crc_ieee)]
fn planted_crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// RFC 4648 §4's alphabet. The plant: §5's URL-safe one, `-_` for `+/`.
const ALPHABET: &[u8; 64] = if cfg!(inf_canary_cursor_url_alphabet) {
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
} else {
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
};
const PAD: u8 = b'=';
/// Not a letter of the alphabet.
const NO_SEXTET: u8 = 0xFF;
/// Each byte's sextet, or [`NO_SEXTET`].
const SEXTETS: [u8; 256] = sextets();

#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: `index` counts 0..64, the alphabet's length, and indexes a [u8; 256] by a byte"
)]
const fn sextets() -> [u8; 256] {
    let mut table = [NO_SEXTET; 256];
    let mut index = 0u8;
    while index < 64 {
        table[ALPHABET[index as usize] as usize] = index;
        index += 1;
    }
    table
}

fn sextet_char(sextet: u8) -> char {
    char::from(ALPHABET[usize::from(sextet & 0x3F)])
}

/// Appends `bytes` as base64 text: three bytes a quad, the last padded.
pub fn base64_encode(bytes: &[u8], out: &mut String) {
    for chunk in bytes.chunks(3) {
        let (b0, b1, b2) = match *chunk {
            [b0] => (b0, None, None),
            [b0, b1] => (b0, Some(b1), None),
            [b0, b1, b2, ..] => (b0, Some(b1), Some(b2)),
            [] => return,
        };
        let (c1, c2) = (b1.unwrap_or(0), b2.unwrap_or(0));
        out.push(sextet_char(b0 >> 2));
        out.push(sextet_char((b0 << 4) | (c1 >> 4)));
        out.push(b1.map_or(char::from(PAD), |_| sextet_char((c1 << 2) | (c2 >> 6))));
        out.push(b2.map_or(char::from(PAD), |_| sextet_char(c2)));
    }
}

/// Text that is not canonical base64.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotBase64;

/// Appends the bytes of canonical base64 `text`: a length a multiple of
/// four, letters of the alphabet, `=` only as a last quad's closing `=` or
/// `==`, and the pad bits zero, so an accepted text re-encodes to itself.
///
/// # Errors
/// [`NotBase64`] for any other text; `out` then holds a prefix to discard.
pub fn base64_decode(text: &[u8], out: &mut Vec<u8>) -> Result<(), NotBase64> {
    let quads = text.chunks_exact(4);
    if !quads.remainder().is_empty() {
        return Err(NotBase64);
    }
    let mut quads = quads.peekable();
    while let Some(quad) = quads.next() {
        let last = quads.peek().is_none();
        let &[q0, q1, q2, q3] = quad else { return Err(NotBase64) };
        let s0 = sextet(q0)?;
        let s1 = sextet(q1)?;
        out.push((s0 << 2) | (s1 >> 4));
        match (q2, q3) {
            (PAD, PAD) if last && s1 & 0x0F == 0 => return Ok(()),
            (_, PAD) if last => {
                let s2 = sextet(q2)?;
                if s2 & 0x03 != 0 {
                    return Err(NotBase64);
                }
                out.push((s1 << 4) | (s2 >> 2));
                return Ok(());
            }
            _ => {
                let s2 = sextet(q2)?;
                let s3 = sextet(q3)?;
                out.push((s1 << 4) | (s2 >> 2));
                out.push((s2 << 6) | s3);
            }
        }
    }
    Ok(())
}

fn sextet(letter: u8) -> Result<u8, NotBase64> {
    match SEXTETS[usize::from(letter)] {
        NO_SEXTET => Err(NotBase64),
        sextet => Ok(sextet),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::{QL_CURSOR_BYTES_MAX, QL_CURSOR_TEXT_MAX};
    use inf_store::ORDERED_KEY_MAX;
    use proptest::prelude::*;

    fn scope(kind: CursorKind, limit: Option<u32>) -> CursorScope {
        CursorScope {
            statement_fp: 0x00FF_EFFB,
            kind,
            key_type: IndexKeyType::Utf8,
            ns: NsId(7),
            index: IndexId(3),
            generation: 5,
            cells: NonZeroU16::new(8).unwrap(),
            limit: limit.and_then(NonZeroU32::new),
        }
    }

    fn merge_at<'a>(key: &'a [u8], pk: &'a [u8]) -> CursorResume<'a> {
        CursorResume { key, pk, limit_remaining: None, cell: None }
    }

    /// A frame's raw fields, written as the format lays them out whatever
    /// they hold, so each check behind the trailer can be reached.
    #[derive(Clone)]
    struct Raw {
        magic: [u8; 2],
        version: u8,
        variant: u8,
        cells: u16,
        reserved: u16,
        ns: u32,
        statement_fp: u64,
        limit_remaining: u32,
        index: u32,
        generation: u64,
        key_len: u16,
        key: Vec<u8>,
        pk_len: u8,
        pk: Vec<u8>,
        cell: Option<u16>,
    }

    fn raw_merge() -> Raw {
        Raw {
            magic: CURSOR_MAGIC.to_le_bytes(),
            version: 1,
            variant: 1,
            cells: 8,
            reserved: 0,
            ns: 7,
            statement_fp: 0x00FF_EFFB,
            limit_remaining: 0,
            index: 3,
            generation: 5,
            key_len: 1,
            key: b"b".to_vec(),
            pk_len: 2,
            pk: b"k:".to_vec(),
            cell: None,
        }
    }

    fn raw_count(cell: u16) -> Raw {
        Raw { variant: 2, cell: Some(cell), ..raw_merge() }
    }

    fn frame(raw: &Raw) -> Vec<u8> {
        let mut out = raw.magic.to_vec();
        out.extend([raw.version, raw.variant]);
        out.extend(raw.cells.to_le_bytes());
        out.extend(raw.reserved.to_le_bytes());
        out.extend(raw.ns.to_le_bytes());
        out.extend(raw.statement_fp.to_le_bytes());
        out.extend(raw.limit_remaining.to_le_bytes());
        out.extend(raw.index.to_le_bytes());
        out.extend(raw.generation.to_le_bytes());
        out.extend(raw.key_len.to_le_bytes());
        out.extend(&raw.key);
        out.push(raw.pk_len);
        out.extend(&raw.pk);
        if let Some(cell) = raw.cell {
            out.extend(cell.to_le_bytes());
        }
        out
    }

    /// `frame` with a valid trailer, as text.
    fn sealed(frame: &[u8]) -> String {
        let mut bytes = frame.to_vec();
        bytes.extend(inf_simd::crc32c(frame).to_le_bytes());
        let mut text = String::new();
        base64_encode(&bytes, &mut text);
        text
    }

    fn cause_of(text: &str, scope: &CursorScope) -> (CursorRefusal, Cause) {
        let error = decode(text.as_bytes(), scope).expect_err("refused");
        (error.refusal(), error.cause)
    }

    const KNOWN_BYTES: [u8; 46] = [
        0x51, 0x43, 0x01, 0x01, 0x08, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0xfb, 0xef, 0xff,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x05, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x62, 0x02, 0x6b, 0x3a, 0xa4, 0x16, 0x60,
        0x33,
    ];
    const KNOWN_TEXT: &str = "UUMBAQgAAAAHAAAA++//AAAAAAAAAAAAAwAAAAUAAAAAAAAAAQBiAms6pBZgMw==";

    /// The known answer (ADR-0142 A2.5): 46 bytes (≡ 1 mod 3, so `==`),
    /// `statement_fp`'s first bytes 0xFB 0xEF 0xFF at offset 12 (`++//`).
    /// A trailer as CRC-32, the magic big-endian or the URL-safe alphabet
    /// each changes the text.
    #[test]
    fn a_known_token_is_its_bytes_and_its_text() {
        let scope = scope(CursorKind::IndexMerge, None);
        let text = encode(&scope, &merge_at(b"b", b"k:")).unwrap();
        assert_eq!(text.as_str(), KNOWN_TEXT, "the known token's text");
        let mut bytes = Vec::new();
        base64_decode(text.as_bytes(), &mut bytes).unwrap();
        assert_eq!(bytes, KNOWN_BYTES, "the known token's bytes");
        let cursor = decode(KNOWN_TEXT.as_bytes(), &scope).unwrap();
        assert_eq!(cursor.resume(), merge_at(b"b", b"k:"));
    }

    #[test]
    fn every_kind_limit_and_generation_round_trips() {
        let generations = [0, u64::from(u32::MAX) - 1, u64::from(u32::MAX), 1 << 32, u64::MAX];
        for generation in generations {
            for limit in [None, Some(1), Some(u32::MAX)] {
                let mut merge = scope(CursorKind::IndexMerge, limit);
                merge.generation = generation;
                let left = limit.and_then(NonZeroU32::new);
                let resume = CursorResume { limit_remaining: left, ..merge_at(b"k", b"p") };
                let text = encode(&merge, &resume).unwrap();
                assert_eq!(decode(text.as_bytes(), &merge).unwrap().resume(), resume);
            }
            let mut count = scope(CursorKind::IndexCount, None);
            count.generation = generation;
            count.key_type = IndexKeyType::I64;
            let resume = CursorResume { cell: Some(CellId(7)), ..merge_at(&[9; 8], b"p") };
            let text = encode(&count, &resume).unwrap();
            assert_eq!(decode(text.as_bytes(), &count).unwrap().resume(), resume);
        }
    }

    /// The bound: the longest token is exactly `QL_CURSOR_BYTES_MAX` bytes
    /// and `QL_CURSOR_TEXT_MAX` characters; one more of either is refused
    /// by its own check, before the trailer.
    #[test]
    fn the_longest_token_is_the_bound_and_one_more_is_refused() {
        let scope = scope(CursorKind::IndexCount, None);
        let key = vec![b'k'; ORDERED_KEY_MAX];
        let pk = vec![b'p'; MAX_KEY_LEN];
        let resume = CursorResume { cell: Some(CellId(7)), ..merge_at(&key, &pk) };
        let text = encode(&scope, &resume).unwrap();
        assert_eq!(text.as_str().len(), QL_CURSOR_TEXT_MAX);
        let mut bytes = Vec::new();
        base64_decode(text.as_bytes(), &mut bytes).unwrap();
        assert_eq!(bytes.len(), QL_CURSOR_BYTES_MAX);
        assert_eq!(decode(text.as_bytes(), &scope).unwrap().resume(), resume);

        let long = format!("{}AAAA", text.as_str());
        assert_eq!(long.len(), QL_CURSOR_TEXT_MAX + 4);
        assert_eq!(cause_of(&long, &scope), (CursorRefusal::BadCursor, Cause::TextTooLong));
        let mut over = String::new();
        base64_encode(&vec![0; QL_CURSOR_BYTES_MAX + 1], &mut over);
        assert_eq!(over.len(), QL_CURSOR_TEXT_MAX);
        assert_eq!(cause_of(&over, &scope), (CursorRefusal::BadCursor, Cause::BytesTooLong));
        let mut short = String::new();
        base64_encode(&[0; 27], &mut short);
        assert_eq!(cause_of(&short, &scope), (CursorRefusal::BadCursor, Cause::BytesTooShort));
    }

    /// The trailer is paid before the frame: a bad magic under a bad CRC
    /// is the CRC's refusal.
    #[test]
    fn the_trailer_is_checked_before_the_frame() {
        let scope = scope(CursorKind::IndexMerge, None);
        let mut bytes = KNOWN_BYTES.to_vec();
        bytes[0] = b'X';
        let mut text = String::new();
        base64_encode(&bytes, &mut text);
        assert_eq!(cause_of(&text, &scope), (CursorRefusal::BadCursor, Cause::Trailer));
    }

    /// The hostile frames, each sealed with a valid trailer so the check
    /// behind it is the one that answers.
    #[test]
    fn each_hostile_frame_is_a_bad_cursor_by_its_own_check() {
        let merge = scope(CursorKind::IndexMerge, None);
        let count = scope(CursorKind::IndexCount, None);
        let limited = scope(CursorKind::IndexMerge, Some(10));
        let mut fixed = merge;
        fixed.key_type = IndexKeyType::I64;
        let base = raw_merge();
        let mut cases: Vec<(Raw, &CursorScope, Cause)> = vec![
            (Raw { magic: [0x43, 0x51], ..base.clone() }, &merge, Cause::Magic),
            (Raw { version: 2, ..base.clone() }, &merge, Cause::Version),
            (Raw { variant: 3, ..base.clone() }, &merge, Cause::Kind),
            (Raw { variant: 4, ..base.clone() }, &merge, Cause::Variant),
            (Raw { variant: 0, ..base.clone() }, &merge, Cause::Variant),
            (Raw { reserved: 1, ..base.clone() }, &merge, Cause::Reserved),
            (raw_count(0), &merge, Cause::Kind),
            (base.clone(), &count, Cause::Kind),
            (Raw { statement_fp: 1, ..base.clone() }, &merge, Cause::Statement),
            (Raw { limit_remaining: 1, ..base.clone() }, &merge, Cause::Limit),
            (Raw { limit_remaining: 0, ..base.clone() }, &limited, Cause::Limit),
            (Raw { limit_remaining: 11, ..base.clone() }, &limited, Cause::Limit),
            (Raw { key_len: 0, key: vec![], ..base.clone() }, &merge, Cause::Key),
            (Raw { key_len: 1025, key: vec![b'k'; 1025], ..base.clone() }, &merge, Cause::Key),
            (Raw { key_len: 7, key: vec![1; 7], ..base.clone() }, &fixed, Cause::Key),
            (Raw { key_len: 9, key: vec![1; 9], ..base.clone() }, &fixed, Cause::Key),
            (Raw { pk_len: 0, pk: vec![], ..base.clone() }, &merge, Cause::Pk),
            (Raw { pk_len: 255, pk: vec![b'p'; 256], ..base.clone() }, &merge, Cause::Length),
            (Raw { key_len: 2, ..base.clone() }, &merge, Cause::Length),
            (raw_count(8), &count, Cause::Cell),
            (raw_count(9), &count, Cause::Cell),
            (raw_count(u16::MAX), &count, Cause::Cell),
        ];
        let mut truncated = frame(&base);
        truncated.pop();
        let text = sealed(&truncated);
        assert_eq!(cause_of(&text, &merge), (CursorRefusal::BadCursor, Cause::Length));
        for (raw, scope, cause) in cases.drain(..) {
            let text = sealed(&frame(&raw));
            assert_eq!(cause_of(&text, scope), (CursorRefusal::BadCursor, cause), "{cause:?}");
        }
    }

    /// The live values answer `StaleCursor`, after the frame: a cell below
    /// its own count but past the live one is the count's staleness.
    #[test]
    fn a_value_no_longer_live_is_a_stale_cursor() {
        let merge = scope(CursorKind::IndexMerge, None);
        let count = scope(CursorKind::IndexCount, None);
        let base = raw_merge();
        let g = 5u64 + (1 << 32);
        let cases: Vec<(Raw, &CursorScope, Cause)> = vec![
            (Raw { cells: 9, ..base.clone() }, &merge, Cause::Cells),
            (Raw { cells: 16, ..raw_count(12) }, &count, Cause::Cells),
            (Raw { ns: 8, ..base.clone() }, &merge, Cause::Namespace),
            (Raw { index: 4, ..base.clone() }, &merge, Cause::Index),
            (Raw { generation: g, ..base.clone() }, &merge, Cause::Generation),
            (Raw { generation: u64::MAX, ..base.clone() }, &merge, Cause::Generation),
        ];
        for (raw, scope, cause) in cases {
            let text = sealed(&frame(&raw));
            assert_eq!(cause_of(&text, scope), (CursorRefusal::StaleCursor, cause), "{cause:?}");
        }
    }

    /// Two faults at once (ADR-0142 A2.3): the frame's check answers before
    /// the live values', so another statement's token, a count token on a
    /// merge or a `LIMIT` left that pairs with no statement is `BadCursor`
    /// with a stale generation as well, never `StaleCursor`.
    #[test]
    fn a_frame_fault_beside_a_stale_value_is_a_bad_cursor() {
        let merge = scope(CursorKind::IndexMerge, None);
        let stale = 5u64 + (1 << 32);
        let base = Raw { generation: stale, ..raw_merge() };
        let cases: Vec<(Raw, Cause)> = vec![
            (Raw { statement_fp: 1, ..base.clone() }, Cause::Statement),
            (Raw { generation: stale, ..raw_count(0) }, Cause::Kind),
            (Raw { limit_remaining: 1, ..base.clone() }, Cause::Limit),
            (Raw { statement_fp: 1, ns: 8, index: 4, ..base.clone() }, Cause::Statement),
        ];
        for (raw, cause) in cases {
            let text = sealed(&frame(&raw));
            assert_eq!(cause_of(&text, &merge), (CursorRefusal::BadCursor, cause), "{cause:?}");
        }
        let text = sealed(&frame(&base));
        assert_eq!(cause_of(&text, &merge), (CursorRefusal::StaleCursor, Cause::Generation));
    }

    #[test]
    fn the_encoder_refuses_what_the_decoder_would() {
        let merge = scope(CursorKind::IndexMerge, Some(10));
        let count = scope(CursorKind::IndexCount, None);
        let over = NonZeroU32::new(11);
        let rows = [
            (merge, CursorResume { limit_remaining: over, ..merge_at(b"k", b"p") }),
            (merge, merge_at(b"k", b"p")),
            (merge, CursorResume { limit_remaining: NonZeroU32::new(1), ..merge_at(b"", b"p") }),
            (count, merge_at(b"k", b"p")),
            (count, CursorResume { cell: Some(CellId(8)), ..merge_at(b"k", b"p") }),
        ];
        for (scope, resume) in rows {
            assert_eq!(encode(&scope, &resume), Err(Unencodable), "{resume:?}");
        }
    }

    fn b64(bytes: &[u8]) -> String {
        let mut text = String::new();
        base64_encode(bytes, &mut text);
        text
    }

    fn unb64(text: &str) -> Result<Vec<u8>, NotBase64> {
        let mut out = Vec::new();
        base64_decode(text.as_bytes(), &mut out).map(|()| out)
    }

    #[test]
    fn base64_refuses_every_other_spelling_of_a_text() {
        assert_eq!(b64(&[0xFB, 0xEF, 0xFF]), "++//");
        assert_eq!(unb64("--__"), Err(NotBase64), "URL-safe letters");
        assert_eq!(unb64("QQ=="), Ok(vec![b'A']));
        assert_eq!(unb64("QR=="), Err(NotBase64), "a pad bit set");
        assert_eq!(unb64("QUI="), Ok(vec![b'A', b'B']));
        assert_eq!(unb64("QUJ="), Err(NotBase64), "a pad bit set");
        assert_eq!(unb64("QQ"), Err(NotBase64), "the `==` dropped");
        assert_eq!(unb64("QQ=A"), Err(NotBase64), "an `=` inside");
        assert_eq!(unb64("QQ==QUJD"), Err(NotBase64), "padding before the last quad");
        assert_eq!(unb64("Q==="), Err(NotBase64));
        assert_eq!(unb64(""), Ok(vec![]));
    }

    proptest! {
        #[test]
        fn base64_round_trips_and_an_accepted_text_is_its_bytes_encoding(
            bytes in proptest::collection::vec(any::<u8>(), 0..64),
            text in "[A-Za-z0-9+/=_-]{0,16}",
        ) {
            prop_assert_eq!(unb64(&b64(&bytes)), Ok(bytes));
            if let Ok(decoded) = unb64(&text) {
                prop_assert_eq!(b64(&decoded), text);
            }
        }
    }
}
