//! Scatter-reply re-parsers (F-L12-06): the plane re-reads its peers'
//! RESP replies to splice a cross-cell `SCAN`/`INF.PEEK`/`JSON.MGET`
//! answer. Every byte string, truncated at every length, must parse
//! totally — never a panic — and a `Some` must name offsets inside the
//! buffer (`ScanLeg::rest` slices the reply at its offset unchecked, and a
//! `JSON.MGET` gather pastes each element between the ends its decoder
//! wrote). Each decoder takes a `SuccessView`, the bytes of a reply whose
//! outcome was read, so every cut is read as a `Success` reply; a cut to
//! zero bytes is a reply that wrote nothing, the one empty view a decoder
//! meets. The `JSON.MGET` leg decoder reads the input after its first byte,
//! which draws the leg's key count (its low seven bits) and protocol (its
//! high bit), so a count that matches the header is reached. The `PUBSUB
//! NUMSUB` leg decoder reads the same bytes after the same draw, its count
//! of counts, and a `Some` re-encodes to a reply that decodes to the same
//! counts. Its `LIVE` leg decoder reads them too, the draw the name asked
//! after or none, and a `Some`'s names ascend from it to the page's stop.
#![no_main]

use inf_wire::{OpenReply, OwnedReply, Protocol, ReplyOutcome};
use libfuzzer_sys::fuzz_target;

/// `raw` as a `Success` leg reply, as the decode builds one; zero bytes,
/// which `received` refuses, as a finished reply that wrote nothing.
fn leg(raw: &[u8]) -> OwnedReply {
    OwnedReply::received(raw.to_vec(), ReplyOutcome::Success)
        .unwrap_or_else(|_| OpenReply::new(Vec::new()).finish())
}

/// On `Some(body_at)` the elements tile the body: `body_at ≤ ends[0] ≤ … ≤
/// ends[n − 1] = len`, each element at least one frame.
fn json_mget_leg(draw: u8, raw: &[u8]) {
    let proto = if draw & 0x80 == 0 { Protocol::Resp2 } else { Protocol::Resp3 };
    let mut ends = vec![0usize; usize::from(draw & 0x7F)];
    let reply = leg(raw);
    let view = reply.success().expect("a Success reply has a view");
    if let Some(body_at) = inf_server::parse_json_mget_leg(view, proto, &mut ends) {
        let mut at = body_at;
        for &end in &ends {
            assert!(at < end, "an element ends after it begins: {at} {end}");
            at = end;
        }
        assert_eq!(at, raw.len(), "the elements end at the reply's end");
    }
}

/// On `Some` every count is one cell's, and their canonical array decodes to them.
fn counts_leg(draw: u8, raw: &[u8]) {
    let mut counts = vec![0u32; usize::from(draw & 0x7F)];
    let reply = leg(raw);
    let view = reply.success().expect("a Success reply has a view");
    if inf_server::parse_counts(view, &mut counts).is_some() {
        let mut canonical = format!("*{}\r\n", counts.len());
        for &count in &counts {
            assert!(count <= inf_server::limits::CONN_TASKS_MAX, "a count past a cell's: {count}");
            canonical.push_str(&format!(":{count}\r\n"));
        }
        let mut again = vec![u32::MAX; counts.len()];
        let reply = leg(canonical.as_bytes());
        let view = reply.success().expect("a Success reply has a view");
        assert_eq!(inf_server::parse_counts(view, &mut again), Some(()), "{canonical}");
        assert_eq!(again, counts, "{canonical}");
    }
}

/// On `Some` the names ascend after the one asked after, none past the stop, each its own bulk
/// string, and they tile the body.
fn live_page_leg(draw: u8, raw: &[u8]) {
    let from = [draw & 0x7F];
    let from = (draw & 0x80 == 0).then_some(&from[..]);
    let reply = leg(raw);
    let view = reply.success().expect("a Success reply has a view");
    if let Some(page) = inf_server::parse_live_page(view, from) {
        assert!(page.names.len() <= inf_server::limits::LIVE_PAGE_NAMES);
        let mut last = from;
        for name in &page.names {
            let name = &raw[name.clone()];
            assert!(last.is_none_or(|last| last < name), "a name out of order");
            last = Some(name);
        }
        if let Some(stop) = &page.stopped_at {
            let stop = &raw[stop.clone()];
            assert!(from.is_none_or(|from| from < stop), "a walk that does not go on");
            assert!(last.is_none_or(|last| last <= stop), "a name past the stop");
        }
        let end = page.names.last().or(page.stopped_at.as_ref()).map(|name| name.end + 2);
        assert!(end.is_none_or(|end| end == raw.len()), "the names end at the reply's end");
    }
}

fuzz_target!(|data: &[u8]| {
    for n in [data.len(), data.len().saturating_sub(1), data.len().saturating_sub(2)] {
        let raw = &data[..n];
        let reply = leg(raw);
        let view = reply.success().expect("a Success reply has a view");
        if let Some((_, at)) = inf_server::parse_scan_head(view) {
            assert!(at <= raw.len(), "scan head offset {at} past {}", raw.len());
        }
        if let Some((_, at)) = inf_server::parse_array_header(view) {
            assert!(at <= raw.len(), "array header offset {at} past {}", raw.len());
        }
        let _ = inf_server::parse_take_reply(view);
        if let Some((&draw, rest)) = raw.split_first() {
            json_mget_leg(draw, rest);
            counts_leg(draw, rest);
            live_page_leg(draw, rest);
        }
    }
});
