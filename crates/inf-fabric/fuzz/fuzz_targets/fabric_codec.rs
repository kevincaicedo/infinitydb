//! Fabric codec decode totality (M0-S10): arbitrary bytes must decode or
//! fail with a typed `CodecError` — never panic, never UB. Frames that do
//! decode must re-encode byte-exact (round-trip canonicality). The frames
//! reach every outcome tag, `ErrorReply`'s 7 among them, and every error
//! code, `EmptyReply`'s 5 among them (ADR-0190 D3); an `ApplyNs` carries its
//! lane number in its flags (ADR-0255 D3); an op's arguments are as many as it
//! says, and its table holds each (ADR-0120 A1). The same bytes are read
//! as a query leg's page reply, whose decoder is total in the same way and
//! whose replies re-encode byte-exact at their measured length; and as a
//! count leg's reply, its first four bytes the bound it is read under (0
//! skips the arm), the rest the reply (ADR-0237 D7). And as a fetch leg's
//! reply, its leading two varint-prefixed fields the record it is read at,
//! the rest the reply (ADR-0237 D8.5): a page at its record or a typed error.
//! And as a scan leg's reply (ADR-0237 A2.3), its first four bytes the
//! `work` it is read under (0 skips the arm), the next four its `items` (0:
//! a `COUNT(*)` leg's door), the rest the reply.
#![no_main]

use libfuzzer_sys::fuzz_target;

/// A varint-prefixed field and the bytes after it, or `None`.
fn field(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, prefix) = inf_foundation::varint::decode_u64(data)?;
    let rest = &data[prefix..];
    let len = usize::try_from(len).ok().filter(|&len| len <= rest.len())?;
    Some(rest.split_at(len))
}

fuzz_target!(|data: &[u8]| {
    if let Ok(op) = inf_fabric::decode(data) {
        let mut reencoded = Vec::with_capacity(data.len());
        inf_fabric::encode(&op, &mut reencoded);
        assert_eq!(reencoded.as_slice(), data, "decode→encode must be byte-exact");
        if let inf_fabric::Op::Apply { args, .. } | inf_fabric::Op::ApplyNs { args, .. } = op {
            let mut table = inf_fabric::ArgvTable::new();
            let laid = table.lay(args);
            assert_eq!(laid.len(), args.len(), "the table holds the op's count");
            assert!(args.iter().eq(laid.iter().copied()), "the table holds the op's arguments");
        }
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
    if let Some((key, rest)) = field(data)
        && let Some((pk, rest)) = field(rest)
        && let Ok(page) = inf_fabric::decode_fetch_reply(rest, inf_fabric::LegPosition { key, pk })
    {
        assert!(page.items.len() <= 1, "a fetch's page holds one record at most");
        let mut reencoded = Vec::with_capacity(rest.len());
        inf_fabric::encode_page_reply(&page, &mut reencoded);
        assert_eq!(reencoded.as_slice(), rest, "a fetch reply re-encodes byte-exact");
    }
    if let [a, b, c, d, e, f, g, h, rest @ ..] = data
        && let Some(work) = core::num::NonZeroU32::new(u32::from_le_bytes([*a, *b, *c, *d]))
    {
        let mut reencoded = Vec::with_capacity(rest.len());
        let measured = match core::num::NonZeroU32::new(u32::from_le_bytes([*e, *f, *g, *h])) {
            Some(items) => inf_fabric::decode_scan_reply(rest, work, items).ok().map(|reply| {
                assert!(reply.body.len() <= items.get() as usize, "at most its items");
                inf_fabric::encode_scan_reply(&reply, &mut reencoded);
                inf_fabric::scan_reply_len(&reply)
            }),
            None => inf_fabric::decode_scan_count_reply(rest, work).ok().map(|reply| {
                assert!(reply.body.matched <= reply.body.examined, "matched within examined");
                inf_fabric::encode_scan_reply(&reply, &mut reencoded);
                inf_fabric::scan_reply_len(&reply)
            }),
        };
        if let Some(measured) = measured {
            assert_eq!(reencoded.as_slice(), rest, "a scan reply re-encodes byte-exact");
            assert_eq!(measured, rest.len(), "its measure is its length");
        }
    }
});
