//! CRC32C (Castagnoli, reflected polynomial `0x82F63B78`) — the checksum of
//! the log spine's batch frames (milestone M2-S01, master plan §8.1) and,
//! later, `.ick` checkpoint sections and the MANIFEST.
//!
//! Three implementations, one contract:
//! - x86-64: the SSE4.2 `crc32` instruction over 8-byte words, behind cached
//!   runtime detection (same dispatch pattern as `crlf.rs`). The instruction
//!   takes three cycles and one can start each cycle, so from
//!   [`STREAMS_BYTES_MIN`] bytes on three streams run side by side and a
//!   carry-less multiply (PCLMULQDQ) joins them.
//! - aarch64: the ARMv8 CRC extension (`__crc32cd`), behind the same
//!   cached runtime detection.
//! - portable: slicing-by-8 with const-built tables — the sim/dev tier and
//!   the property-test oracle for both hardware paths.
//!
//! The streaming form ([`crc32c_update`]) is the primitive: frames are
//! checksummed header+body in place, and later consumers (checkpoint
//! sections) stream. `crc32c(data) == crc32c_update(0, data)`.

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use std::sync::atomic::{AtomicU8, Ordering};

/// CRC32C of `data` (state-in/state-out convention: `crc32c_update(0, data)`).
///
/// Check value: `crc32c(b"123456789") == 0xE306_9283` (iSCSI/RFC 3720).
#[inline]
#[must_use]
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c_update(0, data)
}

/// Streaming CRC32C: extend `crc` (the finalized CRC of the bytes so far;
/// `0` for an empty prefix) with `data`. Splitting the input at any byte
/// boundary yields the same result as one shot.
#[inline]
#[must_use]
pub fn crc32c_update(crc: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        let level = x86_level();
        if level == PROBE_STREAMS && data.len() >= STREAMS_BYTES_MIN {
            // SAFETY: `crc32c_streams` requires SSE4.2 and PCLMULQDQ, both
            // proven present by the cached `is_x86_feature_detected!` probes.
            return unsafe { crc32c_streams(crc, data) };
        }
        if level != PROBE_NO {
            // SAFETY: `crc32c_sse42` requires SSE4.2, proven present by the
            // cached `is_x86_feature_detected!` probe above.
            return unsafe { crc32c_sse42(crc, data) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if armv8_crc_available() {
            // SAFETY: `crc32c_armv8` requires the CRC extension, proven
            // present by the cached `is_aarch64_feature_detected!` probe
            // above.
            return unsafe { crc32c_armv8(crc, data) };
        }
    }
    scalar_crc32c_update(crc, data)
}

// One probe per process on both hardware arms (the aarch64 arm probed on
// every call — L16 performance row, batch 47): a relaxed tri-state cache
// of the feature detection.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const PROBE_UNKNOWN: u8 = 0;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const PROBE_YES: u8 = 1;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const PROBE_NO: u8 = 2;

/// SSE4.2 with PCLMULQDQ: the streams can be joined.
#[cfg(target_arch = "x86_64")]
const PROBE_STREAMS: u8 = 3;

#[cfg(target_arch = "x86_64")]
static X86_LEVEL: AtomicU8 = AtomicU8::new(PROBE_UNKNOWN);

/// `PROBE_NO`, `PROBE_YES` (SSE4.2 alone) or `PROBE_STREAMS`.
#[cfg(target_arch = "x86_64")]
#[inline]
fn x86_level() -> u8 {
    let level = X86_LEVEL.load(Ordering::Relaxed);
    if level != PROBE_UNKNOWN {
        return level;
    }
    let detected = x86_level_of(
        std::arch::is_x86_feature_detected!("sse4.2"),
        std::arch::is_x86_feature_detected!("pclmulqdq"),
    );
    X86_LEVEL.store(detected, Ordering::Relaxed);
    detected
}

/// The level of a CPU by the two features it has.
#[cfg(target_arch = "x86_64")]
const fn x86_level_of(sse42: bool, pclmulqdq: bool) -> u8 {
    match (sse42, pclmulqdq) {
        (true, true) => PROBE_STREAMS,
        (true, false) => PROBE_YES,
        (false, _) => PROBE_NO,
    }
}

#[cfg(target_arch = "aarch64")]
static ARMV8_CRC_LEVEL: AtomicU8 = AtomicU8::new(PROBE_UNKNOWN);

#[cfg(target_arch = "aarch64")]
#[inline]
fn armv8_crc_available() -> bool {
    match ARMV8_CRC_LEVEL.load(Ordering::Relaxed) {
        PROBE_YES => true,
        PROBE_NO => false,
        _ => {
            let detected = std::arch::is_aarch64_feature_detected!("crc");
            ARMV8_CRC_LEVEL.store(if detected { PROBE_YES } else { PROBE_NO }, Ordering::Relaxed);
            detected
        }
    }
}

/// SSE4.2 path: `crc32q` over 8-byte little-endian words, byte tail.
///
/// No pointer arithmetic — `chunks_exact` + `from_le_bytes` keep every load
/// bounds-checked by construction; the only unsafety is the `target_feature`
/// contract (see SAFETY.md).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn crc32c_sse42(crc: u32, data: &[u8]) -> u32 {
    use core::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};

    let mut state = u64::from(!crc);
    let mut chunks = data.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().expect("chunks_exact(8) yields 8 bytes"));
        state = _mm_crc32_u64(state, word);
    }
    let mut state = state as u32;
    for &byte in chunks.remainder() {
        state = _mm_crc32_u8(state, byte);
    }
    !state
}

