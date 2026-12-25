//! CRC16/XMODEM (poly 0x1021) and the Redis Cluster hash-tag rule.
//!
//! Test vectors are vendored from the Redis Cluster specification and
//! cross-checked against a live `redis-server` (`CLUSTER KEYSLOT`).

/// `TABLES[zeros][byte]`: the checksum of `byte` with `zeros` zero bytes after
/// it, so four bytes are looked up side by side, each at its distance from the
/// end of its word.
static TABLES: [[u16; 256]; WORD_BYTES] = build_tables();

/// The bytes [`crc16`] takes a step: a table of 512 bytes for each.
const WORD_BYTES: usize = 4;

const fn build_tables() -> [[u16; 256]; WORD_BYTES] {
    let mut tables = [[0u16; 256]; WORD_BYTES];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = (byte as u16) << 8;
        let mut zeros = 0;
        while zeros < WORD_BYTES {
            let mut bit = 0;
            while bit < 8 {
                crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
                bit += 1;
            }
            tables[zeros][byte] = crc;
            zeros += 1;
        }
        byte += 1;
    }
    tables
}

/// CRC16/XMODEM as used by Redis Cluster key→slot mapping.
#[inline]
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    let (words, rest) = data.as_chunks::<WORD_BYTES>();
    for &[first, second, third, fourth] in words {
        let [high, low] = crc.to_be_bytes();
        crc = TABLES[3][usize::from(first ^ high)]
            ^ TABLES[2][usize::from(second ^ low)]
            ^ TABLES[1][usize::from(third)]
            ^ TABLES[0][usize::from(fourth)];
    }
    for &byte in rest {
        let [high, low] = crc.to_be_bytes();
        crc = u16::from_be_bytes([low, 0]) ^ TABLES[0][usize::from(byte ^ high)];
    }
    crc
}

/// Redis Cluster hash-tag extraction: if the key contains `{...}` with a
/// non-empty body, only the body is hashed; otherwise the whole key is.
#[inline]
pub fn hashtag(key: &[u8]) -> &[u8] {
    if !has_open_brace(key) {
        return key;
    }
    let Some(open) = key.iter().position(|&b| b == b'{') else {
        return key;
    };
    let rest = &key[open + 1..];
    let Some(close) = rest.iter().position(|&b| b == b'}') else {
        return key;
    };
    if close == 0 { key } else { &rest[..close] }
}

