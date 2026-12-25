//! The coordinator's gather where a leg's reply enters, and the one page
//! writer: a position whose pk lives on another cell, or a document that
//! is no canonical tape, is the leg's internal error, never an item; an
//! item is measured where it enters and serialized at emission; a page is
//! `*2`, the cursor or the null, and its pairs; a first round's refusals
//! fold by rank, and one by a task of one gate unit settles its oldest leg
//! and sends again; a `LIMIT` spent is the page's `Stuck`, never no `LIMIT`.

use std::pin::pin;
use std::task::{Context, Poll, Waker};

use inf_doc::{CanonicalDoc, JsonParser};
use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_fabric::{ItemBody, LegEnd, PageItem, PageReply, encode_page_reply};
use inf_foundation::time::Clock;
use inf_query::cursor::CursorKind;
use inf_query::merge::Shipped;
use inf_query::page::PageEnd;
use inf_query::partiql::compile;
use inf_store::{
    IndexBinding, IndexId, IndexKeyBuf, IndexKeyType, IndexScalar, IndexState, JsonSetOptions,
    NsMode, NsSpec, index_key_encode,
};
use inf_wire::ReplyOutcome;

use super::*;
use crate::plane::wire_rig::Rig;

fn derive(cells: u16) -> Derive {
    Derive {
        hasher: inf_foundation::KeyHasher::default(),
        router: SlotRouter::new_contiguous(cells),
    }
}

fn node() -> Rc<NodeInfo> {
    Rc::new(NodeInfo::try_default().expect("a node's caches").0)
}

/// A page's gather at `cells` cells, its receivers the page's one count
/// (ADR-0241 D2.3).
fn gather(node: &Rc<NodeInfo>, cells: u16) -> Gather {
    let wants = Wants::legs(crate::limits::ql_page_receivers(cells).receivers());
    Gather::new(Rc::clone(node), ReplyGrant::unlinked(wants).legs())
}

/// The receiver at `reply`, which the test's gather holds.
fn receiver(gather: &Gather, reply: u32) -> &HeldReply {
    gather.receivers[reply as usize].as_ref().expect("a receiver held there")
}

/// A primary key `derive` places on `cell`.
fn pk_on(derive: &Derive, cell: CellId) -> Vec<u8> {
    (0u32..)
        .map(|i| format!("doc:{i}").into_bytes())
        .find(|pk| derive.router.cell_of(SlotRouter::slot_of(pk)) == cell)
        .expect("a key on every cell")
}

/// A leg's reply holding one inline item at `pk`, its frontier there.
fn one_item(pk: &[u8], stored: &[u8]) -> Vec<u8> {
    items_at(&[(b"k", pk, stored)])
}

/// A leg's reply holding an inline item at each `(key, pk, stored)`, in the
/// order given, its frontier at the last.
fn items_at(items: &[(&[u8], &[u8], &[u8])]) -> Vec<u8> {
    let at = |i: usize| LegPosition { key: items[i].0, pk: items[i].1 };
    let frontier = items.len().checked_sub(1).map(at);
    let items =
        (0..items.len()).map(|i| PageItem { at: at(i), body: ItemBody::Inline(items[i].2) });
    let items = items.collect();
    let mut out = Vec::new();
    encode_page_reply(&PageReply { end: LegEnd::Budget, frontier, items }, &mut out);
    out
}

/// A leg's reply holding one stub at `pk`, its one item, ended `Budget` there.
fn stub_at(pk: &[u8]) -> Vec<u8> {
    let at = LegPosition { key: b"k", pk };
    let items = vec![PageItem { at, body: ItemBody::Stub { stored_len: 100_000 } }];
    let mut out = Vec::new();
    encode_page_reply(&PageReply { end: LegEnd::Budget, frontier: Some(at), items }, &mut out);
    out
}

/// A fetch's reply at the record `(b"k", pk)`: its one inline item, closed.
fn fetched_at(pk: &[u8], stored: &[u8]) -> Vec<u8> {
    let at = LegPosition { key: b"k", pk };
    let items = vec![PageItem { at, body: ItemBody::Inline(stored) }];
    let mut out = Vec::new();
    encode_page_reply(&PageReply { end: LegEnd::Exhausted, frontier: Some(at), items }, &mut out);
    out
}

/// A refused reply's buffer is dropped: these tests hold no pool.
fn drop_buf(_: Vec<u8>) {}

fn tape(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("json")
}

fn render(page: &Page, proto: Protocol) -> Vec<u8> {
    let mut reply = OpenReply::new(Vec::new());
    page.write(&mut RespWriter::new(reply.reply(), proto));
    reply.finish().into_bytes()
}