/// Bytes one stream takes of a long block and of a short one.
#[cfg(target_arch = "x86_64")]
const STREAM_LONG_BYTES: usize = 1024;
#[cfg(target_arch = "x86_64")]
const STREAM_SHORT_BYTES: usize = 128;
/// The least input the three streams take: one short block.
#[cfg(target_arch = "x86_64")]
const STREAMS_BYTES_MIN: usize = 3 * STREAM_SHORT_BYTES;

/// The multiplier that moves a CRC state past `bytes` bytes: x^(8·bytes − 33)
/// modulo the polynomial, reflected. The 33 is what the join adds by itself:
/// `crc32q` over a product multiplies it by x^32, and the product of two
/// reflected 32-bit values stands one bit low in its 64.
#[cfg(target_arch = "x86_64")]
const fn past(bytes: usize) -> i64 {
    const POLY: u32 = 0x82F6_3B78;
    let mut power = 0x8000_0000_u32; // x^0
    let mut left = 8 * bytes - 33;
    while left > 0 {
        power = if power & 1 != 0 { (power >> 1) ^ POLY } else { power >> 1 };
        left -= 1;
    }
    power as i64
}

/// The three-stream path: long blocks, then short ones, then
/// [`crc32c_sse42`] over what is left. Safe loads as there; the only
/// unsafety is the `target_feature` contract (see SAFETY.md).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2,pclmulqdq")]
unsafe fn crc32c_streams(crc: u32, data: &[u8]) -> u32 {
    let mut state = !crc;
    let mut long = data.chunks_exact(3 * STREAM_LONG_BYTES);
    for block in &mut long {
        state = join_streams::<STREAM_LONG_BYTES>(state, block);
    }
    let mut short = long.remainder().chunks_exact(3 * STREAM_SHORT_BYTES);
    for block in &mut short {
        state = join_streams::<STREAM_SHORT_BYTES>(state, block);
    }
    // SAFETY: this function's own contract holds SSE4.2.
    unsafe { crc32c_sse42(!state, short.remainder()) }
}

