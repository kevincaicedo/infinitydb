//! LEB128 varints for codec framing.

/// Append the LEB128 encoding of `v` to `out`. At most 10 bytes.
#[inline]
pub fn encode_u64(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Decode a LEB128 u64 from the front of `buf`.
/// Returns `(value, bytes_consumed)`; `None` on truncation, > 10 bytes, or a
/// **non-minimal encoding**. Canonical form is required so decode→encode
/// round-trips byte-exact — the fabric codec and the log spine (L7, replay
/// digests) both depend on one-value-one-encoding. Found by the fabric_codec
/// fuzzer on the first Linux hour: `[0x80, 0x00]` decoded as 0 but
/// re-encoded as `[0x00]`.
#[inline]
pub fn decode_u64(buf: &[u8]) -> Option<(u64, usize)> {
    let mut value: u64 = 0;
    for (i, &byte) in buf.iter().enumerate().take(10) {
        value |= u64::from(byte & 0x7F) << (7 * i);
        if byte & 0x80 == 0 {
            // Reject non-canonical bits beyond 64 in the final byte.
            if i == 9 && byte > 0x01 {
                return None;
            }
            // Reject non-minimal encodings: a final 0x00 after a
            // continuation byte contributes no bits, so the canonical form
            // is always shorter.
            if i > 0 && byte == 0 {
                return None;
            }
            return Some((value, i + 1));
        }
    }
    None
}

/// The zigzag map of a signed varint payload: small magnitudes of either
/// sign get short varints. The shift is on the unsigned re-interpretation:
/// `i64::MIN << 1` would overflow the signed type.
#[inline]
pub fn zigzag(v: i64) -> u64 {
    (v.cast_unsigned() << 1) ^ (v >> 63).cast_unsigned()
}

/// [`zigzag`]'s inverse.
#[inline]
pub fn unzigzag(u: u64) -> i64 {
    // The low bit selects an all-ones mask: 0 or -1, no overflow to guard.
    (u >> 1).cast_signed() ^ (u & 1).cast_signed().wrapping_neg()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_edges() {
        for v in [0u64, 1, 127, 128, 16383, 16384, u32::MAX as u64, u64::MAX] {
            let mut buf = Vec::new();
            encode_u64(v, &mut buf);
            assert_eq!(decode_u64(&buf), Some((v, buf.len())), "value {v}");
        }
    }

    #[test]
    fn truncated_is_none() {
        let mut buf = Vec::new();
        encode_u64(u64::MAX, &mut buf);
        assert_eq!(decode_u64(&buf[..buf.len() - 1]), None);
        assert_eq!(decode_u64(&[]), None);
    }

    #[test]
    fn overlong_is_rejected() {
        // 11 continuation bytes can never be a valid u64.
        assert_eq!(decode_u64(&[0x80; 11]), None);
    }

    #[test]
    fn non_minimal_is_rejected() {
        // Fuzz regression: [0x80, 0x00] decoded as 0, re-encoded as [0x00].
        assert_eq!(decode_u64(&[0x80, 0x00]), None);
        assert_eq!(decode_u64(&[0x81, 0x00]), None);
        assert_eq!(decode_u64(&[0xFF, 0x80, 0x00]), None);
        // The shortest multi-byte canonical encodings stay accepted.
        assert_eq!(decode_u64(&[0x80, 0x01]), Some((128, 2)));
        assert_eq!(decode_u64(&[0xFF, 0x7F]), Some((16383, 2)));
    }

    #[test]
    fn zigzag_covers_the_i64_extremes() {
        for (v, u) in [(0, 0), (-1, 1), (1, 2), (-2, 3), (i64::MAX, u64::MAX - 1)] {
            assert_eq!(zigzag(v), u, "zigzag({v})");
            assert_eq!(unzigzag(u), v, "unzigzag({u})");
        }
        assert_eq!(zigzag(i64::MIN), u64::MAX);
        assert_eq!(unzigzag(u64::MAX), i64::MIN);
    }
}
