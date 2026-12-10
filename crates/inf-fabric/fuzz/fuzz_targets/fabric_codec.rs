//! Fabric codec decode totality (M0-S10): arbitrary bytes must decode or
//! fail with a typed `CodecError` — never panic, never UB. Frames that do
//! decode must re-encode byte-exact (round-trip canonicality). The frames
//! reach every outcome tag, `ErrorReply`'s 7 among them, and every error
//! code, `EmptyReply`'s 5 among them (ADR-0190 D3). The same bytes are read
//! as a query leg's page reply, whose decoder is total in the same way and
//! whose replies re-encode byte-exact at their measured length.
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
});