/// `state` (not inverted) moved over one block of three `STREAM`-byte parts.
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "sse4.2,pclmulqdq")]
fn join_streams<const STREAM: usize>(state: u32, block: &[u8]) -> u32 {
    use core::arch::x86_64::{
        _mm_clmulepi64_si128, _mm_crc32_u64, _mm_cvtsi64_si128, _mm_cvtsi128_si64,
    };

    let word = |chunk: &[u8]| {
        u64::from_le_bytes(chunk.try_into().expect("chunks_exact(8) yields 8 bytes"))
    };
    let (first, rest) = block.split_at(STREAM);
    let (second, third) = rest.split_at(STREAM);
    let (mut a, mut b, mut c) = (u64::from(state), 0, 0);
    let words = first.chunks_exact(8).zip(second.chunks_exact(8)).zip(third.chunks_exact(8));
    for ((x, y), z) in words {
        a = _mm_crc32_u64(a, word(x));
        b = _mm_crc32_u64(b, word(y));
        c = _mm_crc32_u64(c, word(z));
    }
    let moved = |state: u64, past: i64| {
        let product = _mm_clmulepi64_si128::<0>(
            _mm_cvtsi64_si128(state.cast_signed()),
            _mm_cvtsi64_si128(past),
        );
        _mm_cvtsi128_si64(product).cast_unsigned()
    };
    let joined = moved(a, const { past(2 * STREAM) }) ^ moved(b, const { past(STREAM) });
    (_mm_crc32_u64(0, joined) ^ c) as u32
}

/// ARMv8 CRC-extension path: `crc32cx` over 8-byte words, byte tail.
/// Compile-gated for aarch64; verified by the same equivalence proptest as
/// the x86 path (see SAFETY.md for the verification status).
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn crc32c_armv8(crc: u32, data: &[u8]) -> u32 {
    use core::arch::aarch64::{__crc32cb, __crc32cd};

    let mut state = !crc;
    let mut chunks = data.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().expect("chunks_exact(8) yields 8 bytes"));
        state = __crc32cd(state, word);
    }
    for &byte in chunks.remainder() {
        state = __crc32cb(state, byte);
    }
    !state
}

/// Slicing-by-8 tables: `TABLES[0]` is the classic bitwise byte table for the
/// reflected Castagnoli polynomial; `TABLES[k][b]` advances a CRC whose
/// lowest byte is `b` by `k` additional zero bytes.
const fn build_tables() -> [[u32; 256]; 8] {
    const POLY: u32 = 0x82F6_3B78;
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ POLY } else { crc >> 1 };
            bit += 1;
        }
        tables[0][i] = crc;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = tables[k - 1][i];
            tables[k][i] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            i += 1;
        }
        k += 1;
    }
    tables
}

static TABLES: [[u32; 256]; 8] = build_tables();

