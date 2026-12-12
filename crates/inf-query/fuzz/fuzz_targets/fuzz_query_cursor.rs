//! `INF.QL` cursor decoder fuzz (ADR-0142 D4, A2.5; L9). The first byte
//! picks one of three arms: arbitrary text; arbitrary bytes given a valid
//! trailer, then base64, so the checks behind the CRC are reached; and
//! base64 alone. The first two draw the live cell count, the access kind
//! (an index merge, an index count, or a scan, variant 3), the key type,
//! the `LIMIT` and a matching or another statement's fingerprint from the
//! input. The oracle: no panic, and an accepted text re-encodes to itself.

#![no_main]

use core::num::{NonZeroU16, NonZeroU32};

use inf_query::cursor::{
    CursorKind, CursorScope, ScanScope, base64_decode, base64_encode, decode, decode_scan, encode,
    encode_scan,
};
use inf_store::{IndexId, IndexKeyType, NsId};
use libfuzzer_sys::fuzz_target;

/// The fingerprint the seeds' tokens carry.
const STATEMENT_FP: u64 = 0x00FF_EFFB;

fuzz_target!(|data: &[u8]| {
    let Some((&arm, rest)) = data.split_first() else { return };
    match arm % 3 {
        0 => {
            if let Some((scope, text)) = scope_of(rest) {
                accepted_re_encodes(text, &scope);
            }
        }
        1 => {
            if let Some((scope, frame)) = scope_of(rest) {
                let mut bytes = frame.to_vec();
                bytes.extend_from_slice(&inf_simd::crc32c(frame).to_le_bytes());
                let mut text = String::new();
                base64_encode(&bytes, &mut text);
                accepted_re_encodes(text.as_bytes(), &scope);
            }
        }
        _ => {
            let mut bytes = Vec::new();
            if base64_decode(rest, &mut bytes).is_ok() {
                let mut text = String::new();
                base64_encode(&bytes, &mut text);
                assert_eq!(text.as_bytes(), rest, "accepted base64 re-encodes to itself");
            }
        }
    }
});

/// The scope a token is decoded under: an index statement's, or a scan's.
enum Scope {
    Index(CursorScope),
    Scan(ScanScope),
}

/// The run the seeds' scan tokens carry.
const RUN: u64 = 0x0052_554E;

fn accepted_re_encodes(text: &[u8], scope: &Scope) {
    let again = match scope {
        Scope::Index(scope) => {
            let Ok(cursor) = decode(text, scope) else { return };
            encode(scope, &cursor.resume()).expect("an accepted token re-encodes")
        }
        Scope::Scan(scope) => {
            let Ok(resume) = decode_scan(text, scope) else { return };
            encode_scan(scope, &resume).expect("an accepted scan token re-encodes")
        }
    };
    assert_eq!(again.as_bytes(), text, "an accepted token re-encodes to itself");
}

/// A scope drawn from six bytes: the live cell count (1 to 65,535), then
/// flags for the kind, the key type, the fingerprint, the `LIMIT` and the
/// generation, then a `LIMIT` byte and another fingerprint's byte.
fn scope_of(data: &[u8]) -> Option<(Scope, &[u8])> {
    let (&[c0, c1, flags, limit, other_fp, _], rest) = data.split_first_chunk::<6>()?;
    let cells = NonZeroU16::new(u16::from_le_bytes([c0, c1]))?;
    let statement_fp = if flags & 4 == 0 { STATEMENT_FP } else { u64::from(other_fp) };
    if flags & 32 != 0 {
        let limit = if flags & 8 != 0 { NonZeroU32::new(u32::from(limit) + 1) } else { None };
        let run = if flags & 16 == 0 { RUN } else { RUN + 1 };
        let scope = ScanScope { statement_fp, ns: NsId(7), run, cells, limit };
        return Some((Scope::Scan(scope), rest));
    }
    let kind = if flags & 1 == 0 { CursorKind::IndexMerge } else { CursorKind::IndexCount };
    let key_type = if flags & 2 == 0 { IndexKeyType::Utf8 } else { IndexKeyType::I64 };
    let limit = match kind {
        CursorKind::IndexMerge if flags & 8 != 0 => NonZeroU32::new(u32::from(limit) + 1),
        CursorKind::IndexMerge | CursorKind::IndexCount | CursorKind::Scan => None,
    };
    let generation = if flags & 16 == 0 { 5 } else { 5 + (1 << 32) };
    let scope = CursorScope {
        statement_fp,
        kind,
        key_type,
        ns: NsId(7),
        index: IndexId(3),
        generation,
        cells,
        limit,
    };
    Some((Scope::Index(scope), rest))
}
