//! A `.SCAN` drain's token, variant 3 (ADR-0241 D4.1, D4.2): after the
//! header, `run u64 · cell u16 · instance u64 · home u64 · epoch u64 ·
//! in_group u8 · stride u32 · slot u8`, 40 bytes. It names a table position
//! on its cell, or the cell's start: `instance`, `home` and `in_group` 0,
//! which no table issues, since no stamp is 0.
//!
//! The frame's checks are `BadCursor`: a `slot` past a group, `in_group`
//! other than 0 or 1, a boundary with a `stride`, `slot` or `epoch`, and a
//! start with a `home` or `in_group`. Then `run` and the namespace id are
//! `ScanRestart`, the cell count `StaleCursor`. The `instance` and the
//! `stride` against the live table are its leg's (ADR-0241 D4.1).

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

use core::num::{NonZeroU16, NonZeroU32, NonZeroU64};

use inf_foundation::CellId;
use inf_store::NsId;
use inf_store::limits::INDEX_GROUP_SLOTS;

use super::{
    Cause, CursorError, CursorKind, Reader, Token, Unencodable, VARIANT_SCAN, VERSION, magic_bytes,
    seal, unseal,
};
use crate::limits::QL_CURSOR_BYTES_MAX;

/// Variant 3's body: run, cell, instance, home, epoch, in_group, stride, slot.
const SCAN_BODY_BYTES: usize = 8 + 2 + 8 + 8 + 8 + 1 + 4 + 1;
const _: () = assert!(
    super::HEADER_BYTES + SCAN_BODY_BYTES + super::TRAILER_BYTES <= QL_CURSOR_BYTES_MAX,
    "a scan token is within the cursor's bound"
);

/// What a scan token is checked against: the statement and the node's run,
/// namespace and cell count as the coordinator holds them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanScope {
    pub statement_fp: u64,
    pub ns: NsId,
    /// The first word of the node's run id (ADR-0231 D5).
    pub run: u64,
    pub cells: NonZeroU16,
    pub limit: Option<NonZeroU32>,
}

/// Where on its cell a scan drain resumes: the cell's start, or a position
/// issued by a table, whose stamp is never 0 (parse, don't validate).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanAt {
    /// The cell's table from its first home group, no position.
    CellStart,
    /// Before a home group, nothing of it walked.
    Boundary { instance: NonZeroU64, home: u64 },
    /// Inside a home's chain, at the epoch it was cut under.
    InGroup { instance: NonZeroU64, home: u64, epoch: u64, stride: u32, slot: u8 },
}

/// A scan drain's resume: its cell, its place there, and its `LIMIT` left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanResume {
    pub cell: CellId,
    pub at: ScanAt,
    /// `None` exactly when the statement has no `LIMIT`.
    pub limit_remaining: Option<NonZeroU32>,
}

/// The raw fields of variant 3's body, before its shape is judged.
struct ScanFields {
    run: u64,
    cell: u16,
    instance: u64,
    home: u64,
    epoch: u64,
    in_group: u8,
    stride: u32,
    slot: u8,
}

/// The token of `resume` under `scope`.
///
/// # Errors
/// [`Unencodable`]: a `LIMIT` left of another statement's shape, a cell past
/// the live count, or a slot past a group.
pub fn encode_scan(scope: &ScanScope, resume: &ScanResume) -> Result<Token, Unencodable> {
    let fields = fields_of(scope.run, resume);
    if shape_cause(scope, resume.limit_remaining, &fields, scope.cells.get()).is_some() {
        return Err(Unencodable);
    }
    let mut bytes = Vec::with_capacity(QL_CURSOR_BYTES_MAX);
    bytes.extend_from_slice(&magic_bytes());
    bytes.push(VERSION);
    bytes.push(VARIANT_SCAN);
    bytes.extend_from_slice(&scope.cells.get().to_le_bytes());
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.extend_from_slice(&scope.ns.0.to_le_bytes());
    bytes.extend_from_slice(&scope.statement_fp.to_le_bytes());
    bytes.extend_from_slice(&resume.limit_remaining.map_or(0, NonZeroU32::get).to_le_bytes());
    bytes.extend_from_slice(&fields.run.to_le_bytes());
    bytes.extend_from_slice(&fields.cell.to_le_bytes());
    bytes.extend_from_slice(&fields.instance.to_le_bytes());
    bytes.extend_from_slice(&fields.home.to_le_bytes());
    bytes.extend_from_slice(&fields.epoch.to_le_bytes());
    bytes.push(fields.in_group);
    bytes.extend_from_slice(&fields.stride.to_le_bytes());
    bytes.push(fields.slot);
    Ok(seal(bytes))
}