/// Portable slicing-by-8 CRC32C — the software fallback for the sim/dev tier
/// and the oracle the hardware paths are property-tested against.
#[must_use]
pub fn scalar_crc32c_update(crc: u32, data: &[u8]) -> u32 {
    let mut state = !crc;
    let mut chunks = data.chunks_exact(8);
    for chunk in &mut chunks {
        let lo = u32::from_le_bytes(chunk[0..4].try_into().expect("4-byte slice")) ^ state;
        let hi = u32::from_le_bytes(chunk[4..8].try_into().expect("4-byte slice"));
        state = TABLES[7][(lo & 0xFF) as usize]
            ^ TABLES[6][((lo >> 8) & 0xFF) as usize]
            ^ TABLES[5][((lo >> 16) & 0xFF) as usize]
            ^ TABLES[4][(lo >> 24) as usize]
            ^ TABLES[3][(hi & 0xFF) as usize]
            ^ TABLES[2][((hi >> 8) & 0xFF) as usize]
            ^ TABLES[1][((hi >> 16) & 0xFF) as usize]
            ^ TABLES[0][(hi >> 24) as usize];
    }
    for &byte in chunks.remainder() {
        state = (state >> 8) ^ TABLES[0][((state ^ u32::from(byte)) & 0xFF) as usize];
    }
    !state
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// RFC 3720 (iSCSI) appendix B.4 test vectors.
    #[test]
    fn rfc3720_vectors() {
        assert_eq!(crc32c(b""), 0);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(&[0u8; 32]), 0x8A91_36AA);
        assert_eq!(crc32c(&[0xFFu8; 32]), 0x62A8_AB43);
        let ascending: Vec<u8> = (0u8..32).collect();
        assert_eq!(crc32c(&ascending), 0x46DD_794E);
        let descending: Vec<u8> = (0u8..32).rev().collect();
        assert_eq!(crc32c(&descending), 0x113F_DB5C);
    }

    #[test]
    fn scalar_matches_vectors() {
        assert_eq!(scalar_crc32c_update(0, b"123456789"), 0xE306_9283);
        assert_eq!(scalar_crc32c_update(0, &[0u8; 32]), 0x8A91_36AA);
    }

    /// Every length across the three-stream path's block edges, at every
    /// alignment of a word, agrees with the oracle.
    #[test]
    fn every_length_across_the_block_edges_matches_scalar() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let data: Vec<u8> = (0..7200)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let edges = [0, 384, 768, 1152, 3072, 3456, 6144, 6528];
        for edge in edges {
            for length in usize::max(edge, 9) - 9..edge + 10 {
                for start in 0..8 {
                    let bytes = &data[start..start + length];
                    assert_eq!(
                        crc32c_update(0x1234_5678, bytes),
                        scalar_crc32c_update(0x1234_5678, bytes),
                        "length {length} from {start}"
                    );
                }
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_missing_feature_takes_the_streams_away() {
        assert_eq!(x86_level_of(true, true), PROBE_STREAMS);
        assert_eq!(x86_level_of(true, false), PROBE_YES);
        assert_eq!(x86_level_of(false, true), PROBE_NO);
        assert_eq!(x86_level_of(false, false), PROBE_NO);
    }

    /// The dispatch of a CPU that lacks the instructions. The level is the
    /// process's own; each value set here claims no more than the CPU has, so a
    /// test beside this one takes another path to the same answer.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn every_level_below_the_cpus_gives_the_same_answer() {
        let own = x86_level();
        let data: Vec<u8> = (0..7000_u32).map(|i| ((i * 31) >> 3) as u8).collect();
        for level in [PROBE_NO, PROBE_YES, PROBE_STREAMS] {
            if level == PROBE_NO || (own != PROBE_NO && level <= own) {
                X86_LEVEL.store(level, Ordering::Relaxed);
                for length in [0, 9, 383, 384, 3071, 3072, 7000] {
                    let bytes = &data[..length];
                    assert_eq!(crc32c(bytes), scalar_crc32c_update(0, bytes), "{level} {length}");
                }
            }
        }
        X86_LEVEL.store(own, Ordering::Relaxed);
    }

    proptest! {
        /// Three streams against one, over lengths, alignments and states.
        #[cfg(target_arch = "x86_64")]
        #[test]
        fn three_streams_match_one(
            data in proptest::collection::vec(any::<u8>(), 64..9000),
            start in 0_usize..64,
            crc in any::<u32>(),
        ) {
            let bytes = &data[start..];
            if x86_level_of(
                std::arch::is_x86_feature_detected!("sse4.2"),
                std::arch::is_x86_feature_detected!("pclmulqdq"),
            ) != PROBE_STREAMS {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    eprintln!("SKIPPED three_streams_match_one: this CPU joins no streams");
                });
            } else {
                // SAFETY: both features were detected on the lines above.
                let three = unsafe { crc32c_streams(crc, bytes) };
                // SAFETY: as above.
                let one = unsafe { crc32c_sse42(crc, bytes) };
                prop_assert_eq!(three, one);
            }
        }

        /// The dispatched (hardware where available) path must agree with
        /// the slicing-by-8 oracle on arbitrary inputs.
        #[test]
        fn hardware_matches_scalar(data in proptest::collection::vec(any::<u8>(), 0..8192)) {
            prop_assert_eq!(crc32c(&data), scalar_crc32c_update(0, &data));
        }

        /// Streaming at any split point equals one-shot.
        #[test]
        fn streaming_split_equals_one_shot(
            data in proptest::collection::vec(any::<u8>(), 0..2048),
            split in any::<prop::sample::Index>(),
        ) {
            let mid = split.index(data.len() + 1);
            let (a, b) = data.split_at(mid);
            let streamed = crc32c_update(crc32c_update(0, a), b);
            prop_assert_eq!(streamed, crc32c(&data));
            let scalar_streamed = scalar_crc32c_update(scalar_crc32c_update(0, a), b);
            prop_assert_eq!(scalar_streamed, crc32c(&data));
        }
    }
}
