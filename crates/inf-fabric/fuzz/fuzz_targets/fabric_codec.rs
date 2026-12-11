//! Fabric codec decode totality (M0-S10): arbitrary bytes must decode or
//! fail with a typed `CodecError` — never panic, never UB. Frames that do
//! decode must re-encode byte-exact (round-trip canonicality). The frames
//! reach every outcome tag, `ErrorReply`'s 7 among them, and every error
//! code, `EmptyReply`'s 5 among them (ADR-0190 D3). The same bytes are read
//! as a query leg's page reply, whose decoder is total in the same way and
//! whose replies re-encode byte-exact at their measured length; and as a
//! count leg's reply, its first four bytes the bound it is read under (0
//! skips the arm), the rest the reply (ADR-0024 A2.7).
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(op) = inf_fabric::decode(data) {
        let mut reencoded = Vec::with_capacity(data.len());
        inf_fabric::encode(&op, &mut reencoded);
        assert_eq!(reencoded.as_slice(), data, "decode→encode must be byte-exact");
    }
    if let Ok(page) = inf_fabric::decode_page_reply(data) {
        let mut reencoded = Vec::with_capacity(data.len());
        inf_fabric::encode_page_reply(&page, &mut reencoded);
        assert_eq!(reencoded.as_slice(), data, "a page reply re-encodes byte-exact");
        assert_eq!(inf_fabric::page_reply_len(&page), data.len(), "its measure is its length");
    }
    if let [a, b, c, d, rest @ ..] = data
        && let Some(bound) = core::num::NonZeroU32::new(u32::from_le_bytes([*a, *b, *c, *d]))
        && let Ok(reply) = inf_fabric::decode_count_reply(rest, bound)
    {
        let mut reencoded = Vec::with_capacity(rest.len());
        inf_fabric::encode_count_reply(&reply, &mut reencoded);
        assert_eq!(reencoded.as_slice(), rest, "a count reply re-encodes byte-exact");
        assert_eq!(inf_fabric::count_reply_len(&reply), rest.len(), "its measure is its length");
    }
});