/// The scan drain's resume `text` names under `scope`, checked in the
/// module's order.
///
/// # Errors
/// `BadCursor` for text that is not a scan token of this statement's shape;
/// `ScanRestart` for another run or namespace id; `StaleCursor` for another
/// cell count.
pub fn decode_scan(text: &[u8], scope: &ScanScope) -> Result<ScanResume, CursorError> {
    let bytes = unseal(text)?;
    let (frame, _) =
        bytes.split_last_chunk::<{ super::TRAILER_BYTES }>().ok_or(Cause::BytesTooShort.bad())?;
    let (cells, ns, resume, run) = parse_scan_frame(frame, scope).map_err(Cause::bad)?;
    // The plant: a token of another boot of the node is honoured.
    if run != scope.run && !cfg!(inf_canary_ql_scan_run_ignored) {
        return Err(Cause::Run.restart());
    }
    if cells != scope.cells.get() {
        return Err(Cause::Cells.stale());
    }
    if ns != scope.ns.0 {
        return Err(Cause::Namespace.restart());
    }
    Ok(resume)
}

fn parse_scan_frame(frame: &[u8], scope: &ScanScope) -> Result<(u16, u32, ScanResume, u64), Cause> {
    let mut at = Reader { rest: frame };
    if at.array()? != magic_bytes() {
        return Err(Cause::Magic);
    }
    if at.u8()? != VERSION {
        return Err(Cause::Version);
    }
    let kind = match at.u8()? {
        super::VARIANT_INDEX_MERGE => CursorKind::IndexMerge,
        super::VARIANT_INDEX_COUNT => CursorKind::IndexCount,
        VARIANT_SCAN => CursorKind::Scan,
        _ => return Err(Cause::Variant),
    };
    let cells = at.u16()?;
    if at.u16()? != 0 {
        return Err(Cause::Reserved);
    }
    if kind != CursorKind::Scan {
        return Err(Cause::Kind);
    }
    let ns = at.u32()?;
    if at.u64()? != scope.statement_fp {
        return Err(Cause::Statement);
    }
    let limit_remaining = NonZeroU32::new(at.u32()?);
    let fields = ScanFields {
        run: at.u64()?,
        cell: at.u16()?,
        instance: at.u64()?,
        home: at.u64()?,
        epoch: at.u64()?,
        in_group: at.u8()?,
        stride: at.u32()?,
        slot: at.u8()?,
    };
    if !at.rest.is_empty() {
        return Err(Cause::Length);
    }
    if let Some(cause) = shape_cause(scope, limit_remaining, &fields, cells) {
        return Err(cause);
    }
    let at = match (NonZeroU64::new(fields.instance), fields.in_group) {
        (None, _) => ScanAt::CellStart,
        (Some(instance), 0) => ScanAt::Boundary { instance, home: fields.home },
        (Some(instance), _) => ScanAt::InGroup {
            instance,
            home: fields.home,
            epoch: fields.epoch,
            stride: fields.stride,
            slot: fields.slot,
        },
    };
    let resume = ScanResume { cell: CellId(fields.cell), at, limit_remaining };
    Ok((cells, ns, resume, fields.run))
}

