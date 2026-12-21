//! An `INF.QL` fetch meets `doc-max-reply-bytes` on every cell (ADR-0237
//! D8.4): a document past one leg's stored bytes travels alone as
//! `JSON.GET`'s whole form, so one whose reply passes the store's reply
//! limit answers `JSON.GET`'s `ERR reply too large`, whichever cell the
//! connection landed on, and one within it answers its pair.

use super::*;

const CELLS: u16 = 4;
/// The node's `doc-max-reply-bytes`: past one chunk, so a document that
/// fits it can still be past one leg's stored bytes.
const REPLY_LIMIT_BYTES: usize = 100_000;
const REPLY_TOO_LARGE: &[u8] = b"-ERR reply too large\r\n";

/// Writes `parts` and reads its one reply whole.
fn call(conn: &mut TcpStream, parts: &[&[u8]]) -> Vec<u8> {
    conn.write_all(&cmd(parts)).expect("write");
    let mut reply = Vec::new();
    let mut chunk = [0u8; 16_384];
    loop {
        match reply_len(&reply, 0) {
            Ok(Some(len)) => {
                assert_eq!(len, reply.len(), "one reply, nothing behind it");
                return reply;
            }
            Ok(None) => {}
            Err(error) => panic!("not RESP: {error}"),
        }
        let read = conn.read(&mut chunk).expect("read");
        assert!(read > 0, "the server closed mid-reply");
        reply.extend_from_slice(&chunk[..read]);
    }
}

/// A page's one pair, `[key, document]`: the bytes its page ends with.
fn pair(key: &[u8], doc: &[u8]) -> Vec<u8> {
    let mut out = b"*2\r\n".to_vec();
    out.extend(bulk_frame(key));
    out.extend(bulk_frame(doc));
    out
}

/// A point's page, `[null, [key, document]]`.
fn point_page(resp3: bool, pair: &[u8]) -> Vec<u8> {
    let mut out = b"*2\r\n".to_vec();
    out.extend_from_slice(if resp3 { b"_\r\n" } else { b"$-1\r\n" });
    out.extend_from_slice(pair);
    out
}

/// Four cells, the reply limit 100,000 B, one connection on cell 0. On each
/// cell, the connection's own among them: a document whose text passes
/// the limit (`over`), and one past one leg's stored bytes whose text
/// fits it (`fits`). Its `$key` point and a range page whose one match it
/// is (a stub, then its fetch) answer `ERR reply too large` for `over`,
/// as the test's own `JSON.GET` does, and the pair for `fits`, its
/// document the text the test wrote. RESP2 and RESP3. The oracle is the
/// test's own text and `JSON.GET`'s line; red before the coordinator's own
/// fetch read the limit: cell 0's `over` answered its pair.
#[test]
fn a_fetch_past_the_reply_limit_answers_its_line_on_every_cell() {
    let store = StoreConfig { doc_max_reply_bytes: REPLY_LIMIT_BYTES, ..StoreConfig::default() };
    let dir = temp_data_dir("ql-reply-limit");
    let (node, _log) = Node::start_recorded_in(CELLS, Some(dir.clone()), store);
    let mut c = conn_on_cell(&node, 0);
    assert_eq!(call(&mut c, &[b"INF.NS", b"CREATE", b"docs"]), b"+OK\r\n");
    assert_eq!(call(&mut c, &[b"INF.NS", b"USE", b"docs"]), b"+OK\r\n");
    let mut docs = Vec::new();
    for cell in 0..CELLS {
        let price = 10 * u32::from(cell);
        for (prefix, pad, price) in [("over", 120_000, price), ("fits", 70_000, price + 5)] {
            let key = key_for_cell_prefixed(CELLS, cell, prefix);
            let doc = format!("{{\"price\":{price},\"pad\":\"{}\"}}", "x".repeat(pad));
            assert_eq!(call(&mut c, &[b"JSON.SET", &key, b"$", doc.as_bytes()]), b"+OK\r\n");
            docs.push((cell, prefix, key, doc, price));
        }
    }
    let create: [&[u8]; 9] =
        [b"INF.IDX", b"CREATE", b"by_price", b"ON", b"docs", b"PATH", b"$.price", b"TYPE", b"f64"];
    assert_eq!(call(&mut c, &create), b"+OK\r\n");
    let ready = b"SELECT COUNT(*) FROM docs WHERE price >= 0";
    let deadline = hang::Deadline::hang("the index's first serving");
    while !call(&mut c, &[b"INF.QL", ready]).starts_with(b"*2\r\n") {
        deadline.check(|| "the index never served".to_owned());
        std::thread::sleep(Duration::from_millis(20));
    }
    for resp3 in [false, true] {
        if resp3 {
            hello3(&mut c);
        }
        for (cell, prefix, key, doc, price) in &docs {
            let at = format!("{prefix} on cell {cell}, resp3 {resp3}");
            let get = call(&mut c, &[b"JSON.GET", key]);
            let text = String::from_utf8_lossy(key);
            let point = format!("SELECT * FROM docs WHERE $key = '{text}'");
            let point = call(&mut c, &[b"INF.QL", point.as_bytes()]);
            let range = format!("SELECT * FROM docs WHERE price >= {price} AND price <= {price}");
            let range = call(&mut c, &[b"INF.QL", range.as_bytes()]);
            let shown = |reply: &[u8]| {
                let head = String::from_utf8_lossy(&reply[..reply.len().min(64)]).into_owned();
                format!("{at}: {} B, {head:?}", reply.len())
            };
            if *prefix == "over" {
                assert!(get == REPLY_TOO_LARGE, "JSON.GET, {}", shown(&get));
                assert!(point == REPLY_TOO_LARGE, "the point, {}", shown(&point));
                assert!(range == REPLY_TOO_LARGE, "the stub's fetch, {}", shown(&range));
                continue;
            }
            assert!(get == bulk_frame(doc.as_bytes()), "JSON.GET, {}", shown(&get));
            let pair = pair(key, doc.as_bytes());
            assert!(point == point_page(resp3, &pair), "the point, {}", shown(&point));
            // The stub's page may carry a cursor: its leg stood at the stub.
            let paged = range.starts_with(b"*2\r\n") && range.ends_with(&pair);
            assert!(paged, "the stub's fetch, {}", shown(&range));
        }
    }
    drop(c);
    node.stop();
    std::fs::remove_dir_all(&dir).ok();
}