/// Whether `key` holds a `{`, eight bytes a step: most keys hold none, and the
/// rule above is then read off this answer alone.
#[inline]
fn has_open_brace(key: &[u8]) -> bool {
    const ONES: u64 = u64::from_ne_bytes([1; 8]);
    const HIGH_BITS: u64 = ONES << 7;
    // Canary: a `{` in a word's last byte is passed over.
    const SEEN: u64 = if cfg!(inf_canary_hashtag_skips_a_word) {
        HIGH_BITS & u64::from_ne_bytes([0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0])
    } else {
        HIGH_BITS
    };
    let (words, rest) = key.as_chunks::<8>();
    let mut found = 0;
    for &word in words {
        // A byte that equals `{` is zero here, and the lowest zero byte of a
        // word is the first to borrow: `found` is 0 only if no byte is.
        let differs = u64::from_ne_bytes(word) ^ (ONES * b'{' as u64);
        found |= differs.wrapping_sub(ONES) & !differs & SEEN;
    }
    found != 0 || rest.contains(&b'{')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::{Entropy, SplitMix64};

    #[test]
    fn xmodem_reference_vector() {
        // Canonical CRC16/XMODEM check value (Redis Cluster spec appendix).
        assert_eq!(crc16(b"123456789"), 0x31C3);
        assert_eq!(crc16(b""), 0x0000);
    }

    #[test]
    fn redis_keyslot_vectors() {
        // Verified against redis-server 8.6.2: CLUSTER KEYSLOT <key>.
        assert_eq!(crc16(b"foo") % 16384, 12182);
        assert_eq!(crc16(b"bar") % 16384, 5061);
    }

    #[test]
    fn hashtag_rules() {
        // Spec examples: only the first {…} with non-empty body counts.
        assert_eq!(hashtag(b"{user1000}.following"), b"user1000");
        assert_eq!(hashtag(b"foo{}{bar}"), b"foo{}{bar}".as_slice()); // empty body: whole key
        assert_eq!(hashtag(b"foo{{bar}}zap"), b"{bar");
        assert_eq!(hashtag(b"foo{bar}{zap}"), b"bar");
        assert_eq!(hashtag(b"no-tag"), b"no-tag".as_slice());
        assert_eq!(hashtag(b"open{only"), b"open{only".as_slice());
    }
    /// The checksum by its definition, a bit at a time: no table.
    fn crc16_by_bits(data: &[u8]) -> u16 {
        let mut crc = 0u16;
        for &byte in data {
            crc ^= u16::from(byte) << 8;
            for _ in 0..8 {
                let carry = crc & 0x8000 != 0;
                crc <<= 1;
                if carry {
                    crc ^= 0x1021;
                }
            }
        }
        crc
    }

    /// The rule by its words in the cluster specification, a byte at a time.
    fn hashtag_by_bytes(key: &[u8]) -> &[u8] {
        let mut open = None;
        for (at, &byte) in key.iter().enumerate() {
            match (open, byte) {
                (None, b'{') => open = Some(at + 1),
                (Some(from), b'}') if at == from => return key,
                (Some(from), b'}') => return &key[from..at],
                _ => {}
            }
        }
        key
    }

    /// Every length to 64, whose words and tail end at each distance from the
    /// key's end, over bytes of every value: with no brace, with a `{` at each
    /// place, and with a `}` at each place beside it, before it too.
    #[test]
    fn a_keys_slot_is_the_same_by_words_as_by_bytes() {
        let mut rng = SplitMix64::new(0x5107);
        let mut tagged = 0u32;
        for length in 0..=64usize {
            let mut key: Vec<u8> = (0..length).map(|_| rng.next_u64() as u8).collect();
            assert_eq!(crc16(&key), crc16_by_bits(&key), "{key:?}");
            for byte in &mut key {
                *byte = if matches!(*byte, b'{' | b'}') { b'.' } else { *byte };
            }
            for open in 0..=length {
                let mut key = key.clone();
                // A brace at `length` is none.
                if let Some(byte) = key.get_mut(open) {
                    *byte = b'{';
                }
                for close in 0..=length {
                    let mut key = key.clone();
                    if let Some(byte) = key.get_mut(close).filter(|_| close != open) {
                        *byte = b'}';
                    }
                    let tag = hashtag(&key);
                    assert_eq!(tag, hashtag_by_bytes(&key), "a tag missed: {key:?}");
                    assert_eq!(crc16(tag), crc16_by_bits(tag), "{tag:?}");
                    tagged += u32::from(tag.len() < key.len());
                }
            }
        }
        // For each length, a close past an open with a byte between them.
        assert_eq!(
            tagged,
            (0..=64u32).map(|n| n * n.saturating_sub(1) / 2 - n.saturating_sub(1)).sum()
        );
    }

    /// Bytes beside `{` in value, and those the search's borrow and high bit
    /// could take for it, are not a brace, at each place of a word.
    #[test]
    fn no_other_byte_is_taken_for_a_brace() {
        for byte in (0..=u8::MAX).filter(|&byte| byte != b'{') {
            for at in 0..8 {
                let mut key = [b'k'; 8];
                key[at] = byte;
                assert!(!has_open_brace(&key), "{byte:#04x} at {at}");
                key[(at + 1) % 8] = b'{';
                assert!(has_open_brace(&key), "a brace beside {byte:#04x} at {at}");
            }
        }
    }
}
