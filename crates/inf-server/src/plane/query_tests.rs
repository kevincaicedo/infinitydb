//! The coordinator's gather where a leg's reply enters, and the one page
//! writer: a position whose pk lives on another cell, or a document that
//! is no canonical tape, is the leg's internal error, never a pair; a page
//! is `*2`, the cursor or the null, and its pairs.

use inf_doc::JsonParser;
use inf_fabric::{PageItem, PageReply, encode_page_reply};

use super::*;

fn derive(cells: u16) -> Derive {
    Derive {
        hasher: inf_foundation::KeyHasher::default(),
        router: SlotRouter::new_contiguous(cells),
    }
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
    let at = LegPosition { key: b"k", pk };
    let items = vec![PageItem { at, body: ItemBody::Inline(stored) }];
    let mut out = Vec::new();
    encode_page_reply(&PageReply { end: LegEnd::Budget, frontier: Some(at), items }, &mut out);
    out
}

fn tape(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("json")
}

#[test]
fn a_leg_item_is_rendered_as_its_key_and_json_get_text() {
    let derive = derive(2);
    let pk = pk_on(&derive, CellId(1));
    let mut gather = Gather::new(NonZeroU16::new(2).expect("cells"));
    let reply = one_item(&pk, &tape(r#"{"a":[1,"x",null]}"#));
    let page = gather.ingest(&derive, CellId(1), &reply).ok().expect("a leg's page");
    assert_eq!(page.items.len(), 1);
    let mut want = format!("${}\r\n", pk.len()).into_bytes();
    want.extend_from_slice(&pk);
    want.extend_from_slice(b"\r\n$18\r\n{\"a\":[1,\"x\",null]}\r\n");
    assert_eq!(gather.pairs, want);
    let encoded_len = want.len() as u64;
    assert_eq!(page.items[0].shipped, Shipped::Inline { encoded_len }, "B charges the pair whole");
}

/// The plant `inf_canary_ql_gather_foreign_pk` takes a pk of another cell as
/// the leg's: this goes red.
#[test]
fn a_pk_of_another_cell_is_the_legs_internal_error() {
    let derive = derive(2);
    let foreign = pk_on(&derive, CellId(0));
    let mut gather = Gather::new(NonZeroU16::new(2).expect("cells"));
    let reply = one_item(&foreign, &tape("{}"));
    let ingested = gather.ingest(&derive, CellId(1), &reply);
    assert!(matches!(ingested, Err(QlFailure::LegInternal)), "a foreign pk was taken");
    assert!(gather.pairs.is_empty(), "nothing of a refused leg is rendered");
}

#[test]
fn a_document_that_is_no_canonical_tape_is_the_legs_internal_error() {
    let derive = derive(2);
    let pk = pk_on(&derive, CellId(1));
    let mut gather = Gather::new(NonZeroU16::new(2).expect("cells"));
    let reply = one_item(&pk, b"\xff\xff\xff\xff");
    let ingested = gather.ingest(&derive, CellId(1), &reply);
    assert!(matches!(ingested, Err(QlFailure::LegInternal)));
    let truncated = &one_item(&pk, &tape("{}"))[..4];
    assert!(matches!(gather.ingest(&derive, CellId(1), truncated), Err(QlFailure::LegInternal)));
}

#[test]
fn a_page_is_the_cursor_or_the_null_then_its_pairs() {
    let render = |page: &Page, proto: Protocol| {
        let mut reply = OpenReply::new(Vec::new());
        page.write(&mut RespWriter::new(reply.reply(), proto));
        reply.finish().into_bytes()
    };
    let pairs = b"$1\r\na\r\n$2\r\n{}\r\n".to_vec();
    let emitted = core::iter::once(0..pairs.len()).collect();
    let done = Page { cursor: PageCursor::Done, pairs: pairs.clone(), emitted };
    let body = "*2\r\n$1\r\na\r\n$2\r\n{}\r\n";
    assert_eq!(render(&done, Protocol::Resp2), format!("*2\r\n$-1\r\n{body}").into_bytes());
    assert_eq!(render(&done, Protocol::Resp3), format!("*2\r\n_\r\n{body}").into_bytes());
    let token = "A".repeat(inf_query::limits::QL_CURSOR_TEXT_MAX);
    let resume = Page { cursor: PageCursor::Resume(token.clone()), pairs, emitted: Vec::new() };
    let want = format!("*2\r\n$1768\r\n{token}\r\n*0\r\n");
    assert_eq!(render(&resume, Protocol::Resp3), want.into_bytes());
    assert_eq!(frame_len(token.len(), inf_query::limits::QL_PAGE_ITEMS_MAX as usize), 1_788);
}