/// An item enters measured, its reply held whole, and leaves as its pair
/// serialized at the page's write: `B` charges the pair the page writes,
/// and the cell's gauges count the receiver while the statement lives.
#[test]
fn a_leg_item_is_measured_where_it_enters_and_written_at_emission() {
    let derive = derive(2);
    let pk = pk_on(&derive, CellId(1));
    let node = node();
    let mut gather = gather(&node, 2);
    let reply = one_item(&pk, &tape(r#"{"a":[1,"x",null]}"#));
    let capacity = reply.capacity() as u64;
    let page =
        gather.ingest(&derive, (CellId(1), None), reply, &mut drop_buf).ok().expect("a leg's page");
    assert_eq!(page.items().len(), 1);
    // The item's and the frontier's key and pk, which the merge keeps.
    let positions = 2 * (1 + pk.len() as u64);
    assert_eq!(page.retained_bytes(), positions);
    let capacity = capacity + positions;
    let mut want = format!("${}\r\n", pk.len()).into_bytes();
    want.extend_from_slice(&pk);
    want.extend_from_slice(b"\r\n$18\r\n{\"a\":[1,\"x\",null]}\r\n");
    let encoded_len = want.len() as u64;
    let handle = ItemHandle::new(0, 0);
    assert_eq!(page.items()[0].shipped, Shipped::Inline { encoded_len, handle }, "B: the pair");
    assert_eq!(node.query_gather_held_bytes.get(), capacity, "held now, by capacity");
    assert_eq!(node.query_gather_held_bytes_max.get(), capacity, "the high-water");
    let at = gather.held(handle).ok().expect("the handle the receiver set");
    let page = Page { cursor: PageCursor::Done, body: Body::Rows { gather, emitted: vec![at] } };
    let mut whole = b"*2\r\n$-1\r\n*2\r\n".to_vec();
    whole.extend_from_slice(&want);
    assert_eq!(render(&page, Protocol::Resp2), whole);
    drop(page);
    assert_eq!(node.query_gather_held_bytes.get(), 0, "a statement's bytes leave with it");
    assert_eq!(node.query_gather_held_bytes_max.get(), capacity, "the high-water stays");
}

/// The plant `inf_canary_ql_gather_foreign_pk` takes a pk of another cell as
/// the leg's: this goes red.
#[test]
fn a_pk_of_another_cell_is_the_legs_internal_error() {
    let derive = derive(2);
    let foreign = pk_on(&derive, CellId(0));
    let node = node();
    let mut gather = gather(&node, 2);
    let reply = one_item(&foreign, &tape("{}"));
    let ingested = gather.ingest(&derive, (CellId(1), None), reply, &mut drop_buf);
    assert!(matches!(ingested, Err(QlFailure::LegInternal)), "a foreign pk was taken");
    assert!(gather.receivers.is_empty(), "a refused reply is no receiver, so no item");
    assert_eq!(node.query_gather_held_bytes.get(), 0);
}

#[test]
fn a_document_that_is_no_canonical_tape_is_the_legs_internal_error() {
    let derive = derive(2);
    let pk = pk_on(&derive, CellId(1));
    let node = node();
    let mut gather = gather(&node, 2);
    let reply = one_item(&pk, b"\xff\xff\xff\xff");
    let ingested = gather.ingest(&derive, (CellId(1), None), reply, &mut drop_buf);
    assert!(matches!(ingested, Err(QlFailure::LegInternal)));
    let truncated = one_item(&pk, &tape("{}"))[..4].to_vec();
    let ingested = gather.ingest(&derive, (CellId(1), None), truncated, &mut drop_buf);
    assert!(matches!(ingested, Err(QlFailure::LegInternal)));
    let mut long = one_item(&pk, &tape("{}"));
    long.resize(REPLY_CHUNK_BYTES_MAX + 1, 0);
    let ingested = gather.ingest(&derive, (CellId(1), None), long, &mut drop_buf);
    assert!(matches!(ingested, Err(QlFailure::LegInternal)), "past one chunk is no leg's reply");
    assert!(gather.receivers.is_empty());
}

/// A reply whose second inline document is no canonical tape is refused
/// whole: the first, admitted a moment before, is held nowhere, no receiver
/// stands and the cell's gauge has not moved, so no emitted handle can name
/// a document of a reply the gather refused.
#[test]
fn a_reply_refused_after_an_admitted_item_holds_nothing_of_it() {
    let derive = derive(2);
    let on_one = |pk: &Vec<u8>| derive.router.cell_of(SlotRouter::slot_of(pk)) == CellId(1);
    let mut pks = (0u32..).map(|i| format!("doc:{i}").into_bytes()).filter(on_one);
    let (first, second) = (pks.next().expect("a key"), pks.next().expect("a second key"));
    let node = node();
    let mut gather = gather(&node, 2);
    let good = tape("{}");
    let reply = items_at(&[(b"a", &first, &good), (b"b", &second, b"\xff\xff")]);
    let ingested = gather.ingest(&derive, (CellId(1), None), reply, &mut drop_buf);
    assert!(matches!(ingested, Err(QlFailure::LegInternal)), "the second item is no tape");
    assert!(gather.receivers.is_empty(), "no receiver, so no item of it");
    assert_eq!(node.query_gather_held_bytes.get(), 0, "the gauge is unchanged");
    assert!(matches!(gather.held(ItemHandle::new(0, 0)), Err(QlFailure::Stuck)), "no handle");
}

/// A leg's page out of T, or with an item past its frontier, is no leg's:
/// the gather refuses it where it enters, as it refuses a reply that does
/// not decode, and holds nothing of it.
#[test]
fn a_reply_out_of_t_is_the_legs_internal_error() {
    let derive = derive(1);
    let node = node();
    let mut gather = gather(&node, 1);
    let doc = tape("{}");
    let reversed = items_at(&[(b"b", b"x", &doc), (b"a", b"y", &doc)]);
    let ingested = gather.ingest(&derive, (CellId(0), None), reversed, &mut drop_buf);
    assert!(matches!(ingested, Err(QlFailure::LegInternal)), "items out of T");
    let at = |key, pk| LegPosition { key, pk };
    let items = vec![PageItem { at: at(b"b", b"x"), body: ItemBody::Inline(&doc) }];
    let past = PageReply { end: LegEnd::Budget, frontier: Some(at(b"a", b"x")), items };
    let mut bytes = Vec::new();
    encode_page_reply(&past, &mut bytes);
    let ingested = gather.ingest(&derive, (CellId(0), None), bytes, &mut drop_buf);
    assert!(matches!(ingested, Err(QlFailure::LegInternal)), "an item past its frontier");
    assert!(gather.receivers.is_empty());
    assert_eq!(node.query_gather_held_bytes.get(), 0);
}

/// A receiver is billed by capacity and held within one chunk: a valid
/// reply in a buffer of two chunks' capacity gives its spare bytes back
/// where it enters, and the cell's gauge reads the capacity held.
#[test]
fn a_reply_in_a_buffer_past_one_chunk_is_held_within_one() {
    let derive = derive(2);
    let pk = pk_on(&derive, CellId(1));
    let node = node();
    let mut gather = gather(&node, 2);
    let mut reply = Vec::with_capacity(2 * REPLY_CHUNK_BYTES_MAX);
    reply.extend_from_slice(&one_item(&pk, &tape("{}")));
    let page =
        gather.ingest(&derive, (CellId(1), None), reply, &mut drop_buf).ok().expect("a leg's page");
    let held = receiver(&gather, 0).capacity();
    assert!(held <= REPLY_CHUNK_BYTES_MAX as u64, "held at {held} B, past one chunk");
    let gauge = held + page.retained_bytes();
    assert_eq!(node.query_gather_held_bytes.get(), gauge, "the capacity held and the positions");
}

/// A page's gather at `cells` cells, full at D2.3's count: a receiver a
/// leg's reply of one inline item, but the reply at `stub_place`, its leg's
/// one stub. With the stub's cell, pk and reply.
fn full_with_stub(
    node: &Rc<NodeInfo>,
    derive: &Derive,
    cells: u16,
    stub_place: u32,
) -> (Gather, CellId, Vec<u8>, ReplyHandle) {
    let mut gather = gather(node, cells);
    let mut stub = None;
    for reply in 0..crate::limits::ql_page_receivers(cells).receivers() {
        let cell = CellId(u16::try_from(reply % u32::from(cells)).expect("a cell"));
        let pk = pk_on(derive, cell);
        let bytes = if reply == stub_place { stub_at(&pk) } else { one_item(&pk, &tape("{}")) };
        let page = gather.ingest(derive, (cell, None), bytes, &mut drop_buf).ok().expect("a page");
        if let Some(Shipped::Stub { reply, .. }) = page.items().first().map(|i| i.shipped) {
            stub = Some((cell, pk, reply));
        }
    }
    let (cell, pk, handle) = stub.expect("the stub's leg");
    (gather, cell, pk, handle)
}

/// A fetched stub takes its leg's receiver (ADR-0241 D2.3): the reuse
/// arm's two steps over a page's gather at 1, 32 and 33 cells, each full at
/// D2.3's count, the stub's reply at the first place, the middle and the
/// last: a first round holds its replies in settle order, so a release that
/// vacates only the last place is caught. The stub's receiver goes back and
/// its capacity leaves the gauge; then the fetch's reply, in a buffer of two
/// chunks, is held at the stub's place within one chunk, so the page holds
/// its count and no more, and its pair is read back from there. A fetch
/// refused after the release (ADR-0241 D2.6) leaves the place empty: `held`
/// answers `Stuck` there and the gather's drop leaves the gauge at its
/// before-state. A read past one chunk is no receiver of the gather:
/// `Bound::FetchHere` takes the reply limit's receipt, which
/// `measure_fetched` alone makes. The plant `inf_canary_ql_fetch_new_receiver`
/// admits the fetch at a new place: past the count, at `hold`.
#[test]
fn a_fetched_stub_takes_its_legs_receiver() {
    for cells in [1u16, 32, 33] {
        let derive = derive(cells);
        let count = crate::limits::ql_page_receivers(cells).receivers();
        let stub_place = match cells {
            1 => 0,
            32 => count / 2,
            _ => count - 1,
        };
        let node = node();
        let (mut gather, cell, pk, handle) = full_with_stub(&node, &derive, cells, stub_place);
        assert_eq!(handle.reply(), stub_place, "cells {cells}: the stub's reply its place");
        let full = node.query_gather_held_bytes.get();
        let stub_capacity = receiver(&gather, handle.reply()).capacity();
        let into = gather.release(handle, &mut drop_buf).ok().expect("its receiver released");
        let released = node.query_gather_held_bytes.get();
        let record = LegPosition { key: b"k", pk: &pk };
        let at = FetchAt { sent: Some(record), record };
        let mut reply = Vec::with_capacity(2 * REPLY_CHUNK_BYTES_MAX);
        reply.extend_from_slice(&fetched_at(&pk, &tape(r#"{"fetched":1}"#)));
        let fetched = gather.fetch_ingest(&derive, (cell, at), (reply, into), &mut drop_buf);
        let Ok(Fetched::Inline(item)) = fetched else { panic!("cells {cells}: the fetch's item") };
        let receivers = gather.receivers.len();
        assert_eq!(receivers, count as usize, "cells {cells}: D2.3's receivers, no more");
        assert_eq!(item.reply(), handle.reply(), "cells {cells}: the fetch at its stub's place");
        assert_eq!(released, full - stub_capacity, "cells {cells}: the stub's capacity off first");
        let held = receiver(&gather, item.reply()).capacity();
        assert!(
            held <= REPLY_CHUNK_BYTES_MAX as u64,
            "cells {cells}: the fetch held past one chunk"
        );
        let on = node.query_gather_held_bytes.get();
        assert!(on >= released + held, "cells {cells}: the fetch's capacity on the gauge after");
        let item = gather.held(item).ok().expect("the fetch's item held at the stub's place");
        let mut pair = OpenReply::new(Vec::new());
        gather.write_pair(item, &mut RespWriter::new(pair.reply(), Protocol::Resp2));
        let mut want = format!("${}\r\n", pk.len()).into_bytes();
        want.extend_from_slice(&pk);
        want.extend_from_slice(b"\r\n$13\r\n{\"fetched\":1}\r\n");
        assert_eq!(pair.finish().into_bytes(), want, "cells {cells}: the fetched document's pair");
        drop(gather);
        assert_eq!(node.query_gather_held_bytes.get(), 0, "cells {cells}: nothing after its drop");
        // The fetch refused after the release: nothing held, its place empty.
        let (mut gather, cell, pk, handle) = full_with_stub(&node, &derive, cells, stub_place);
        let into = gather.release(handle, &mut drop_buf).ok().expect("its receiver released");
        let released = node.query_gather_held_bytes.get();
        let record = LegPosition { key: b"k", pk: &pk };
        let at = FetchAt { sent: Some(record), record };
        let end = LegEnd::Refused(LegRefusal::Unbound);
        let mut reply = Vec::new();
        encode_page_reply(&PageReply { end, frontier: None, items: Vec::new() }, &mut reply);
        let fetched = gather.fetch_ingest(&derive, (cell, at), (reply, into), &mut drop_buf);
        assert!(
            matches!(fetched, Err(QlFailure::Refused(LegRefusal::Unbound))),
            "cells {cells}: the fetch's refusal"
        );
        assert_eq!(node.query_gather_held_bytes.get(), released, "cells {cells}: nothing held");
        let place = gather.held(ItemHandle::new(stub_place, 0));
        assert!(matches!(place, Err(QlFailure::Stuck)), "cells {cells}: the stub's place empty");
        drop(gather);
        assert_eq!(node.query_gather_held_bytes.get(), 0, "cells {cells}: the before-state");
    }
}

/// The coordinator's own fetch read whole is held within its bound
/// (ADR-0241 D2.4), the `Bound::FetchHere` twin of
/// `a_reply_in_a_buffer_past_one_chunk_is_held_within_one`: a read of
/// 8,389,900 B or more, past half the bound, in a buffer of twice the
/// bound gives its spare bytes back where it enters. The cell's gauge and
/// its high-water read it beside the statement's receivers, and nothing of
/// it after its drop. The plant `inf_canary_ql_gather_held_doubled` keeps
/// twice its capacity: past the bound.
#[test]
fn a_whole_read_in_a_buffer_past_its_bound_is_held_within_it() {
    let rig = three_cells();
    let small = rig.key_on(0, "receipt");
    write_doc(&rig, 0, &small, r#"{"v":1}"#, None);
    let within = {
        let mut ks = rig.cells[0].plane.shared.store.borrow_mut();
        let mut store = ks.ns_store_mut(DOCS).expect("the namespace's store");
        let measured =
            crate::plane::stream_producer::measure_fetched(&mut store, &small, rig.clock.now());
        measured.expect("within the reply limit").admitted()
    };
    let derive = derive(2);
    let pk = pk_on(&derive, CellId(1));
    let node = node();
    let mut gather = gather(&node, 2);
    gather
        .ingest(&derive, (CellId(1), None), one_item(&pk, &tape("{}")), &mut drop_buf)
        .ok()
        .expect("a leg");
    let legs = node.query_gather_held_bytes.get();
    let bound =
        (crate::limits::QL_LEG_HEADER_BYTES_MAX + crate::limits::QL_FETCH_HERE_BYTES_MAX) as u64;
    assert_eq!(bound, 16_779_798, "`Bound::FetchHere`, a head and one whole document");
    let doc = tape(&format!(r#"{{"pad":"{}"}}"#, "x".repeat(8_390_000)));
    let mut reply = Vec::with_capacity(2 * bound as usize);
    reply.extend_from_slice(&fetched_at(&pk, &doc));
    assert!(reply.len() >= 8_389_900, "a read past half the bound");
    let record = LegPosition { key: b"k", pk: &pk };
    let at = FetchAt { sent: Some(record), record };
    let read = match gather.whole(&derive, (CellId(1), at), (reply, within), &mut drop_buf) {
        Ok(Fetched::Whole(read)) => read,
        Ok(_) | Err(_) => panic!("a whole read"),
    };
    let held = read.reply.capacity();
    assert!(held <= bound, "held at {held} B, past 16,779,798 B");
    assert_eq!(node.query_gather_held_bytes.get(), legs + held, "the read beside the receivers");
    assert_eq!(node.query_gather_held_bytes_max.get(), legs + held, "one statement's most");
    drop(read);
    assert_eq!(node.query_gather_held_bytes.get(), legs, "the read leaves the gauge at its drop");
}

#[test]
fn a_page_is_the_cursor_or_the_null_then_its_pairs() {
    let derive = derive(1);
    let pk = b"a".to_vec();
    let node = node();
    let mut done = gather(&node, 1);
    let reply = one_item(&pk, &tape("{}"));
    done.ingest(&derive, (CellId(0), None), reply, &mut drop_buf).ok().expect("a leg's page");
    let emitted = vec![ItemHandle::new(0, 0)];
    let done = Page { cursor: PageCursor::Done, body: Body::Rows { gather: done, emitted } };
    let body = "*2\r\n$1\r\na\r\n$2\r\n{}\r\n";
    assert_eq!(render(&done, Protocol::Resp2), format!("*2\r\n$-1\r\n{body}").into_bytes());
    assert_eq!(render(&done, Protocol::Resp3), format!("*2\r\n_\r\n{body}").into_bytes());
    let scope = CursorScope {
        statement_fp: 1,
        kind: CursorKind::IndexMerge,
        key_type: IndexKeyType::Utf8,
        ns: NsId(7),
        index: IndexId(3),
        generation: 5,
        cells: NonZeroU16::new(1).expect("cells"),
        limit: None,
    };
    let resume = CursorResume { key: b"k", pk: b"a", limit_remaining: None, cell: None };
    let token = cursor::encode(&scope, &resume).expect("a token");
    let text = token.as_str().to_owned();
    let resume = Page {
        cursor: PageCursor::Resume(token),
        body: Body::Rows { gather: gather(&node, 1), emitted: vec![] },
    };
    let want = format!("*2\r\n${}\r\n{text}\r\n*0\r\n", text.len());
    assert_eq!(render(&resume, Protocol::Resp3), want.into_bytes());
    let longest = inf_query::limits::QL_CURSOR_TEXT_MAX;
    let pairs_max = inf_query::limits::QL_PAGE_ITEMS_MAX as usize;
    assert_eq!(frame_len(longest, pairs_max), QL_PAGE_FRAME_BYTES_MAX, "the frame's bound");
}

/// `LIMIT` left is the statement's less what the page emitted: spent or
/// passed it is the page's `Stuck`, never a leg sent with no `LIMIT`.
#[test]
fn a_leg_with_its_limit_spent_or_passed_is_stuck_not_unlimited() {
    let ask = |limit| Ask { program: b"p", chunk: QL_PAGE_ITEMS, limit: NonZeroU32::new(limit) };
    let limit_of = |leg: QueryLeg<'_>| match leg {
        QueryLeg::Range { limit, .. } => limit,
        QueryLeg::Count { .. } | QueryLeg::Fetch { .. } | QueryLeg::Scan { .. } => {
            panic!("a page's leg is a range leg")
        }
    };
    let three = ask(3);
    assert_eq!(three.leg(None, 2).map(limit_of).ok(), Some(NonZeroU32::new(1)));
    assert!(matches!(three.leg(None, 3), Err(QlFailure::Stuck)), "spent");
    assert!(matches!(three.leg(None, 4), Err(QlFailure::Stuck)), "passed");
    assert!(matches!(three.leg(None, u32::MAX), Err(QlFailure::Stuck)), "underflow");
    let none = ask(0);
    assert_eq!(none.leg(None, u32::MAX).map(limit_of).ok(), Some(None), "no LIMIT stays none");
}

/// A leg is asked for two pages over the cells, rounded up. A build under
/// `inf_measure_full_legs` is red here, so no flags that carry that cfg pass
/// the suite.
#[test]
fn a_leg_is_asked_two_pages_over_the_cells() {
    let page = QL_PAGE_ITEMS.get();
    for (cells, share) in [(1, 2 * page), (3, 67), (8, 25), (64, 4), (201, 1)] {
        let cells = NonZeroU16::new(cells).expect("cells");
        assert_eq!(leg_items(cells).map(NonZeroU32::get), Some(share), "{cells} cells");
    }
}

/// One failure of each rank, 0 to 4.
fn of_rank(rank: u8) -> QlFailure {
    match rank {
        0 => QlFailure::Refused(LegRefusal::CapacityBusy),
        1 => QlFailure::Refused(LegRefusal::LimitReached),
        2 => QlFailure::Refused(LegRefusal::NotReady),
        3 => QlFailure::Refused(LegRefusal::Unbound),
        _ => QlFailure::LegInternal,
    }
}

fn exhausted(cell: u16) -> Option<Result<LegPage, QlFailure>> {
    let page = LegPage::new(CellId(cell), PageEnd::Exhausted, vec![], None, None).expect("a leg");
    Some(Ok(page))
}

/// A refused round answers its highest rank, the first in cell order of
/// it, over every ordered pair of ranks, a page between them (a
/// `LimitReached` beside a `CapacityBusy` never answers `TRYAGAIN`). The
/// plant `inf_canary_ql_round_rank_first` keeps the first failure: red.
#[test]
fn a_refused_round_answers_its_highest_rank_first_in_cell_order() {
    for first in 0..=4u8 {
        for second in 0..=4u8 {
            let answers = vec![Some(Err(of_rank(first))), exhausted(1), Some(Err(of_rank(second)))];
            let kept = fold(answers, &mut |_| {}).expect_err("a refused round");
            assert_eq!(kept.rank(), first.max(second), "ranks {first}, {second}");
        }
    }
    let tie = vec![Some(Err(QlFailure::LegInternal)), Some(Err(QlFailure::Stuck))];
    let kept = fold(tie, &mut |_| {}).expect_err("a refused round");
    assert!(matches!(kept, QlFailure::LegInternal), "the first in cell order of a rank");
    assert_eq!(fold(vec![exhausted(0), exhausted(1)], &mut |_| {}).map(|l| l.len()).ok(), Some(2));
}

/// Every failure `fold` does not keep gives its reply buffer back: a peer's
/// relayed error and a send's refusal alike, displaced or never kept.
#[test]
fn a_failure_the_fold_drops_gives_its_buffer_back() {
    let peer = |line: &[u8]| {
        let reply = OwnedReply::received(line.to_vec(), ReplyOutcome::Error).expect("bytes");
        QlFailure::Leg(LegLine::Peer(reply))
    };
    let send = |line: &[u8]| {
        QlFailure::Send(OwnedReply::received(line.to_vec(), ReplyOutcome::Error).expect("bytes"))
    };
    let answers = vec![
        Some(Err(of_rank(0))),
        Some(Err(peer(b"-ERR one\r\n"))),
        Some(Err(send(b"-ERR two\r\n"))),
        Some(Err(peer(b"-ERR three\r\n"))),
    ];
    let mut recycled = Vec::new();
    let kept = fold(answers, &mut |buf| recycled.push(buf)).expect_err("a refused round");
    assert!(matches!(&kept, QlFailure::Leg(LegLine::Peer(r)) if r.bytes() == b"-ERR one\r\n"));
    assert_eq!(recycled, vec![b"-ERR two\r\n".to_vec(), b"-ERR three\r\n".to_vec()]);
    let mut recycled = Vec::new();
    let answers = vec![Some(Err(send(b"-ERR low\r\n"))), Some(Err(QlFailure::LegInternal))];
    let kept = fold(answers, &mut |buf| recycled.push(buf)).expect_err("a refused round");
    assert!(matches!(kept, QlFailure::Send(_)), "the first of rank 3 is kept");
    assert!(recycled.is_empty(), "a kept failure's buffer is the reply's");
}

/// A count page is the cursor or the null, then `[count, scanned]`, the same
/// bytes in both protocols but for the null. The plant
/// `inf_canary_ql_count_swapped` writes `scanned` first: this goes red.
#[test]
fn a_count_page_is_the_cursor_then_its_count_then_what_it_scanned() {
    let done = Page { cursor: PageCursor::Done, body: Body::Count { count: 3, scanned: 2 } };
    assert_eq!(render(&done, Protocol::Resp2), b"*2\r\n$-1\r\n*2\r\n:3\r\n:2\r\n".to_vec());
    assert_eq!(render(&done, Protocol::Resp3), b"*2\r\n_\r\n*2\r\n:3\r\n:2\r\n".to_vec());
    let longest =
        Page { cursor: PageCursor::Done, body: Body::Count { count: u32::MAX, scanned: u32::MAX } };
    // The null's 5 bytes give way to the longest cursor's bulk, 1,777 B.
    let null_page = render(&longest, Protocol::Resp2).len();
    assert_eq!(null_page - 5 + 1_777, QL_COUNT_PAGE_BYTES_MAX, "the fixed shape's bound");
}

/// A count page at its longest: a position of an `ORDERED_KEY_MAX` key and a
/// `MAX_KEY_LEN` pk on its cell is a token of `QL_CURSOR_TEXT_MAX`
/// characters, and the page `QL_COUNT_PAGE_BYTES_MAX` bytes.
#[test]
fn a_count_page_at_its_longest_cursor_is_its_bound() {
    let scope = CursorScope {
        statement_fp: 1,
        kind: CursorKind::IndexCount,
        key_type: IndexKeyType::Utf8,
        ns: NsId(7),
        index: IndexId(3),
        generation: 5,
        cells: NonZeroU16::new(2).expect("cells"),
        limit: None,
    };
    let (key, pk) = (vec![b'k'; inf_store::ORDERED_KEY_MAX], vec![b'p'; inf_store::MAX_KEY_LEN]);
    let at = OrderKey { key, entry_ref: inf_store::PkRef::from_key_hash(1), cell: CellId(1), pk };
    let cursor = PageCursor::of_count(Some((CellId(1), at)), &scope).ok().expect("a token");
    let PageCursor::Resume(token) = &cursor else { panic!("a count page with a cursor") };
    assert_eq!(token.as_bytes().len(), inf_query::limits::QL_CURSOR_TEXT_MAX, "`$1768`");
    let page = Page { cursor, body: Body::Count { count: u32::MAX, scanned: u32::MAX } };
    assert_eq!(render(&page, Protocol::Resp2).len(), QL_COUNT_PAGE_BYTES_MAX);
}

const DOCS: NsId = NsId(21);
const BY_V: IndexId = IndexId(1);

/// A three-cell rig whose `docs` namespace holds `{"v":v}` under two keys a
/// cell, and a `$.v` index `Ready` and converged over them on every cell.
fn three_cells() -> Rig {
    indexed_cells(3, None)
}

/// [`three_cells`]'s namespace and index over `cells` cells, every cell but
/// `unready` flipped to `Ready` (ADR-0216 D7): that one's flip is the test's.
fn indexed_cells(cells: u16, unready: Option<CellId>) -> Rig {
    let spec = NsSpec {
        id: DOCS,
        name: b"docs".to_vec(),
        mode: NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    };
    let rig = Rig::with_namespaces(cells, &[spec]);
    let now = rig.clock.now();
    let path = inf_doc::path::compile(b"$.v").expect("path").as_bytes().to_vec();
    for cell in 0..cells {
        let docs: Vec<(Vec<u8>, i64)> = rig
            .keys_on(cell, "doc", 2)
            .into_iter()
            .zip(0..)
            .map(|(k, i)| (k, 2 * i64::from(cell) + i))
            .collect();
        let mut ks = rig.cells[usize::from(cell)].plane.shared.store.borrow_mut();
        for (key, v) in &docs {
            let doc = tape(&format!(r#"{{"v":{v}}}"#));
            let doc = CanonicalDoc::validate(&doc).expect("canonical");
            let mut store = ks.ns_store_mut(DOCS).expect("the namespace's store");
            store.json_set(key, &doc, JsonSetOptions::default(), now).expect("set");
        }
        let (name, program) = (b"by-v".to_vec(), path.clone());
        let (key_type, state) = (IndexKeyType::I64, IndexState::Declared);
        let spec = IndexSpec { id: BY_V, generation: 1, ns: DOCS, name, program, key_type, state };
        ks.idx_create(spec).expect("declare");
        ks.idx_set_catalog_state(BY_V, IndexState::Backfilling).expect("edge");
        if unready != Some(CellId(cell)) {
            ks.idx_set_catalog_state(BY_V, IndexState::Ready).expect("edge");
        }
        ks.idx_set_converged(DOCS, BY_V);
        for (key, v) in &docs {
            // The entry's ref is the cell's keyed hash of its key, as the
            // view derives a position's.
            let at = PkRef::from_key_hash(ks.hasher().hash(key));
            let mut enc = IndexKeyBuf::new();
            index_key_encode(IndexKeyType::I64, IndexScalar::I64(*v), &mut enc).expect("i64");
            ks.idx_tree_insert(DOCS, BY_V, enc.as_bytes(), at).expect("attached").expect("put");
        }
    }
    rig
}

/// `INF.QL statement` on cell 0 by a task of `units` gate units, every
/// cell run a round between polls until it answers.
fn ql_under(rig: &mut Rig, units: u32, statement: &[u8]) -> Vec<u8> {
    ql_reply_under(rig, units, statement).into_bytes()
}

/// [`ql_under`]'s whole reply, its outcome with it.
fn ql_reply_under(rig: &mut Rig, units: u32, statement: &[u8]) -> OwnedReply {
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let units = shared.gate.borrow().units(units).expect("a task's units");
    let argv: [&[u8]; 2] = [b"INF.QL", statement];
    // A rig's statements send no fetch, so no stream entry is taken.
    let conn = ConnKey { slot: 0, generation: 0 };
    let mut window = Window::for_test();
    let caller = (&mut window, conn);
    let mut answer = pin!(ql(&shared, &units, caller, Protocol::Resp2, &argv));
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..64 {
        if let Poll::Ready(reply) = answer.as_mut().poll(&mut cx) {
            return match reply.expect("a vacant slot holds nothing") {
                QlReply::Whole(reply) => reply,
                QlReply::Streamed(_) => panic!("a rig's page streams nothing"),
            };
        }
        rig.rounds(1);
    }
    panic!("the statement never answered");
}

/// What a statement holds at every suspension is receivers of one chunk
/// (ADR-0241 D2.4, D2.5): `ql` pinned on the three-cell rig, every cell run
/// a round between polls, over a page whose first item in T is the
/// coordinator's own stub, a document of 1 MiB read whole and written in
/// the step that read it. At each `Pending`, `query_gather_held_bytes` reads
/// at most 2 × 5 × 65,536 = 655,360 B, D2.3's five receivers at three cells
/// with their positions. The control is the same statement with that
/// document within one leg; the liveness, the first `Pending` reading above
/// 0. The plant `inf_canary_ql_fetch_here_across_yield` yields once holding
/// the read: a `Pending` past the bound.
#[test]
fn a_statement_holds_one_chunk_a_receiver_at_every_suspension() {
    for (pad, label) in [(16, "within one leg"), (1 << 20, "the own stub of 1 MiB")] {
        let mut rig = three_cells();
        let pk = rig.key_on(0, "first");
        write_doc(&rig, 0, &pk, &format!(r#"{{"v":-1,"pad":"{}"}}"#, "x".repeat(pad)), None);
        let shared = Rc::clone(&rig.cells[0].plane.shared);
        let units = shared.gate.borrow().units(32).expect("a task's units");
        let argv: [&[u8]; 2] = [b"INF.QL", b"SELECT * FROM docs WHERE v >= -1"];
        let conn = ConnKey { slot: 0, generation: 0 };
        let mut readings = Vec::new();
        let reply = {
            let mut window = Window::for_test();
            let caller = (&mut window, conn);
            let mut answer = pin!(ql(&shared, &units, caller, Protocol::Resp2, &argv));
            let mut cx = Context::from_waker(Waker::noop());
            let mut polls = 0..64;
            loop {
                assert!(polls.next().is_some(), "{label}: the statement never answered");
                match answer.as_mut().poll(&mut cx) {
                    Poll::Ready(Ok(QlReply::Whole(reply))) => break reply.into_bytes(),
                    Poll::Ready(Ok(QlReply::Streamed(_))) => {
                        panic!("{label}: a rig's page streams")
                    }
                    Poll::Ready(Err(hold)) => panic!("{label}: held for {hold:?}"),
                    Poll::Pending => readings.push(shared.node.query_gather_held_bytes.get()),
                }
                rig.rounds(1);
            }
        };
        assert!(readings.first().is_some_and(|&held| held > 0), "{label}: no live reading");
        for held in readings {
            assert!(held <= 655_360, "{label}: {held} B held at a Pending, past 655,360 B");
        }
        // Engagement: the whole read's page is its one pair, the document.
        let whole = reply.len() > 1 << 20;
        assert_eq!(whole, pad > 1 << 19, "{label}: the page {} B", reply.len());
        assert_eq!(shared.node.query_gather_held_bytes.get(), 0, "{label}: held after the page");
    }
}

/// A first round at three cells by a task of one gate unit (ADR-0177 D4):
/// the second peer's send meets `NoUnit` with the first leg in flight,
/// settles that leg and sends again, so the page is the one a task of 32
/// units answers, its control. The plant
/// `inf_canary_ql_first_round_no_unit_refuses` answers the send's line.
#[test]
fn a_first_round_under_one_unit_settles_its_oldest_leg_and_sends_again() {
    let mut rig = three_cells();
    let statement = b"SELECT * FROM docs WHERE v >= 0";
    let wide = ql_under(&mut rig, crate::limits::GATE_UNITS_PER_CONN_TASK, statement);
    let shown = String::from_utf8_lossy(&wide).into_owned();
    assert!(wide.starts_with(b"*2\r\n$-1\r\n*12\r\n"), "six pairs and the null: {shown}");
    let narrow = ql_under(&mut rig, 1, statement);
    assert_eq!(narrow, wide, "the page under one unit is the page under 32");
}

/// Each failure's arm, so the rows below are held to cover every one: a
/// new variant does not compile here until it has an arm, and `ARMS` and
/// a row follow it.
fn arm(failure: &QlFailure) -> usize {
    match failure {
        QlFailure::Syntax => 0,
        QlFailure::Statement(_) => 1,
        QlFailure::Cursor(CursorRefusal::BadCursor) => 2,
        QlFailure::Cursor(CursorRefusal::StaleCursor) => 3,
        QlFailure::Refused(LegRefusal::Unbound) => 4,
        QlFailure::Refused(LegRefusal::CapacityBusy) => 5,
        QlFailure::Refused(LegRefusal::LimitReached) => 6,
        QlFailure::Leg(LegLine::Here(_)) => 7,
        QlFailure::Leg(LegLine::Peer(_)) => 8,
        QlFailure::LegInternal => 9,
        QlFailure::Stuck => 10,
        QlFailure::Send(_) => 11,
        QlFailure::ScanBusy => 12,
        QlFailure::Cursor(CursorRefusal::ScanRestart) => 13,
        QlFailure::Refused(LegRefusal::NotReady) => 14,
    }
}

const ARMS: usize = 15;

/// A reply a peer or a send answered whole: an error line, outcome `Error`.
fn kept(line: &[u8]) -> OwnedReply {
    OwnedReply::received(line.to_vec(), ReplyOutcome::Error).expect("bytes")
}

/// Every failure and the bytes it answers, one row an arm or more.
fn every_failure(
    shared: &Shared<impl PlaneObserver, impl SegmentFs + Clone>,
) -> Vec<(QlFailure, Vec<u8>)> {
    let Err(error) = compile(b"SELECT", &Catalog(&shared.store.borrow())) else {
        panic!("a statement the compiler refuses");
    };
    let statement = format!("-ERR {error}\r\n").into_bytes();
    let line = |text: &str| text.as_bytes().to_vec();
    vec![
        (QlFailure::Syntax, line("-ERR syntax error\r\n")),
        (QlFailure::Statement(error), statement),
        (QlFailure::Cursor(CursorRefusal::BadCursor), line("-ERR invalid cursor\r\n")),
        (
            QlFailure::Cursor(CursorRefusal::StaleCursor),
            line("-ERR stale query, re-issue the statement\r\n"),
        ),
        (
            QlFailure::Cursor(CursorRefusal::ScanRestart),
            line("-ERR scan restarted, re-issue the statement\r\n"),
        ),
        (
            QlFailure::Refused(LegRefusal::Unbound),
            line("-ERR stale query, re-issue the statement\r\n"),
        ),
        // A statement of no index: no leg of one answers it.
        (QlFailure::Refused(LegRefusal::NotReady), line("-ERR internal: query leg\r\n")),
        (QlFailure::Refused(LegRefusal::CapacityBusy), line("-TRYAGAIN index capacity in use\r\n")),
        (QlFailure::Refused(LegRefusal::LimitReached), line("-ERR index limit reached\r\n")),
        (
            QlFailure::Leg(LegLine::Here("ERR predicate fuel exhausted")),
            line("-ERR predicate fuel exhausted\r\n"),
        ),
        (
            QlFailure::Leg(LegLine::Peer(kept(b"-ERR predicate fuel exhausted\r\n"))),
            line("-ERR predicate fuel exhausted\r\n"),
        ),
        (QlFailure::LegInternal, line("-ERR internal: query leg\r\n")),
        (QlFailure::Stuck, line("-ERR internal: query page\r\n")),
        (
            QlFailure::Send(kept(b"-ERR cross-cell execution failed\r\n")),
            line("-ERR cross-cell execution failed\r\n"),
        ),
        (QlFailure::ScanBusy, line("-TRYAGAIN scan capacity in use\r\n")),
    ]
}

/// Every failure answers its line byte for byte, in RESP2 and RESP3, as
/// its reply's top-level frame, so its outcome is `Error`; a reply a peer
/// or a send answered whole moves as itself, outcome and all, never pasted
/// into a reply whose outcome reads `Success`. The plant
/// `inf_canary_ql_kept_reply_pasted` pastes it: its outcome reads `Success`.
#[test]
fn every_failure_answers_its_line_with_outcome_error() {
    let rig = Rig::with_namespaces(1, &[]);
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    for proto in [Protocol::Resp2, Protocol::Resp3] {
        let mut arms = [false; ARMS];
        for (failure, want) in every_failure(&shared) {
            let at = arm(&failure);
            arms[at] = true;
            let reply = failure.into_reply(&shared, proto);
            let shown = String::from_utf8_lossy(reply.bytes()).into_owned();
            assert_eq!(reply.bytes(), want, "arm {at}, {proto:?}: {shown}");
            assert_eq!(
                reply.outcome(),
                ReplyOutcome::Error,
                "arm {at}, {proto:?}: answered as an error: {shown}"
            );
        }
        assert!(arms.iter().all(|&hit| hit), "a row for every arm: {arms:?}");
    }
}

/// Each cursor refusal answers a line no other one answers (ADR-0172 D1),
/// so a stale index cursor and a restarted scan are told apart; the rows
/// hold every refusal, as `arm`'s match and the test above hold them.
#[test]
fn each_cursor_refusal_answers_its_own_line() {
    let rig = Rig::with_namespaces(1, &[]);
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let mut lines: Vec<Vec<u8>> = every_failure(&shared)
        .into_iter()
        .filter(|(failure, _)| matches!(failure, QlFailure::Cursor(_)))
        .map(|(_, line)| line)
        .collect();
    let rows = lines.len();
    lines.sort();
    lines.dedup();
    assert_eq!(lines.len(), rows, "two cursor refusals share a line: {lines:?}");
}

/// A peer leg's error reply, as the fabric hands it over (outcome `Error`),
/// is settled as the leg's line and answered as itself: the same bytes and
/// outcome `Error` as it reaches the pump, never a `Success` that a nesting
/// `EXEC`, a script or the error accounting would take for a page. The
/// plant `inf_canary_ql_kept_reply_pasted` pastes it: `Success`.
#[test]
fn a_peer_legs_error_reaches_the_pump_as_an_error() {
    let rig = Rig::with_namespaces(2, &[]);
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let mut gather = gather(&node(), 2);
    let line = b"-ERR predicate fuel exhausted\r\n";
    let settled = gather.settle(&shared, CellId(1), OwnedOutcome::Reply(kept(line)), None);
    let Err(failure) = settled else { panic!("a peer's error is the leg's line") };
    assert!(matches!(failure, QlFailure::Leg(LegLine::Peer(_))));
    let reply = failure.into_reply(&shared, Protocol::Resp3);
    assert_eq!(reply.bytes(), line);
    assert_eq!(reply.outcome(), ReplyOutcome::Error, "the relayed line is an error");
    assert!(gather.receivers.is_empty(), "an error is no receiver");
}

/// A round with the index closed on one cell (a stale entry its read meets,
/// `CapacityBusy`) and parked on another (`LimitReached`) answers the
/// higher rank's line: a `LimitReached` beside a `CapacityBusy` never
/// answers `TRYAGAIN`, since no retry passes a parked index.
#[test]
fn a_round_closed_on_one_cell_and_parked_on_another_answers_the_limit() {
    let mut rig = three_cells();
    {
        let mut ks = rig.cells[1].plane.shared.store.borrow_mut();
        let gone = PkRef::from_key_hash(inf_foundation::KeyHasher::default().hash(b"doc:gone"));
        let mut enc = IndexKeyBuf::new();
        index_key_encode(IndexKeyType::I64, IndexScalar::I64(3), &mut enc).expect("i64");
        ks.idx_tree_insert(DOCS, BY_V, enc.as_bytes(), gone).expect("attached").expect("put");
    }
    {
        let mut ks = rig.cells[2].plane.shared.store.borrow_mut();
        assert!(ks.idx_park_by_mark((DOCS, BY_V, 1), CellId(0)), "cell 2's copy parks");
    }
    let reply = ql_reply_under(
        &mut rig,
        crate::limits::GATE_UNITS_PER_CONN_TASK,
        b"SELECT * FROM docs WHERE v >= 0",
    );
    let shown = String::from_utf8_lossy(reply.bytes()).into_owned();
    assert_eq!(reply.bytes(), b"-ERR index limit reached\r\n", "the round's line: {shown}");
}

/// A stub's fetch at `cell`'s peer arm, sent from cell 0: its staged reply's
/// bytes, or `None` for the peer's protocol refusal.
fn stub_fetch(rig: &Rig, cell: u16, program: &[u8], key: &[u8], pk: &[u8]) -> Option<Vec<u8>> {
    let at = Some(inf_fabric::LegPosition { key, pk });
    let op = Op::QueryOp { token: FabricToken(1), leg: QueryLeg::Fetch { program, at } };
    let mut scratch = ReplyStream::new(Vec::new());
    let (mut staged, mut orphans) = (Vec::new(), 0u64);
    let peer = &rig.cells[usize::from(cell)].plane.shared;
    let now = rig.clock.now();
    crate::plane::fabric::handle_fabric_op(
        peer,
        now,
        CellId(0),
        op,
        &mut scratch,
        &mut staged,
        &mut orphans,
    );
    match staged.as_slice() {
        [(_, _, StagedReply::Bytes(start, end, _))] => {
            Some(scratch.as_bytes()[*start..*end].to_vec())
        }
        [(_, _, StagedReply::Refused)] => None,
        other => panic!("one staged reply, bytes or refused: {}", other.len()),
    }
}

/// A stub's fetch on its pk's owner (ADR-0237 D8.2 to D8.4): the entry
/// `(k, ref(pk))` and its member `pk` alone, judged at the read. A match is
/// its one inline item at `(k, pk)`; a version rewritten so the residual
/// refuses it is read and rejected, its position alone, and the page goes
/// on; a `k` that names no entry of `pk` is absent; a key outside the range
/// and a `pk` off the peer are its protocol refusal. The plant
/// `inf_canary_ql_fetch_unjudged` skips the residual: the rewritten
/// version is served.
#[test]
fn a_peer_stub_fetch_reads_its_member_and_judges_it_at_the_read() {
    use inf_fabric::{LegPosition, decode_fetch_reply};
    let rig = three_cells();
    // A write to an indexed store, inside its index bracket.
    let set = |key: &[u8], text: &str| {
        let mut ks = rig.cells[1].plane.shared.store.borrow_mut();
        let doc = tape(text);
        let doc = CanonicalDoc::validate(&doc).expect("canonical");
        ks.idx_bracket_enter(DOCS).expect("enter");
        let bracket = ks.idx_bracket_begin(DOCS, &[key], None).expect("begin");
        let mut store = ks.ns_store_mut(DOCS).expect("the namespace's store");
        store.json_set(key, &doc, JsonSetOptions::default(), rig.clock.now()).expect("set");
        ks.idx_bracket_commit(DOCS, bracket);
        ks.idx_bracket_exit(DOCS);
    };
    let encoded = |v: i64| {
        let mut buf = IndexKeyBuf::new();
        index_key_encode(IndexKeyType::I64, IndexScalar::I64(v), &mut buf).expect("i64");
        buf.as_bytes().to_vec()
    };
    let program = {
        let ks = rig.cells[1].plane.shared.store.borrow();
        let statement = b"SELECT * FROM docs WHERE v >= 0 AND keep = 1";
        compile(statement, &Catalog(&ks)).expect("compiles").program.as_bytes().to_vec()
    };
    // Cell 1's first document holds `v` 2; its entry's key is 2's.
    let pk = rig.keys_on(1, "doc", 2).remove(0);
    let k = encoded(2);
    let at = LegPosition { key: &k, pk: &pk };
    // The index key is unchanged by each rewrite, so its entry stands.
    set(&pk, r#"{"v":2,"keep":1}"#);
    let matched = stub_fetch(&rig, 1, &program, &k, &pk).expect("a fetch's page");
    let page = decode_fetch_reply(&matched, at).expect("its record");
    assert_eq!((page.end, page.frontier, page.items.len()), (LegEnd::Exhausted, Some(at), 1));
    set(&pk, r#"{"v":2,"keep":0}"#);
    let rejected = stub_fetch(&rig, 1, &program, &k, &pk).expect("a fetch's page");
    let page = decode_fetch_reply(&rejected, at).expect("its record");
    assert_eq!(
        (page.end, page.frontier, page.items.len()),
        (LegEnd::Exhausted, Some(at), 0),
        "rewritten to fail the residual: read and rejected, no item",
    );
    let moved = encoded(3);
    let absent = stub_fetch(&rig, 1, &program, &moved, &pk).expect("a fetch's page");
    assert_eq!(absent, b"\x00\x00\x00", "no entry `(k, ref(pk))`: absent");
    let below = encoded(-1);
    assert_eq!(stub_fetch(&rig, 1, &program, &below, &pk), None, "a key outside the range");
    let theirs = rig.keys_on(0, "doc", 1).remove(0);
    assert_eq!(stub_fetch(&rig, 1, &program, &k, &theirs), None, "a pk off the peer");
}

/// `json` written at `key` on `cell` inside its index bracket, live until
/// `deadline` if one is named.
fn write_doc(rig: &Rig, cell: u16, key: &[u8], json: &str, deadline: Option<Nanos>) {
    let mut ks = rig.cells[usize::from(cell)].plane.shared.store.borrow_mut();
    let doc = tape(json);
    let doc = CanonicalDoc::validate(&doc).expect("canonical");
    let expire = deadline.map_or(inf_store::SetExpire::Clear, inf_store::SetExpire::At);
    let opts = JsonSetOptions { expire, ..JsonSetOptions::default() };
    ks.idx_bracket_enter(DOCS).expect("enter");
    let bracket = ks.idx_bracket_begin(DOCS, &[key], None).expect("begin");
    let mut store = ks.ns_store_mut(DOCS).expect("the namespace's store");
    store.json_set(key, &doc, opts, rig.clock.now()).expect("set");
    ks.idx_bracket_commit(DOCS, bracket);
    ks.idx_bracket_exit(DOCS);
}

/// `key` deleted on `cell` inside its index bracket.
fn delete_doc(rig: &Rig, cell: u16, key: &[u8]) {
    let mut ks = rig.cells[usize::from(cell)].plane.shared.store.borrow_mut();
    ks.idx_bracket_enter(DOCS).expect("enter");
    let bracket = ks.idx_bracket_begin(DOCS, &[key], None).expect("begin");
    let mut store = ks.ns_store_mut(DOCS).expect("the namespace's store");
    assert!(store.del(key, rig.clock.now()), "deleted");
    ks.idx_bracket_commit(DOCS, bracket);
    ks.idx_bracket_exit(DOCS);
}

/// `v`'s index key.
fn v_key(v: i64) -> Vec<u8> {
    let mut buf = IndexKeyBuf::new();
    index_key_encode(IndexKeyType::I64, IndexScalar::I64(v), &mut buf).expect("i64");
    buf.as_bytes().to_vec()
}

/// A documents program over every `v` at `generation`, no residual.
fn every_v(generation: u64) -> Vec<u8> {
    use inf_query::access::{Access, RangeEdge, encode};
    let (lo, hi) = (RangeEdge::Unbounded, RangeEdge::Unbounded);
    let step =
        AccessStep::IndexRange { index: BY_V, generation, key_type: IndexKeyType::I64, lo, hi };
    let access =
        Access { ns: DOCS, projection: Projection::Documents, limit: None, step, residual: None };
    encode(&access).expect("a valid program").as_bytes().to_vec()
}

/// A forced-collision key (ADR-0232 D3): every `member` has one hash, so
/// two are aliases of one ref, and the shared hashtag routes them to one
/// cell.
fn collided(member: u8) -> Vec<u8> {
    let mut key = [0u8; 48];
    key[..16].copy_from_slice(inf_store::COLLISION_KEY_PREFIX);
    key[16..32].copy_from_slice(&[7; 16]);
    key[32..].copy_from_slice(&[member; 16]);
    key.to_vec()
}

/// A stub's fetch reads its own member at the read's clock (ADR-0237 D8.2
/// to D8.4), each row on the peer's own clock with no round run, so no
/// expiry pass reaps a record before its read:
/// - a member gone while an alias of its ref holds `k` (a forced ref
///   collision, the entry standing for the alias) is absent: the member
///   is found by its full key, never as its group's first;
/// - a member deleted, its entry with it, is absent (a base row: with no
///   entry no plant serves it);
/// - a member past its deadline is absent, where before it it is its item;
/// - a binding gone answers its gate's refusal, `Refused` by its class.
///
/// Planted, each row is red alone: `inf_canary_ql_fetch_any_member` serves
/// the alias, `inf_canary_leg_serves_expired` the expired member, and
/// `inf_canary_ql_fetch_refused_absent` answers the refusal as absent.
#[test]
fn a_peer_stub_fetch_reads_its_own_member_at_the_reads_clock() {
    use inf_fabric::{LegPosition, LegRefusal, decode_fetch_reply};
    let rig = three_cells();
    let program = every_v(1);
    let fetch = |cell: u16, k: &[u8], pk: &[u8]| {
        stub_fetch(&rig, cell, &program, k, pk).expect("a fetch's page")
    };
    let (gone, holder) = (collided(b'a'), collided(b'b'));
    let router = rig.cells[0].plane.shared.router;
    let peer = router.cell_of(inf_store::SlotRouter::slot_of(&gone)).0;
    let hash = |key: &[u8]| inf_foundation::KeyHasher::default().hash(key);
    assert_eq!(hash(&gone), hash(&holder), "the oracle collides the pair");
    let k = v_key(50);
    write_doc(&rig, peer, &gone, r#"{"v":50}"#, None);
    write_doc(&rig, peer, &holder, r#"{"v":50}"#, None);
    let at = LegPosition { key: &k, pk: &gone };
    let both = fetch(peer, &k, &gone);
    let both = decode_fetch_reply(&both, at).expect("its record");
    assert_eq!(both.items.len(), 1, "a member of a group of two is its item");
    delete_doc(&rig, peer, &gone);
    let aliased = fetch(peer, &k, &gone);
    assert_eq!(aliased, b"\x00\x00\x00", "gone while an alias holds its entry: absent");
    // Deleted with its entry: no entry `(k, ref(pk))`, absent.
    let deleted = rig.keys_on(1, "doc", 2).remove(1);
    let k3 = v_key(3);
    delete_doc(&rig, 1, &deleted);
    assert_eq!(fetch(1, &k3, &deleted), b"\x00\x00\x00", "deleted: absent");
    // A member past its deadline, read on the peer's clock before any reap.
    let expiring = rig.keys_on(1, "exp", 1).remove(0);
    let now = rig.clock.now();
    let deadline = Nanos(now.0 + 10_000_000);
    write_doc(&rig, 1, &expiring, r#"{"v":40}"#, Some(deadline));
    let k40 = v_key(40);
    let peer_now = &rig.cells[1].plane.shared.now;
    peer_now.set(Nanos(deadline.0 - 1_000_000));
    let at = LegPosition { key: &k40, pk: &expiring };
    let live = fetch(1, &k40, &expiring);
    let live = decode_fetch_reply(&live, at).expect("its record");
    assert_eq!(live.items.len(), 1, "before its deadline: its item");
    peer_now.set(Nanos(deadline.0 + 1_000_000));
    let expired = fetch(1, &k40, &expiring);
    peer_now.set(now);
    assert_eq!(expired, b"\x00\x00\x00", "past its deadline at the read: absent");
    // The binding gone: a program of the index's next generation.
    let pk = rig.keys_on(1, "doc", 2).remove(0);
    let k2 = v_key(2);
    let unbound = stub_fetch(&rig, 1, &every_v(2), &k2, &pk).expect("a fetch's page");
    let at = LegPosition { key: &k2, pk: &pk };
    let page = decode_fetch_reply(&unbound, at).expect("a refused end");
    let shape = (page.end, page.frontier, page.items.len());
    assert_eq!(shape, (LegEnd::Refused(LegRefusal::Unbound), None, 0), "the gate's refusal");
}

/// Polls `future` with every cell run a round between polls until it is
/// ready.
fn polled<T>(rig: &mut Rig, future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..64 {
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
        rig.rounds(1);
    }
    panic!("the future never answered");
}

/// A stub's fetch from the coordinator to a peer (ADR-0237 D8.4, D8.5): a
/// document that now fits one leg's bytes (a stub shrunk under one leg
/// since its leg) is the peer's inline item, held from its reply under one
/// chunk and written as its pair, the document's own text; a binding gone
/// at the peer is the gate's refusal, answered as the statement's line,
/// never an absent record. The plants: `inf_canary_ql_fetch_inline_dropped`
/// reads a peer's inline item as nothing, `inf_canary_ql_fetch_refused_absent`
/// answers the refusal as absent.
#[test]
fn a_stub_fetch_from_a_peer_holds_its_inline_item_or_answers_its_refusal() {
    use inf_fabric::LegPosition;
    let mut rig = three_cells();
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let units = shared.gate.borrow().units(32).expect("a task's units");
    let mut entry = HeldEntry::take(&shared, ConnKey { slot: 0, generation: 0 });
    let pk = rig.keys_on(1, "doc", 2).remove(0);
    let k = v_key(2);
    write_doc(&rig, 1, &pk, &format!(r#"{{"v":2,"pad":"{}"}}"#, "x".repeat(70_000)), None);
    write_doc(&rig, 1, &pk, r#"{"v":2,"small":true}"#, None);
    let record = LegPosition { key: &k, pk: &pk };
    let at = FetchAt { sent: Some(record), record };
    let (program, stale) = (every_v(1), every_v(2));
    let mut gather = gather(&node(), 3);
    let fetched = polled(
        &mut rig,
        gather.fetch(
            &shared,
            &units,
            (&mut entry, Protocol::Resp2),
            (CellId(1), AdmitAt::New),
            &program,
            at,
        ),
    );
    let handle = match fetched {
        Ok(Fetched::Inline(handle)) => handle,
        Ok(Fetched::Nothing) => panic!("a peer's inline item read as nothing"),
        Ok(Fetched::Stream(_) | Fetched::Whole(_)) => panic!("an item within one leg read whole"),
        Err(_) => panic!("a peer's inline item refused"),
    };
    let pair = receiver(&gather, handle.reply()).pair(handle.item());
    let mut text = Vec::new();
    serialize_into(&pair.doc, &SerializeOpts::default(), &mut text);
    assert_eq!((pair.pk, &text[..]), (&pk[..], &br#"{"v":2,"small":true}"#[..]), "its pair");
    let refused = polled(
        &mut rig,
        gather.fetch(
            &shared,
            &units,
            (&mut entry, Protocol::Resp2),
            (CellId(1), AdmitAt::New),
            &stale,
            at,
        ),
    );
    let Err(failure) = refused else { panic!("a refused fetch answered a record") };
    assert_eq!(arm(&failure), 4, "the gate's refusal, its class `Unbound`");
    gather.recycle(&shared);
}

/// What a fetch answered: absent, its inline item, a stream, or a failure
/// by its `arm`.
#[derive(Debug, PartialEq)]
enum Answered {
    Absent,
    Item,
    Whole,
    Streamed,
    Failed(usize),
}

fn answered(fetched: &Result<Fetched, QlFailure>) -> Answered {
    match fetched {
        Ok(Fetched::Nothing) => Answered::Absent,
        Ok(Fetched::Inline(_)) => Answered::Item,
        Ok(Fetched::Whole(_)) => Answered::Whole,
        Ok(Fetched::Stream(_)) => Answered::Streamed,
        Err(failure) => Answered::Failed(arm(failure)),
    }
}

/// A stub's fetch at `record` with `cell` its coordinator, the fetch's
/// own-cell arm (ADR-0237 D8.4), in a gather of its own as a statement's:
/// `fetch_here` reads it on that cell's clock and answers at the first
/// poll, so no round runs and no expiry pass reaps a record before its
/// read. What it answered, and an inline item's pair: its pk and its
/// document's text.
fn fetch_own(
    rig: &Rig,
    cell: u16,
    program: &[u8],
    record: inf_fabric::LegPosition<'_>,
) -> (Answered, Option<(Vec<u8>, String)>) {
    let shared = &rig.cells[usize::from(cell)].plane.shared;
    let units = shared.gate.borrow().units(32).expect("a task's units");
    let mut entry = HeldEntry::take(shared, ConnKey { slot: 0, generation: 0 });
    let at = FetchAt { sent: Some(record), record };
    let mut gather = gather(&node(), 3);
    let fetched = {
        let fetch = pin!(gather.fetch(
            shared,
            &units,
            (&mut entry, Protocol::Resp2),
            (CellId(cell), AdmitAt::New),
            program,
            at
        ));
        match fetch.poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(fetched) => fetched,
            Poll::Pending => panic!("the own cell's fetch awaits nothing"),
        }
    };
    let pair = match &fetched {
        Ok(Fetched::Inline(handle)) => {
            let pair = receiver(&gather, handle.reply()).pair(handle.item());
            let mut text = Vec::new();
            serialize_into(&pair.doc, &SerializeOpts::default(), &mut text);
            Some((pair.pk.to_vec(), String::from_utf8(text).expect("a document's text")))
        }
        Ok(Fetched::Nothing | Fetched::Stream(_) | Fetched::Whole(_)) | Err(_) => None,
    };
    let answer = answered(&fetched);
    gather.recycle(shared);
    (answer, pair)
}

/// A stub's fetch on the coordinator's own cell reads its own member at the
/// read's clock (ADR-0237 D8.2 to D8.4), the rows a peer's fetch answers:
/// the coordinator is the cell the forced-collision hashtag routes to, so
/// the alias pair is its own, and each row is read by `fetch_here` on its
/// clock with no round run:
/// - a member gone while an alias of its ref holds `k` is absent;
/// - a member deleted, its entry with it, is absent where before it is its
///   item (a base row: with no entry no plant serves it);
/// - a member past its deadline is absent, where before it it is its item;
/// - a binding gone answers its gate's refusal, the failure `Unbound`.
///
/// Planted, each row is red alone: `inf_canary_ql_fetch_any_member` serves
/// the alias, `inf_canary_leg_serves_expired` the expired member, and
/// `inf_canary_ql_fetch_refused_absent` answers the refusal as absent.
#[test]
fn an_own_cell_stub_fetch_reads_its_own_member_at_the_reads_clock() {
    use inf_fabric::LegPosition;
    let rig = three_cells();
    let (gone, holder) = (collided(b'a'), collided(b'b'));
    let router = rig.cells[0].plane.shared.router;
    let own = router.cell_of(inf_store::SlotRouter::slot_of(&gone)).0;
    let hash = |key: &[u8]| inf_foundation::KeyHasher::default().hash(key);
    assert_eq!(hash(&gone), hash(&holder), "the oracle collides the pair");
    let (program, unbound) = (every_v(1), every_v(2));
    let fetch = |program: &[u8], k: &[u8], pk: &[u8]| {
        fetch_own(&rig, own, program, LegPosition { key: k, pk }).0
    };
    let k = v_key(50);
    write_doc(&rig, own, &gone, r#"{"v":50}"#, None);
    write_doc(&rig, own, &holder, r#"{"v":50}"#, None);
    assert_eq!(fetch(&program, &k, &gone), Answered::Item, "own cell, a member of a group of two");
    delete_doc(&rig, own, &gone);
    let aliased = fetch(&program, &k, &gone);
    assert_eq!(aliased, Answered::Absent, "own cell, gone while an alias holds its entry");
    let [live, deleted] = <[Vec<u8>; 2]>::try_from(rig.keys_on(own, "doc", 2)).expect("two");
    let (k_live, k_deleted) = (v_key(2 * i64::from(own)), v_key(2 * i64::from(own) + 1));
    let before = fetch(&program, &k_deleted, &deleted);
    assert_eq!(before, Answered::Item, "own cell, before its delete");
    delete_doc(&rig, own, &deleted);
    assert_eq!(fetch(&program, &k_deleted, &deleted), Answered::Absent, "own cell, deleted");
    let expiring = rig.keys_on(own, "exp", 1).remove(0);
    let now = rig.clock.now();
    let deadline = Nanos(now.0 + 10_000_000);
    write_doc(&rig, own, &expiring, r#"{"v":40}"#, Some(deadline));
    let k40 = v_key(40);
    let own_now = &rig.cells[usize::from(own)].plane.shared.now;
    own_now.set(Nanos(deadline.0 - 1_000_000));
    assert_eq!(fetch(&program, &k40, &expiring), Answered::Item, "own cell, before its deadline");
    own_now.set(Nanos(deadline.0 + 1_000_000));
    let expired = fetch(&program, &k40, &expiring);
    own_now.set(now);
    assert_eq!(expired, Answered::Absent, "own cell, past its deadline at the read");
    let refused = fetch(&unbound, &k_live, &live);
    assert_eq!(refused, Answered::Failed(4), "own cell, the gate's refusal, its class `Unbound`");
}

/// A stub's fetch on the coordinator's own cell judges its member at the
/// read and holds what it read (ADR-0237 D8.3, D8.4), the rows a peer's
/// fetch answers, on cell 0: a version that matches is its item; rewritten
/// so the residual refuses it, it is read and rejected, absent to the page;
/// rewritten to a match under another index key, it is absent at its old
/// entry and its item at its new one; a stub shrunk under one leg since its
/// leg is its item, written as its pair, the version read. The plants:
/// `inf_canary_ql_fetch_unjudged` skips the residual, so the rewritten
/// version is served; `inf_canary_ql_fetch_inline_dropped` reads the inline
/// item as no record, the match first. The moved and shrunk rows are base
/// rows: no plant reaches the entry's lookup, and a shrunk stub, held whole
/// here, takes a match's path, so the match row goes red first.
#[test]
fn an_own_cell_stub_fetch_judges_its_member_at_the_read_and_holds_it() {
    use inf_fabric::LegPosition;
    let rig = three_cells();
    let judged = {
        let ks = rig.cells[0].plane.shared.store.borrow();
        let statement = b"SELECT * FROM docs WHERE v >= 0 AND keep = 1";
        compile(statement, &Catalog(&ks)).expect("compiles").program.as_bytes().to_vec()
    };
    let (pk, k) = (rig.key_on(0, "judged"), v_key(60));
    let at = LegPosition { key: &k, pk: &pk };
    write_doc(&rig, 0, &pk, r#"{"v":60,"keep":1}"#, None);
    let pair = (pk.clone(), String::from(r#"{"v":60,"keep":1}"#));
    let matched = fetch_own(&rig, 0, &judged, at);
    assert_eq!(matched, (Answered::Item, Some(pair)), "own cell, a match: its pair");
    write_doc(&rig, 0, &pk, r#"{"v":60,"keep":0}"#, None);
    let rejected = fetch_own(&rig, 0, &judged, at).0;
    assert_eq!(rejected, Answered::Absent, "own cell, rewritten to fail the residual");
    write_doc(&rig, 0, &pk, r#"{"v":62,"keep":1}"#, None);
    let moved = fetch_own(&rig, 0, &judged, at).0;
    assert_eq!(moved, Answered::Absent, "own cell, moved off its entry");
    let k62 = v_key(62);
    let entry = fetch_own(&rig, 0, &judged, LegPosition { key: &k62, pk: &pk }).0;
    assert_eq!(entry, Answered::Item, "own cell, a match at its new entry");
    let (shrunk, k61) = (rig.key_on(0, "shrunk"), v_key(61));
    let pad = "x".repeat(70_000);
    write_doc(&rig, 0, &shrunk, &format!(r#"{{"v":61,"pad":"{pad}"}}"#), None);
    write_doc(&rig, 0, &shrunk, r#"{"v":61,"small":true}"#, None);
    let pair = (shrunk.clone(), String::from(r#"{"v":61,"small":true}"#));
    let fetched = fetch_own(&rig, 0, &every_v(1), LegPosition { key: &k61, pk: &shrunk });
    assert_eq!(fetched, (Answered::Item, Some(pair)), "own cell, shrunk under one leg: its pair");
}

/// `argv` sent on `fd` of cell 0 in receive-buffer pieces, the node run
/// until what it wrote after them ends with `tail`; those bytes.
fn wire_call(rig: &mut Rig, fd: RawFd, argv: &[&[u8]], tail: &[u8]) -> Vec<u8> {
    let before = rig.written(0, fd).len();
    for piece in crate::plane::wire_rig::frame(argv).chunks(4_096) {
        rig.send(0, fd, piece);
        rig.rounds(1);
    }
    for _ in 0..4_096 {
        if rig.written(0, fd)[before..].ends_with(tail) {
            rig.rounds(4);
            return rig.written(0, fd)[before..].to_vec();
        }
        rig.rounds(1);
    }
    let written = rig.written(0, fd);
    panic!("no reply ending {tail:?}: {:?}", String::from_utf8_lossy(&written[before..]));
}

/// A page that breaks after its stub's stream opened (ADR-0237 D8.4;
/// ADR-0229 D5): the stream is cancelled at the connection's head and the
/// page's line answers, no byte of the document before it; the cancel's
/// terminal result returns the connection's stream entry and the
/// producer's slot. The fault point `ql_stream_abandoned` breaks the page
/// there; its control, the same page unarmed, is the document's pair.
#[test]
fn a_page_that_breaks_after_its_stream_opened_cancels_it_before_its_line() {
    use inf_foundation::fault::{self, FaultSpec};
    const CONN: RawFd = 100;
    let mut rig = three_cells();
    rig.accept(0, CONN);
    let key = rig.key_on(1, "big");
    let doc = format!(r#"{{"v":100,"pad":"{}"}}"#, "x".repeat(70_000));
    write_doc(&rig, 1, &key, &doc, None);
    assert_eq!(wire_call(&mut rig, CONN, &[b"INF.NS", b"USE", b"docs"], b"\r\n"), b"+OK\r\n");
    let statement: [&[u8]; 2] = [b"INF.QL", b"SELECT * FROM docs WHERE v >= 100"];
    let mut pair = format!("${}\r\n", doc.len()).into_bytes();
    pair.extend_from_slice(doc.as_bytes());
    pair.extend_from_slice(b"\r\n");
    let served = wire_call(&mut rig, CONN, &statement, &pair);
    assert!(served.starts_with(b"*2\r\n"), "the control: the page, its pair streamed");
    assert_eq!(rig.cells[1].plane.reply_streams_for_sim(), (0, 1, 0), "one stream, ended");
    let aborted = |rig: &Rig| rig.cells[1].plane.shared.observer.get().aborted;
    assert_eq!(aborted(&rig), 0, "the control: its stream was read to its end");
    fault::arm(crate::fault::QL_STREAM_ABANDONED, FaultSpec::Always);
    let line = b"-ERR internal: query page\r\n";
    let broken = wire_call(&mut rig, CONN, &statement, line);
    let fired = fault::fired(crate::fault::QL_STREAM_ABANDONED);
    fault::disarm_all();
    assert_eq!(fired, 1, "the page broke after its stream opened");
    assert_eq!(aborted(&rig), 1, "page-stream-pulled: a broken page's stream is cancelled");
    assert_eq!(broken, line, "the page's line alone, after its stream's cancel");
    let (in_use, opened, diagnosed) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!((in_use, opened, diagnosed), (0, 2, 0), "the cancelled stream's slot is free");
    let mut out = false;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| out |= conn.streams.out() > 0);
    assert!(!out, "the connection's stream entry is free");
}

/// The same break behind a reply its client has not read, on two connections in one round: each
/// page's first chunk has landed by the page's turn, is dropped, and its own stream's Cancel is
/// owed then (ADR-0249 D4).
#[test]
fn a_page_that_breaks_with_its_chunk_landed_cancels_its_stream() {
    use inf_foundation::fault::{self, FaultSpec};
    const CONNS: [RawFd; 2] = [100, 101];
    let mut rig = three_cells();
    let key = rig.key_on(1, "big");
    let doc = format!(r#"{{"v":100,"pad":"{}"}}"#, "x".repeat(70_000));
    write_doc(&rig, 1, &key, &doc, None);
    fault::arm(crate::fault::QL_STREAM_ABANDONED, FaultSpec::Always);
    let mut both = crate::plane::wire_rig::frame(&[b"JSON.GET", &key]);
    both.extend(crate::plane::wire_rig::frame(&[b"INF.QL", b"SELECT * FROM docs WHERE v >= 100"]));
    let before = CONNS.map(|conn| {
        rig.accept(0, conn);
        assert_eq!(wire_call(&mut rig, conn, &[b"INF.NS", b"USE", b"docs"], b"\r\n"), b"+OK\r\n");
        rig.hold_sends(0, conn, true);
        rig.written(0, conn).len()
    });
    CONNS.iter().for_each(|&conn| rig.send(0, conn, &both));
    rig.rounds(128);
    assert_eq!(rig.cells[1].plane.reply_streams_for_sim().0, 4, "engagement: the streams wait");
    CONNS.iter().for_each(|&conn| rig.hold_sends(0, conn, false));
    rig.rounds(1_024);
    let fired = fault::fired(crate::fault::QL_STREAM_ABANDONED);
    fault::disarm_all();
    assert_eq!(fired, 2, "each page broke");
    let whole = format!("${}\r\n{doc}\r\n-ERR internal: query page\r\n", doc.len());
    for (conn, before) in CONNS.into_iter().zip(before) {
        assert!(rig.written(0, conn)[before..] == *whole.as_bytes(), "page-chunk-kept: {conn}");
    }
    let (in_use, opened, diagnosed) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!((in_use, opened, diagnosed), (0, 4, 0), "the dropped chunk's stream is cancelled");
}

/// Of each connection of cell 0: its stream entries out, and the bytes its reply account is owed,
/// its unsent output and the receivers promised past what it holds.
fn entries_and_owed(rig: &Rig) -> Vec<(u32, usize)> {
    let mut read = Vec::new();
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        let owed = conn.link_mut().map_or(0, |link| {
            let replies = link.replies();
            let [whole, mixed, _] = replies.columns();
            link.out_len() + (replies.charged() - whole - mixed)
        });
        read.push((conn.streams.out(), owed));
    });
    read
}

/// Two connections run pages side by side, each page's document streamed (ADR-0249 D5, D8): each
/// page takes its stream entry of its own connection, where one has an entry and no other to lend,
/// and its bytes are charged there. Each client reads its own document, and at the end both
/// accounts owe zero: nothing unsent and no receiver promised.
#[test]
fn pages_side_by_side_hold_their_own_connections_entries() {
    const CONNS: [RawFd; 2] = [100, 101];
    for entries in [1, crate::limits::conn_streams(3)] {
        let mut rig = three_cells();
        rig.cells[0].plane.set_conn_streams_for_sim(entries);
        let docs = ["a", "b"].map(|pad| pad.repeat(70_000));
        let docs = [(100, &docs[0]), (200, &docs[1])]
            .map(|(v, pad)| (v, format!(r#"{{"v":{v},"pad":"{pad}"}}"#)));
        for (fd, (v, doc)) in CONNS.iter().zip(&docs) {
            let key = rig.key_on(1, &format!("big{v}"));
            write_doc(&rig, 1, &key, doc, None);
            rig.accept(0, *fd);
            let used = wire_call(&mut rig, *fd, &[b"INF.NS", b"USE", b"docs"], b"\r\n");
            assert_eq!(used, b"+OK\r\n");
            rig.hold_sends(0, *fd, true);
        }
        for (fd, (v, _)) in CONNS.iter().zip(&docs) {
            let statement = format!("SELECT * FROM docs WHERE v = {v}");
            let argv: [&[u8]; 2] = [b"INF.QL", statement.as_bytes()];
            rig.send(0, *fd, &crate::plane::wire_rig::frame(&argv));
        }
        rig.rounds(64);
        let open = rig.cells[1].plane.reply_streams_for_sim().0;
        assert_eq!(open, 2, "engagement: both pages' documents stream, {entries} entries");
        let [(one, first), (other, second)] = entries_and_owed(&rig)[..] else {
            panic!("two connections on cell 0")
        };
        assert_eq!((one, other), (1, 1), "entry-of-another: {entries} entries a connection");
        assert!(first > 65_536 && first == second, "charge-of-another: {first} B, {second} B");
        for (fd, (_, doc)) in CONNS.iter().zip(&docs) {
            rig.hold_sends(0, *fd, false);
            let pair = format!("${}\r\n{doc}\r\n", doc.len());
            let mut rounds = 0;
            while !rig.written(0, *fd).ends_with(pair.as_bytes()) {
                assert!(rounds < 4_096, "page-of-another: a client never read its own document");
                rig.rounds(1);
                rounds += 1;
            }
        }
        rig.rounds(4);
        let end = entries_and_owed(&rig);
        assert_eq!(end, [(0, 0), (0, 0)], "charge-kept: {entries} entries a connection");
    }
}

/// Whether a stream entry of cell 0's connections is out.
fn entry_out(rig: &Rig) -> bool {
    let mut out = false;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| out |= conn.streams.out() > 0);
    out
}

/// A page holds its connection's stream entry from before its first leg (ADR-0229 D5), so its
/// fetch never waits for one inside dispatch; every end of the page gives it back: its rows, a
/// statement refused before a leg, and a leg's error.
#[test]
fn a_page_holds_its_stream_entry_from_its_first_leg_to_its_end() {
    const CONN: RawFd = 100;
    let mut rig = three_cells();
    rig.accept(0, CONN);
    let key = rig.key_on(1, "small");
    write_doc(&rig, 1, &key, r#"{"v":100}"#, None);
    assert_eq!(wire_call(&mut rig, CONN, &[b"INF.NS", b"USE", b"docs"], b"\r\n"), b"+OK\r\n");
    let statement: [&[u8]; 2] = [b"INF.QL", b"SELECT * FROM docs WHERE v >= 100"];
    rig.freeze(2, true);
    let before = rig.written(0, CONN).len();
    rig.send(0, CONN, &crate::plane::wire_rig::frame(&statement));
    rig.rounds(16);
    assert_eq!(rig.written(0, CONN).len(), before, "engagement: the first round is out");
    assert!(entry_out(&rig), "entry-late: the page's first leg left before its stream entry");
    rig.freeze(2, false);
    rig.rounds(16);
    let page = rig.written(0, CONN)[before..].to_vec();
    assert!(page.starts_with(b"*2\r\n"), "the page's rows");
    assert!(!entry_out(&rig), "entry-kept: a page of rows kept its entry");
    let refused = wire_call(&mut rig, CONN, &[b"INF.QL", b"SELECT *"], b"\r\n");
    assert!(refused.starts_with(b"-"), "engagement: the statement is refused");
    assert!(!entry_out(&rig), "entry-kept: a refused statement kept its entry");
}

/// A memory namespace `name` under the id `id`.
fn memory_ns(id: u32, name: &[u8]) -> NsSpec {
    NsSpec {
        id: NsId(id),
        name: name.to_vec(),
        mode: NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    }
}

/// ADR-0238 D5.3: a statement the cell's cache holds, compiled before
/// its namespace, which holds no index, was dropped and created again under
/// a new id, compiles again and reads the new `NsId`. The control runs
/// first over a namespace holding an index, whose drop moves the index
/// registry's epoch, and passes on both builds. Oracle: a fresh compile of
/// the same text after the DDL, by program bytes. Red when the view's epoch
/// is the registry's alone: the stale `NsId` is served.
#[test]
fn a_namespace_recreated_without_an_index_recompiles() {
    let rig = Rig::with_namespaces(1, &[memory_ns(40, b"plain"), memory_ns(42, b"indexed")]);
    let shared = &rig.cells[0].plane.shared;
    let census = inf_foundation::bounded::CapCensus::new(CellId(0)).0;
    let program = inf_doc::path::compile(b"$.v").expect("path").as_bytes().to_vec();
    let (name, key_type, state) = (b"by-v".to_vec(), IndexKeyType::I64, IndexState::Declared);
    let spec =
        IndexSpec { id: IndexId(7), generation: 1, ns: NsId(42), name, program, key_type, state };
    shared.store.borrow_mut().idx_create(spec).expect("declare");
    let legs: [(&[u8], u32, u32, &str); 2] = [
        (b"indexed", 42, 43, "the control, an index dropped with it"),
        (b"plain", 40, 41, "no index"),
    ];
    for (name, old, new, leg) in legs {
        let text = [&b"SELECT * FROM "[..], name, &b" WHERE $key = 'k'"[..]].concat();
        let cached = shared.query.compile(&text, &shared.store.borrow()).expect("compiles");
        assert_eq!(cached.access.ns, NsId(old), "{leg}: the first compile's namespace");
        {
            let mut ks = shared.store.borrow_mut();
            ks.ns_drop_uncataloged(name).expect("drop");
            ks.ns_create(memory_ns(new, name), &census).expect("recreate");
        }
        let served = shared.query.compile(&text, &shared.store.borrow()).expect("compiles");
        let fresh = compile(&text, &Catalog(&shared.store.borrow())).expect("compiles");
        let (served, fresh) = (served.program.as_bytes(), fresh.program.as_bytes());
        assert_eq!(served, fresh, "{leg}: a stale compile served");
    }
}

/// The cell's statement-cache gauge once MAINTAIN flushed it.
fn statement_gauge(rig: &mut Rig) -> u64 {
    rig.clock.advance(Nanos::from_secs(2));
    rig.rounds(4);
    rig.cells[0].plane.shared.node.query_statement_cache_bytes.get()
}

/// ADR-0238 D5.5: after MAINTAIN the cell's `query_statement_cache_bytes`
/// is its cache's `bytes()` to the byte, after 0, 1 and 1,025 distinct
/// statements (the first through `INF.QL` on the wire's path, the last past
/// the default capacity, so one is evicted), and `used_memory` holds it as a
/// term. The control is the node before any statement: the reserve alone.
/// Oracle: `StatementCache::bytes()` read beside the gauge. Red when
/// MAINTAIN leaves the gauge unset.
#[test]
fn the_statement_cache_gauge_reads_its_bytes() {
    let mut rig = three_cells();
    let mut before = 0;
    for statements in [0u32, 1, 1_025] {
        if statements == 1 {
            let page = ql_under(&mut rig, 32, b"SELECT * FROM docs WHERE v >= 0");
            assert!(page.starts_with(b"*2\r\n"), "the statement's page");
        }
        let shared = Rc::clone(&rig.cells[0].plane.shared);
        for v in 2..statements.max(1) + 1 {
            let text = format!("SELECT * FROM docs WHERE v >= {v}").into_bytes();
            shared.query.compile(&text, &shared.store.borrow()).expect("compiles");
        }
        let gauge = statement_gauge(&mut rig);
        let bill = shared.query.statement_cache_bytes() as u64;
        assert_eq!(gauge, bill, "after {statements} statements the gauge is not the cache's bill");
        assert!(gauge > before, "after {statements} statements the bill did not grow");
        before = gauge;
        let ks = shared.store.borrow();
        let report = ks.report();
        let used = crate::exec::memory_gauges_of(&report, &shared.node, &ks).used_bytes;
        shared.node.query_statement_cache_bytes.set(0);
        let without = crate::exec::memory_gauges_of(&report, &shared.node, &ks).used_bytes;
        shared.node.query_statement_cache_bytes.set(gauge);
        assert_eq!(used - without, gauge, "used_memory does not hold the cache's bytes");
    }
}

// ---- `INF.QL EXPLAIN` and the `query_*` counters ---------------------------

/// `argv` on cell 0 by a task of 32 gate units, the clock moved one scan
/// token's interval and every cell run a round between polls: its bytes.
fn ql_argv(rig: &mut Rig, argv: &[&[u8]]) -> Vec<u8> {
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let units = shared.gate.borrow().units(32).expect("a task's units");
    let conn = ConnKey { slot: 0, generation: 0 };
    let mut window = Window::for_test();
    let caller = (&mut window, conn);
    let mut answer = pin!(ql(&shared, &units, caller, Protocol::Resp2, argv));
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..256 {
        if let Poll::Ready(reply) = answer.as_mut().poll(&mut cx) {
            return match reply.expect("a vacant slot holds nothing") {
                QlReply::Whole(reply) => reply.into_bytes(),
                QlReply::Streamed(_) => panic!("a rig's page streams nothing"),
            };
        }
        rig.clock.advance(crate::limits::QL_SCAN_TOKEN_INTERVAL);
        rig.rounds(1);
    }
    panic!("the statement never answered");
}

/// Between two cells' flips to `Ready` (ADR-0216 D7) cell 0 serves the index
/// and cell 1 does not yet: a page, a page resumed under a cursor and a count
/// each answer the line cell 1's own compile answers, never the stale
/// cursor's, for the index did not move; and once cell 1 flips the same
/// cursor answers its rest.
#[test]
fn an_index_not_ready_on_a_peer_answers_the_compiles_line_and_keeps_its_cursor() {
    let mut rig = indexed_cells(3, Some(CellId(1)));
    let range: &[u8] = b"SELECT * FROM docs WHERE v >= 0";
    let count: &[u8] = b"SELECT COUNT(*) FROM docs WHERE v >= 0";
    // A cursor at cell 0's first document, `v` 0: five of six are its rest.
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let token = {
        let compiled = shared.query.compile(range, &shared.store.borrow()).expect("Ready here");
        let cells = NonZeroU16::new(3).expect("three");
        let scope = CursorScope::of_statement(range, &compiled.access, cells).expect("a range's");
        let mut enc = IndexKeyBuf::new();
        index_key_encode(IndexKeyType::I64, IndexScalar::I64(0), &mut enc).expect("i64");
        let pk = &rig.keys_on(0, "doc", 2)[0];
        let resume = CursorResume { key: enc.as_bytes(), pk, limit_remaining: None, cell: None };
        cursor::encode(&scope, &resume).expect("a token").as_bytes().to_vec()
    };
    let line = b"-ERR index 'by-v' is backfilling; only ready indexes serve queries\r\n";
    assert_eq!(explain_on(&rig, 1, Protocol::Resp2, range), line, "cell 1's own compile");
    let asks: [&[&[u8]]; 3] =
        [&[b"INF.QL", range], &[b"INF.QL", range, &token], &[b"INF.QL", count]];
    for argv in asks {
        let reply = ql_argv(&mut rig, argv);
        assert_eq!(String::from_utf8_lossy(&reply), String::from_utf8_lossy(line), "{argv:?}");
    }
    let mut ks = rig.cells[1].plane.shared.store.borrow_mut();
    ks.idx_set_catalog_state(BY_V, IndexState::Ready).expect("the flip was the test's");
    drop(ks);
    let rest = ql_argv(&mut rig, &[b"INF.QL", range, &token]);
    assert!(rest.starts_with(b"*2\r\n$-1\r\n*10\r\n"), "{}", String::from_utf8_lossy(&rest));
}

/// A leg's `NotReady` is named by the index this cell holds at the
/// statement's binding, a `Resolution` as the compile's is. Where this cell
/// moved the index to another generation meanwhile, or holds it no more, the
/// binding is gone: the stale cursor's class. Every other failure stands.
#[test]
fn a_not_ready_refusal_is_named_where_its_binding_holds() {
    let rig = three_cells();
    let store = rig.cells[0].plane.shared.store.borrow();
    let named = |failure: QlFailure, id: u32, generation: u64| {
        failure.naming(&store, IndexBinding { id: IndexId(id), generation })
    };
    let unready = || QlFailure::Refused(LegRefusal::NotReady);
    let held = named(unready(), BY_V.0, 1);
    assert_eq!((arm(&held), held.class()), (1, RejectClass::Resolution), "held at its binding");
    assert_eq!(unready().class(), RejectClass::Resolution, "the class its name keeps");
    assert_eq!(arm(&named(unready(), BY_V.0, 2)), 4, "another generation: `Unbound`");
    assert_eq!(arm(&named(unready(), 9, 1)), 4, "no such index: `Unbound`");
    assert_eq!(arm(&named(QlFailure::Refused(LegRefusal::CapacityBusy), BY_V.0, 1)), 5);
}

/// A page's cursor, or `None` for the null or a line.
fn cursor_of(reply: &[u8]) -> Option<Vec<u8>> {
    let rest = reply.strip_prefix(b"*2\r\n$")?;
    let at = rest.iter().position(|&b| b == b'\r')?;
    let len: usize = std::str::from_utf8(&rest[..at]).ok()?.parse().ok()?;
    rest.get(at + 2..at + 2 + len).map(<[u8]>::to_vec)
}

/// `INF.QL EXPLAIN statement` on `cell`, in `proto`: its reply's bytes.
fn explain_on(rig: &Rig, cell: usize, proto: Protocol, statement: &[u8]) -> Vec<u8> {
    let shared = &rig.cells[cell].plane.shared;
    explain(shared, proto, &[b"INF.QL", b"EXPLAIN", statement]).into_bytes()
}

/// A bulk string's bytes, written here.
fn bulk_of(text: &str) -> Vec<u8> {
    format!("${}\r\n{text}\r\n", text.len()).into_bytes()
}

/// `EXPLAIN` on cell 0 is the text of the program bytes the first leg of the
/// same statement carried to cell 1, read by the tap at the peer's leg arm,
/// which every leg kind reaches: a range with a residual, its `COUNT(*)`, a
/// point whose key cell 1 owns, and a `.SCAN` statement, whose second page is
/// cell 1's leg. The oracle is the bytes a leg ran, never a second compile.
/// The plant `inf_canary_explain_from_ast` renders a re-derivation with the
/// residual dropped: the range differs.
#[test]
fn explain_is_what_a_leg_runs() {
    let mut rig = indexed_cells(2, None);
    let owned = String::from_utf8(rig.key_on(1, "doc")).expect("a key");
    let cases = [
        ("range", "SELECT * FROM docs WHERE v >= 0 AND w = 1".to_string()),
        ("count", "SELECT COUNT(*) FROM docs WHERE v >= 0".to_string()),
        ("point", format!("SELECT * FROM docs WHERE $key = '{owned}'")),
        ("scan", "SELECT * FROM docs.SCAN".to_string()),
    ];
    for (label, statement) in cases {
        let explained = explain_on(&rig, 0, Protocol::Resp2, statement.as_bytes());
        let tap = &rig.cells[1].plane.shared.query.legs_run;
        tap.borrow_mut().clear();
        let mut token: Option<Vec<u8>> = None;
        for _ in 0..8 {
            let mut argv: Vec<&[u8]> = vec![b"INF.QL", statement.as_bytes()];
            argv.extend(token.as_deref());
            let reply = ql_argv(&mut rig, &argv);
            if !rig.cells[1].plane.shared.query.legs_run.borrow().is_empty() {
                break;
            }
            let shown = String::from_utf8_lossy(&reply).into_owned();
            token = Some(cursor_of(&reply).unwrap_or_else(|| panic!("{label}: ended: {shown}")));
        }
        let ran = rig.cells[1].plane.shared.query.legs_run.borrow().first().cloned();
        let ran = ran.unwrap_or_else(|| panic!("{label}: no leg reached cell 1"));
        let program = inf_query::access::AccessProgram::from_bytes(&ran).expect("a leg's program");
        assert_eq!(
            String::from_utf8_lossy(&explained),
            String::from_utf8_lossy(&bulk_of(&program.explain())),
            "{label}: EXPLAIN is not the program a leg ran"
        );
    }
}

/// `EXPLAIN` answers what compile answers on the connection's cell and fans
/// nothing: the same bytes in RESP2 and RESP3; with the index parked on cell
/// 1, where a page's round meets it, the page answers the limit's line and
/// `EXPLAIN` the text it answered before; an index declared and not `Ready`
/// in this cell's catalog is the compiler's line.
#[test]
fn explain_answers_its_cells_compile_and_fans_nothing() {
    let mut rig = three_cells();
    let range = b"SELECT * FROM docs WHERE v >= 0";
    let before = explain_on(&rig, 0, Protocol::Resp2, range);
    let shown = String::from_utf8_lossy(&before).into_owned();
    assert!(before.starts_with(b"$") && before.ends_with(b"\n\r\n"), "a bulk of lines: {shown}");
    assert_eq!(explain_on(&rig, 0, Protocol::Resp3, range), before, "RESP3's bytes are RESP2's");
    {
        let mut ks = rig.cells[1].plane.shared.store.borrow_mut();
        assert!(ks.idx_park_by_mark((DOCS, BY_V, 1), CellId(0)), "cell 1's copy parks");
    }
    let page = ql_under(&mut rig, 32, range);
    assert_eq!(page, b"-ERR index limit reached\r\n", "the page's round meets the parked copy");
    assert_eq!(explain_on(&rig, 0, Protocol::Resp2, range), before, "EXPLAIN fans nothing");
    let program = inf_doc::path::compile(b"$.w").expect("path").as_bytes().to_vec();
    let (name, key_type, state) = (b"by-w".to_vec(), IndexKeyType::I64, IndexState::Declared);
    let spec =
        IndexSpec { id: IndexId(2), generation: 1, ns: DOCS, name, program, key_type, state };
    rig.cells[0].plane.shared.store.borrow_mut().idx_create(spec).expect("declare");
    let refused = explain_on(&rig, 0, Protocol::Resp2, b"SELECT * FROM docs WHERE w = 1");
    let line = b"-ERR index 'by-w' is declared; only ready indexes serve queries\r\n";
    assert_eq!(String::from_utf8_lossy(&refused), String::from_utf8_lossy(line));
}

/// `query_legs` is the cell's that ran the leg, whichever cell asked: a range
/// page and a count run one on every cell, a point one on its key's owner
/// alone, here or at a peer, and a `.SCAN`, a refused statement and an
/// `EXPLAIN` none.
#[test]
fn query_legs_count_on_the_cell_that_ran_them() {
    let mut rig = three_cells();
    let legs =
        |rig: &Rig| [0, 1, 2].map(|cell: usize| rig.cells[cell].plane.shared.query.counters().legs);
    let point = |cell| {
        let key = String::from_utf8(three_cells().key_on(cell, "absent")).expect("a key");
        format!("SELECT * FROM docs WHERE $key = '{key}'")
    };
    let (here, peer) = (point(0), point(2));
    let mut before = legs(&rig);
    assert_eq!(before, [0; 3]);
    for (statement, ran) in [
        ("SELECT * FROM docs WHERE v >= 0", [1, 1, 1]),
        ("SELECT COUNT(*) FROM docs WHERE v >= 0", [1, 1, 1]),
        (here.as_str(), [1, 0, 0]),
        (peer.as_str(), [0, 0, 1]),
        ("SELECT * FROM docs.SCAN", [0, 0, 0]),
        ("SELECT * FROM docs WHERE w = 1", [0, 0, 0]),
    ] {
        ql_argv(&mut rig, &[b"INF.QL", statement.as_bytes()]);
        let after = legs(&rig);
        let moved = [0, 1, 2].map(|cell: usize| after[cell] - before[cell]);
        assert_eq!(moved, ran, "{statement}");
        before = after;
    }
    explain_on(&rig, 0, Protocol::Resp2, b"SELECT * FROM docs WHERE v >= 0");
    assert_eq!(legs(&rig), before, "EXPLAIN runs no leg");
    // A leg that answers an error ran, here as at a peer: a range's on every
    // cell, a point's on its key's.
    for (cell, value) in [(0, 1_000), (1, 2_000)] {
        let spends = format!(r#"{{"v":{value},"a":[{}]}}"#, vec!["0"; 2_048].join(","));
        let key = rig.key_on(cell, "fuel");
        write_doc(&rig, cell, &key, &spends, None);
        let key = String::from_utf8(key).expect("a key");
        let mut point = [0; 3];
        point[usize::from(cell)] = 1;
        for (met, ran) in [(format!("v = {value}"), [1; 3]), (format!("$key = '{key}'"), point)] {
            let text = format!("SELECT * FROM docs WHERE {met} AND a[*] IN (1, 2, 3, 4)");
            let spent = ql_argv(&mut rig, &[b"INF.QL", text.as_bytes()]);
            assert_eq!(spent, b"-ERR predicate fuel exhausted\r\n", "{text}");
            let after = legs(&rig);
            let moved = [0, 1, 2].map(|cell: usize| after[cell] - before[cell]);
            assert_eq!(moved, ran, "{text}");
            before = after;
        }
    }
}

/// Each base-form call that reaches `ql`'s exit moves exactly one of
/// `query_pages` and the seven class lines, and `query_statements` when it
/// carried no cursor (I1). On cell 0: three pages, one of them resumed,
/// then one call of each class the rig provokes: a word past the cursor and
/// a statement the parser refuses, a missing index, an unknown namespace, a
/// foreign cursor, a page broken after its stub's stream opened (its
/// control a page), a peer's leg out of fuel, a full parked set. Each line
/// moves by its own count and the sum is the calls; the fuel is counted on
/// the cell that ran the leg. The plants `inf_canary_ql_count_skips_abandoned`
/// (the broken page uncounted) and `inf_canary_ql_no_access_path_as_resolution`
/// (the missing index a resolution) each move another line.
#[test]
fn query_counters_partition_every_answer() {
    use inf_foundation::fault::{self, FaultSpec};
    const CONN: RawFd = 100;
    let mut rig = three_cells();
    let range: &[u8] = b"SELECT * FROM docs WHERE v >= 0";
    let scan: &[u8] = b"SELECT * FROM docs.SCAN";
    assert!(ql_argv(&mut rig, &[b"INF.QL", range]).starts_with(b"*2\r\n$-1\r\n"), "a page");
    let first = ql_argv(&mut rig, &[b"INF.QL", scan]);
    let token = cursor_of(&first).expect("a scan's first page carries the next cell's cursor");
    assert!(ql_argv(&mut rig, &[b"INF.QL", scan, &token]).starts_with(b"*2\r\n"), "resumed");
    let syntax = ql_argv(&mut rig, &[b"INF.QL", range, b"AAAA", b"FOO"]);
    assert_eq!(syntax, b"-ERR syntax error\r\n");
    let parse = ql_argv(&mut rig, &[b"INF.QL", b"SELEC"]);
    assert_eq!(parse, b"-ERR expected SELECT at offset 0\r\n");
    let unindexed = ql_argv(&mut rig, &[b"INF.QL", b"SELECT * FROM docs WHERE w = 1"]);
    assert!(unindexed.starts_with(b"-ERR no key condition names"), "no access path");
    let unknown = ql_argv(&mut rig, &[b"INF.QL", b"SELECT * FROM nope WHERE v >= 0"]);
    assert_eq!(unknown, b"-ERR unknown namespace 'nope'\r\n");
    let foreign = ql_argv(&mut rig, &[b"INF.QL", range, b"AAAA"]);
    assert_eq!(foreign, b"-ERR invalid cursor\r\n");
    // The page broken after its stub's stream opened, through the pump.
    rig.accept(0, CONN);
    let key = rig.key_on(1, "big");
    let doc = format!(r#"{{"v":100,"pad":"{}"}}"#, "x".repeat(70_000));
    write_doc(&rig, 1, &key, &doc, None);
    assert_eq!(wire_call(&mut rig, CONN, &[b"INF.NS", b"USE", b"docs"], b"\r\n"), b"+OK\r\n");
    let statement: [&[u8]; 2] = [b"INF.QL", b"SELECT * FROM docs WHERE v >= 100 AND v < 1000"];
    let mut pair = format!("${}\r\n", doc.len()).into_bytes();
    pair.extend_from_slice(doc.as_bytes());
    pair.extend_from_slice(b"\r\n");
    assert!(wire_call(&mut rig, CONN, &statement, &pair).starts_with(b"*2\r\n"), "the control");
    fault::arm(crate::fault::QL_STREAM_ABANDONED, FaultSpec::Always);
    let line = b"-ERR internal: query page\r\n";
    let broken = wire_call(&mut rig, CONN, &statement, line);
    let fired = fault::fired(crate::fault::QL_STREAM_ABANDONED);
    fault::disarm_all();
    assert_eq!((fired, broken.as_slice()), (1, &line[..]), "the page broke after its stream");
    // A peer's leg out of fuel: its line relayed, its fuel counted on cell 1.
    let fuel = format!(r#"{{"v":1000,"a":[{}]}}"#, vec!["0"; 2_048].join(","));
    write_doc(&rig, 1, &rig.key_on(1, "fuel"), &fuel, None);
    let residual: &[u8] =
        b"SELECT * FROM docs WHERE v >= 1000 AND a[*] IN (1001, 1002, 1003, 1004)";
    let spent = ql_argv(&mut rig, &[b"INF.QL", residual]);
    assert_eq!(spent, b"-ERR predicate fuel exhausted\r\n");
    // A full parked set on cell 0: its own `.SCAN` leg is refused at once.
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let compiled = compile(scan, &Catalog(&shared.store.borrow())).expect("compiled");
    let (program, now) = (compiled.program.as_bytes().to_vec(), shared.now.get());
    let items = core::num::NonZeroU32::new(1);
    let ask = query_leg::ScanAsk { at: None, work: inf_query::limits::QL_SCAN_QUOTA, items };
    for token in 0..=crate::limits::QL_SCAN_PARKED_MAX as u64 {
        let from = (CellId(0), inf_fabric::FabricToken(token));
        let _ = shared.scan.arrive_peer(&shared, from, (&program, ask), now);
    }
    let busy = ql_argv(&mut rig, &[b"INF.QL", scan]);
    assert_eq!(busy, b"-TRYAGAIN scan capacity in use\r\n");

    let counts = shared.query.counters();
    let want = [
        (RejectClass::Text, 2),
        (RejectClass::NoAccessPath, 1),
        (RejectClass::Resolution, 1),
        (RejectClass::Cursor, 1),
        (RejectClass::Capacity, 1),
        (RejectClass::Leg, 1),
        (RejectClass::Internal, 1),
    ];
    for (class, count) in want {
        let name = class.name();
        assert_eq!(counts.rejections(class), count, "query_rejections_{name} by its own count");
    }
    assert_eq!(counts.pages, 4, "query_pages: three pages and the broken page's control");
    assert_eq!(counts.statements, 9, "query_statements: the calls with no cursor");
    let lines = RejectClass::ALL.iter().map(|&class| counts.rejections(class)).sum::<u64>();
    assert_eq!(lines + counts.pages, 12, "I1: one line a call, twelve calls");
    let fuel = rig.cells[1].plane.shared.query.counters().fuel_exhaustions;
    assert_eq!(fuel, 1, "query_fuel_exhaustions on the cell that ran the leg");
}

// ---- A page's receivers in its connection's reply account -------------------

/// Two clients of one cell whose pages dispatch in one pass, their legs out: each connection's
/// account holds its own page's receivers (ADR-0249 D8).
#[test]
fn two_clients_each_hold_their_own_pages_receivers() {
    const CLIENTS: [RawFd; 2] = [100, 101];
    let index = crate::limits::ql_page_receivers(3).receivers();
    let far = three_cells().key_on(0, "far");
    let point = [&b"SELECT * FROM docs WHERE $key = '"[..], &far, b"'"].concat();
    let pages: [(&[u8], u32); 3] = [
        (b"SELECT * FROM docs WHERE v >= 0", index),
        (&point, crate::limits::QL_STREAM_RECEIVERS),
        (b"SELECT * FROM docs.SCAN", crate::limits::QL_STREAM_RECEIVERS),
    ];
    for (statement, wants) in pages {
        let mut rig = three_cells();
        for fd in CLIENTS {
            rig.accept(1, fd);
            rig.send(1, fd, &crate::plane::wire_rig::frame(&[b"INF.NS", b"USE", b"docs"]));
            rig.rounds(4);
        }
        [0, 2].into_iter().for_each(|cell| rig.freeze(cell, true));
        for fd in CLIENTS {
            rig.send(1, fd, &crate::plane::wire_rig::frame(&[b"INF.QL", statement]));
        }
        for _ in 0..64 {
            rig.clock.advance(crate::limits::QL_SCAN_TOKEN_INTERVAL);
            rig.rounds(1);
        }
        let mut promised = Vec::new();
        rig.cells[1].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
            promised.push(conn.link_mut().map(|link| link.replies().promised()));
        });
        let page = String::from_utf8_lossy(statement);
        assert_eq!(promised, [Some(wants); 2], "{page}");
    }
}

/// A statement's fetch of a record it judged is no read of the keyspace, however long the document
/// and wherever its cell: no hit and no mark of the key's access, written in the page, read whole
/// on the coordinator's own cell or opened as a stream at a peer. A `JSON.GET` of the same key is
/// the control: it counts and marks.
#[test]
fn a_fetch_counts_no_hit_and_marks_no_access_at_any_length() {
    const CLIENT: RawFd = 100;
    const READS: usize = 64;
    let frame = crate::plane::wire_rig::frame;
    let left = |owner: u16, length: usize, argv: &dyn Fn(&[u8]) -> Vec<u8>| {
        let mut rig = three_cells();
        let key = rig.key_on(owner, "fetched");
        write_doc(&rig, owner, &key, &format!(r#"{{"pad":"{}"}}"#, "p".repeat(length)), None);
        rig.accept(0, CLIENT);
        rig.send(0, CLIENT, &frame(&[b"CONFIG", b"SET", b"maxmemory-policy", b"allkeys-lfu"]));
        rig.send(0, CLIENT, &frame(&[b"INF.NS", b"USE", b"docs"]));
        rig.rounds(8);
        let ready = rig.written(0, CLIENT).len();
        for asked in 1..=READS {
            rig.send(0, CLIENT, &argv(&key));
            let mut rounds = 0;
            while rig.written(0, CLIENT).len() < ready + asked * length {
                assert!(rounds < 1_024, "the document never came");
                rig.rounds(1);
                rounds += 1;
            }
            rig.rounds(2);
        }
        let opened = rig.cells[1].plane.reply_streams_for_sim().1;
        let now = rig.clock.now();
        let mut ks = rig.cells[usize::from(owner)].plane.shared.store.borrow_mut();
        let mut store = ks.ns_store_mut(DOCS).expect("the namespace's store");
        (store.stats().keyspace_hits, store.object_freq(&key, now).expect("stored"), opened)
    };
    let fetch = |key: &[u8]| {
        let statement = [&b"SELECT * FROM docs WHERE $key = '"[..], key, b"'"].concat();
        frame(&[b"INF.QL", &statement])
    };
    let get = |key: &[u8]| frame(&[b"JSON.GET", key]);
    for (owner, length) in [(0, 64), (1, 64), (0, 100_000), (1, 100_000)] {
        let (hits, unmarked, opened) = left(owner, length, &fetch);
        let streams = if (owner, length) == (1, 100_000) { READS as u64 } else { 0 };
        assert_eq!(opened, streams, "engagement: cell {owner}, {length} B: the streams opened");
        let (counted, marked, _) = left(owner, length, &get);
        assert_eq!((hits, counted), (0, READS as u64), "cell {owner}, {length} B");
        assert!(unmarked <= 1 && marked > 2, "cell {owner}, {length} B: {unmarked}, {marked}");
    }
}

/// Whether `receivers` more fit the account of the one connection of cell 0.
fn fits(rig: &Rig, receivers: u32) -> bool {
    let mut fits = None;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        let grant = conn.reserve(Wants::legs(receivers));
        assert!(fits.replace(grant.map(|grant| conn.give_back(grant)).is_ok()).is_none());
    });
    fits.expect("one connection")
}

/// The stream entries the connections of cell 0 have out.
fn entries_out(rig: &Rig) -> u32 {
    let mut out = 0;
    let shared = &rig.cells[0].plane.shared;
    shared.conns.borrow_mut().for_each_mut(|conn| out += conn.streams.out());
    out
}

/// A node of three cells and its client, `INF.NS USE docs` answered, with a document of 60 KiB on
/// the client's own cell and one of three chunks on another, each past the index's other values.
fn paged_client(conn: RawFd) -> (Rig, Vec<u8>, Vec<u8>) {
    let mut rig = three_cells();
    rig.accept(0, conn);
    assert_eq!(wire_call(&mut rig, conn, &[b"INF.NS", b"USE", b"docs"], b"\r\n"), b"+OK\r\n");
    let (near, far) = (rig.key_on(0, "near"), rig.key_on(1, "far"));
    let doc = |v: u32, pad: usize| format!(r#"{{"v":{v},"pad":"{}"}}"#, "x".repeat(pad));
    write_doc(&rig, 0, &near, &doc(200, 60 * 1024), None);
    write_doc(&rig, 1, &far, &doc(100, 150_000), None);
    (rig, near, far)
}

/// A page is held whole for its receivers, a leg a cell and one a refill round over an index and
/// two for a page of one leg (ADR-0249 D8): with room for one no leg of it runs, the hold counts
/// once and the page is counted nowhere; once the client reads it is counted once and answers what
/// it answers unheld. A count asks for no more than its one.
#[test]
fn a_page_is_held_for_its_receivers_and_counted_as_it_answers() {
    const CONN: RawFd = 100;
    let (rig, _, far) = paged_client(CONN);
    let point = [&b"SELECT * FROM docs WHERE $key = '"[..], &far, b"'"].concat();
    drop(rig);
    let index = crate::limits::ql_page_receivers(3).receivers();
    assert_eq!(index, 5, "three cells and two rounds");
    let pages: [(&[u8], u32); 5] = [
        (b"SELECT * FROM docs WHERE v >= 0 AND v < 50", index),
        (b"SELECT * FROM docs.SCAN", crate::limits::QL_STREAM_RECEIVERS),
        (&point, crate::limits::QL_STREAM_RECEIVERS),
        (b"SELECT COUNT(*) FROM docs WHERE v >= 0", 1),
        (b"SELECT COUNT(*) FROM docs.SCAN", 1),
    ];
    // With as many free as it wants a page runs, with one less it is held.
    let cases = pages.into_iter().flat_map(|(statement, wants)| {
        [wants, wants - 1].into_iter().filter(|&free| free > 0).map(move |f| (statement, wants, f))
    });
    for (statement, wants, free) in cases {
        let page = format!("{} beside {free} free", String::from_utf8_lossy(statement));
        let (mut rig, near, _) = paged_client(CONN);
        let argv: [&[u8]; 2] = [b"INF.QL", statement];
        let request = crate::plane::wire_rig::frame(&argv);
        let answered = |rig: &mut Rig, before: usize| {
            for _ in 0..4_096 {
                rig.clock.advance(crate::limits::QL_SCAN_TOKEN_INTERVAL);
                rig.rounds(1);
            }
            rig.written(0, CONN)[before..].to_vec()
        };
        let before = rig.written(0, CONN).len();
        rig.send(0, CONN, &request);
        let unheld = answered(&mut rig, before);
        assert!(unheld.starts_with(b"*2\r\n"), "engagement: {page}: {:?}", &unheld[..8]);
        let get = wire_call(&mut rig, CONN, &[b"JSON.GET", &near], b"\r\n");
        assert!(get.len() > 60 * 1024, "engagement: the reply that fills the account");

        rig.hold_sends(0, CONN, true);
        let before = rig.written(0, CONN).len();
        let mut gets = 0;
        while fits(&rig, free + 1) {
            assert!(gets < 64, "the account never fills");
            rig.send(0, CONN, &crate::plane::wire_rig::frame(&[b"JSON.GET", &near]));
            rig.rounds(2);
            gets += 1;
        }
        let shared = Rc::clone(&rig.cells[0].plane.shared);
        let counted = || {
            let node = &shared.node;
            let handlers = node.table_handlers_run_cell.get();
            let counts = shared.query.counters();
            (node.table_commands_resolved_cell.get(), handlers, counts.statements, counts.legs)
        };
        let lookups = || shared.query.counters().cache_hits;
        let consents = || shared.scan.gauges().consent_uses;
        let (hits, used) = (lookups(), consents());
        let (was, holds) = (counted(), shared.node.conn_reply_holds.get());
        assert!(fits(&rig, free), "engagement: {page}");
        rig.send(0, CONN, &request);
        rig.rounds(16);
        let held = u64::from(free < wants);
        assert_eq!(shared.node.conn_reply_holds.get() - holds, held, "held once: {page}");
        if held == 1 {
            assert_eq!(counted(), was, "a held page was counted: {page}");
            assert!(fits(&rig, free), "a held page kept the receiver it was popped with: {page}");
            assert_eq!(entries_out(&rig), 0, "a held page kept its stream entry: {page}");
        }
        rig.hold_sends(0, CONN, false);
        let read = answered(&mut rig, before);
        let (first, answer) = read.split_at(gets * get.len());
        assert!(first == get.repeat(gets), "reply-order: {page}");
        assert!(answer == unheld, "the page unheld: {page}");
        let now = counted();
        assert_eq!((now.0, now.1, now.2), (was.0 + 1, was.1 + 1, was.2 + 1), "once: {page}");
        assert_eq!(lookups() - hits, 1 + held, "its statement is looked up at each: {page}");
        let scans = u64::from(statement.ends_with(b".SCAN"));
        assert_eq!(consents() - used, scans, "its consent is used once: {page}");
        assert!(fits(&rig, 32), "receiver-kept: {page}");
    }
}

/// Once a page's one document streams, its legs are answered: behind the page at its connection's
/// head it holds two receivers, its head's and its stream's, not the five it was dispatched with
/// (ADR-0249 D8), whether its document was read or lost.
#[test]
fn a_page_behind_its_connections_head_holds_two_receivers() {
    use inf_foundation::fault::{self, FaultSpec};
    const CONN: RawFd = 100;
    for broken in [false, true] {
        let mut held = Vec::new();
        for pages in [0, 1] {
            let (mut rig, _, far) = paged_client(CONN);
            rig.hold_sends(0, CONN, true);
            if broken {
                fault::arm(crate::fault::QL_STREAM_ABANDONED, FaultSpec::Always);
            }
            // One write, so the page is dispatched before the head's first chunk is copied.
            let statement: &[u8] = b"SELECT * FROM docs WHERE v >= 100 AND v < 200";
            let mut both = crate::plane::wire_rig::frame(&[b"JSON.GET", &far]);
            let page = crate::plane::wire_rig::frame(&[b"INF.QL", statement]);
            both.extend(page.repeat(pages));
            rig.send(0, CONN, &both);
            rig.rounds(64);
            let fired = fault::fired(crate::fault::QL_STREAM_ABANDONED);
            fault::disarm_all();
            assert_eq!(fired, u64::from(broken && pages == 1), "engagement: the page broke");
            let streams = rig.cells[1].plane.reply_streams_for_sim().0;
            assert_eq!(streams as usize, 1 + pages, "engagement: each document streams");
            held.push((1..=32).rev().find(|&room| fits(&rig, room)).expect("room for one"));
        }
        let page = held[0] - held[1];
        assert_eq!(page, crate::limits::QL_STREAM_RECEIVERS, "broken: {broken}: {held:?}");
    }
}