/// A document text whose stored form is `stored` canonical bytes: its pad
/// sized from the parser's measure of a first draft, then measured again.
fn document_of_stored(price: u32, stored: usize) -> String {
    let text = |pad: usize| format!("{{\"price\":{price},\"pad\":\"{}\"}}", "x".repeat(pad));
    let measured =
        |text: &str| inf_doc::JsonParser::new().parse(text.as_bytes()).expect("json").len();
    let draft = 16_000_000;
    let pad = draft + stored - measured(&text(draft));
    let doc = text(pad);
    assert_eq!(measured(&doc), stored, "the document's stored bytes");
    doc
}

/// Two cells, the default reply limit, one connection on cell 0. On each
/// cell, the connection's own and its peer, a document at the store's cap
/// (`DOC_IDOC_BYTES_MAX` canonical bytes) and one a byte under it: its
/// `$key` point and a range page whose one match it is (a
/// stub, then its fetch) answer its pair, the document the test wrote, in
/// RESP2. A byte past the cap is refused by `JSON.SET`, so the cap row is
/// at the cap. The oracle is the test's own text; red while the
/// coordinator's whole allowance was the document's bytes alone: its
/// cell's item, its position, tag and length beside the document, passed
/// it, `-ERR internal: query leg`, while the peer's stream served the pair.
#[test]
fn a_fetch_at_the_stores_document_cap_answers_its_pair_on_every_cell() {
    const CAP_CELLS: u16 = 2;
    let cap = inf_store::limits::DOC_IDOC_BYTES_MAX;
    let dir = temp_data_dir("ql-fetch-cap");
    let (node, _log) =
        Node::start_recorded_in(CAP_CELLS, Some(dir.clone()), StoreConfig::default());
    let mut c = conn_on_cell(&node, 0);
    assert_eq!(call(&mut c, &[b"INF.NS", b"CREATE", b"docs"]), b"+OK\r\n");
    assert_eq!(call(&mut c, &[b"INF.NS", b"USE", b"docs"]), b"+OK\r\n");
    let over = key_for_cell_prefixed(CAP_CELLS, 0, "over");
    let past = document_of_stored(1, cap + 1);
    let refused = call(&mut c, &[b"JSON.SET", &over, b"$", past.as_bytes()]);
    assert!(refused.starts_with(b"-"), "a byte past the cap is refused");
    drop(past);
    let create: [&[u8]; 9] =
        [b"INF.IDX", b"CREATE", b"by_price", b"ON", b"docs", b"PATH", b"$.price", b"TYPE", b"f64"];
    assert_eq!(call(&mut c, &create), b"+OK\r\n");
    let ready = b"SELECT COUNT(*) FROM docs WHERE price >= 0";
    let deadline = hang::Deadline::hang("the index's first serving");
    while !call(&mut c, &[b"INF.QL", ready]).starts_with(b"*2\r\n") {
        deadline.check(|| "the index never served".to_owned());
        std::thread::sleep(Duration::from_millis(20));
    }
    for cell in 0..CAP_CELLS {
        for (prefix, stored) in [("cap", cap), ("under", cap - 1)] {
            let price = 10 * u32::from(cell) + u32::from(stored == cap);
            let key = key_for_cell_prefixed(CAP_CELLS, cell, prefix);
            let doc = document_of_stored(price, stored);
            assert_eq!(call(&mut c, &[b"JSON.SET", &key, b"$", doc.as_bytes()]), b"+OK\r\n");
            let at = format!("{prefix} on cell {cell}, key {} B", key.len());
            let pair = pair(&key, doc.as_bytes());
            let text = String::from_utf8_lossy(&key).into_owned();
            let point = format!("SELECT * FROM docs WHERE $key = '{text}'");
            let point = call(&mut c, &[b"INF.QL", point.as_bytes()]);
            let head =
                |reply: &[u8]| String::from_utf8_lossy(&reply[..reply.len().min(64)]).into_owned();
            assert!(point == point_page(false, &pair), "the point, {at}: {:?}", head(&point));
            let range = format!("SELECT * FROM docs WHERE price >= {price} AND price <= {price}");
            let range = call(&mut c, &[b"INF.QL", range.as_bytes()]);
            let paged = range.starts_with(b"*2\r\n") && range.ends_with(&pair);
            assert!(paged, "the stub's fetch, {at}: {:?}", head(&range));
            assert_eq!(call(&mut c, &[b"DEL", &key]), b":1\r\n");
        }
    }
    drop(c);
    node.stop();
    std::fs::remove_dir_all(&dir).ok();
}