/// The rules variant 3's fields obey (ADR-0241 D4.1), the encoder's and the
/// decoder's one copy: a cell below `cells` (the live count for the
/// encoder, the token's own for the decoder), one encoding a position.
fn shape_cause(
    scope: &ScanScope,
    limit_remaining: Option<NonZeroU32>,
    fields: &ScanFields,
    cells: u16,
) -> Option<Cause> {
    let limit_ok = match (scope.limit, limit_remaining) {
        (None, None) => true,
        (Some(limit), Some(left)) => left <= limit,
        (None, Some(_)) | (Some(_), None) => false,
    };
    if !limit_ok {
        return Some(Cause::Limit);
    }
    if fields.cell >= cells {
        return Some(Cause::Cell);
    }
    if usize::from(fields.slot) >= INDEX_GROUP_SLOTS {
        return Some(Cause::Slot);
    }
    let boundary_zeroes = fields.stride == 0 && fields.slot == 0 && fields.epoch == 0;
    match fields.in_group {
        0 if !boundary_zeroes => return Some(Cause::InGroup),
        0 | 1 => {}
        _ => return Some(Cause::InGroup),
    }
    // A cell's start: no table issued it, so no home and no group.
    let start_ok = fields.home == 0 && fields.in_group == 0;
    (fields.instance == 0 && !start_ok).then_some(Cause::Start)
}

fn fields_of(run: u64, resume: &ScanResume) -> ScanFields {
    let cell = resume.cell.0;
    match resume.at {
        ScanAt::CellStart => ScanFields {
            run,
            cell,
            instance: 0,
            home: 0,
            epoch: 0,
            in_group: 0,
            stride: 0,
            slot: 0,
        },
        ScanAt::Boundary { instance, home } => ScanFields {
            run,
            cell,
            instance: instance.get(),
            home,
            epoch: 0,
            in_group: 0,
            stride: 0,
            slot: 0,
        },
        ScanAt::InGroup { instance, home, epoch, stride, slot } => ScanFields {
            run,
            cell,
            instance: instance.get(),
            home,
            epoch,
            in_group: 1,
            stride,
            slot,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor::CursorRefusal;

    fn scope() -> ScanScope {
        ScanScope {
            statement_fp: 0x5CA7,
            ns: NsId(7),
            run: 0xA11C_E000_0000_0001,
            cells: NonZeroU16::new(4).expect("cells"),
            limit: None,
        }
    }

    fn stamp(n: u64) -> NonZeroU64 {
        NonZeroU64::new(n).expect("a stamp")
    }

    fn resume(at: ScanAt) -> ScanResume {
        ScanResume { cell: CellId(2), at, limit_remaining: None }
    }

    /// The frame of `fields` under `scope`, sealed, whatever its shape.
    fn forged(fields: &ScanFields) -> Token {
        let s = scope();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&magic_bytes());
        bytes.push(VERSION);
        bytes.push(VARIANT_SCAN);
        bytes.extend_from_slice(&s.cells.get().to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&s.ns.0.to_le_bytes());
        bytes.extend_from_slice(&s.statement_fp.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&fields.run.to_le_bytes());
        bytes.extend_from_slice(&fields.cell.to_le_bytes());
        bytes.extend_from_slice(&fields.instance.to_le_bytes());
        bytes.extend_from_slice(&fields.home.to_le_bytes());
        bytes.extend_from_slice(&fields.epoch.to_le_bytes());
        bytes.push(fields.in_group);
        bytes.extend_from_slice(&fields.stride.to_le_bytes());
        bytes.push(fields.slot);
        seal(bytes)
    }

    fn start_fields() -> ScanFields {
        fields_of(scope().run, &resume(ScanAt::CellStart))
    }

    /// Variant 3 round-trips at a boundary, inside a group and at a cell's
    /// start (ADR-0241 D4.1), and a forged stride decodes: its leg judges it.
    #[test]
    fn a_scan_token_round_trips_at_each_shape() {
        let shapes = [
            ScanAt::CellStart,
            ScanAt::Boundary { instance: stamp(9), home: 1 << 40 },
            ScanAt::InGroup { instance: stamp(u64::MAX), home: 3, epoch: 5, stride: 2, slot: 15 },
            ScanAt::InGroup { instance: stamp(1), home: 0, epoch: 0, stride: u32::MAX, slot: 0 },
        ];
        for at in shapes {
            let token = encode_scan(&scope(), &resume(at)).expect("encodable");
            assert_eq!(decode_scan(token.as_bytes(), &scope()), Ok(resume(at)), "{at:?}");
        }
        let limited = ScanScope { limit: NonZeroU32::new(10), ..scope() };
        let left = ScanResume { limit_remaining: NonZeroU32::new(3), ..resume(ScanAt::CellStart) };
        let token = encode_scan(&limited, &left).expect("encodable");
        assert_eq!(decode_scan(token.as_bytes(), &limited), Ok(left));
    }

    /// Each shape no table issues is `BadCursor` by its own check: a start
    /// with a home or a group, a slot past a group, an `in_group` byte of 2,
    /// a boundary with a stride, slot or epoch, a cell past the count.
    #[test]
    fn each_hostile_scan_frame_is_a_bad_cursor_by_its_own_check() {
        let base = start_fields;
        let rows: [(ScanFields, Cause); 9] = [
            (ScanFields { home: 1, ..base() }, Cause::Start),
            (ScanFields { in_group: 1, ..base() }, Cause::Start),
            (ScanFields { instance: 4, slot: 16, in_group: 1, ..base() }, Cause::Slot),
            (ScanFields { instance: 4, in_group: 2, ..base() }, Cause::InGroup),
            (ScanFields { instance: 4, stride: 1, ..base() }, Cause::InGroup),
            (ScanFields { instance: 4, slot: 1, ..base() }, Cause::InGroup),
            (ScanFields { instance: 4, epoch: 1, ..base() }, Cause::InGroup),
            (ScanFields { epoch: 1, ..base() }, Cause::InGroup),
            (ScanFields { cell: 4, ..base() }, Cause::Cell),
        ];
        for (fields, cause) in rows {
            let token = forged(&fields);
            let error = decode_scan(token.as_bytes(), &scope()).expect_err("refused");
            assert_eq!(error.refusal(), CursorRefusal::BadCursor, "{cause:?}");
            assert_eq!(error.cause, cause);
        }
        let token = forged(&base());
        assert!(decode_scan(token.as_bytes(), &scope()).is_ok(), "the control: a start");
    }

    /// After the frame: another run or namespace id is `ScanRestart`, another
    /// cell count `StaleCursor` (ADR-0241 D4.5's order); an index token under
    /// a scan scope, and a scan token under an index scope, are `Kind`.
    #[test]
    fn a_scan_token_of_another_run_or_namespace_restarts() {
        let token = encode_scan(&scope(), &resume(ScanAt::CellStart)).expect("encodable");
        let other_run = ScanScope { run: scope().run + 1, ..scope() };
        let error = decode_scan(token.as_bytes(), &other_run).expect_err("refused");
        assert_eq!((error.refusal(), error.cause), (CursorRefusal::ScanRestart, Cause::Run));
        let other_ns = ScanScope { ns: NsId(8), ..scope() };
        let error = decode_scan(token.as_bytes(), &other_ns).expect_err("refused");
        assert_eq!((error.refusal(), error.cause), (CursorRefusal::ScanRestart, Cause::Namespace));
        let other_cells = ScanScope { cells: NonZeroU16::new(5).expect("cells"), ..scope() };
        let error = decode_scan(token.as_bytes(), &other_cells).expect_err("refused");
        assert_eq!((error.refusal(), error.cause), (CursorRefusal::StaleCursor, Cause::Cells));
        let other_statement = ScanScope { statement_fp: 1, ..scope() };
        let error = decode_scan(token.as_bytes(), &other_statement).expect_err("refused");
        assert_eq!(error.cause, Cause::Statement);
    }

    /// A start's shape, a slot or a cell past its bound is no token: the
    /// encoder refuses what the decoder would.
    #[test]
    fn the_scan_encoder_refuses_what_its_decoder_refuses() {
        let slot = ScanAt::InGroup { instance: stamp(1), home: 0, epoch: 0, stride: 0, slot: 16 };
        assert_eq!(encode_scan(&scope(), &resume(slot)), Err(Unencodable));
        let far = ScanResume { cell: CellId(4), ..resume(ScanAt::CellStart) };
        assert_eq!(encode_scan(&scope(), &far), Err(Unencodable));
        let unlimited =
            ScanResume { limit_remaining: NonZeroU32::new(1), ..resume(ScanAt::CellStart) };
        assert_eq!(encode_scan(&scope(), &unlimited), Err(Unencodable));
    }
}
