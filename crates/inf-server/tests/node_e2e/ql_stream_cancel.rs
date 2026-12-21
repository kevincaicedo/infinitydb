//! An `INF.QL` page that breaks after its stub's stream opened (ADR-0237
//! D8.4; ADR-0229 D5) cancels the stream at the connection's head, answers
//! the page's line alone, and gives the connection its stream entry back:
//! the next command is answered, and the next stream page is served.

use super::*;

/// Two cells, a connection on cell 0, a document past one leg's stored
/// bytes on cell 1: a range page whose one match it is streams it. The
/// fault point `ql_stream_abandoned`, armed at its coordinator's second
/// stream, breaks that page after its stream opened. The first page is the
/// document's pair; the second is `-ERR internal: query page` with no byte
/// of the document; a `PING` pipelined behind it answers next, and a third
/// page is the pair again, so the cancel returned the connection's entry
/// and the producer's slot.
#[test]
fn a_page_broken_after_its_stream_opened_answers_its_line_and_serves_the_next() {
    use inf_foundation::fault::FaultSpec;
    const CELLS: u16 = 2;
    let dir = temp_data_dir("ql-stream-cancel");
    let faults = vec![(inf_server::fault::QL_STREAM_ABANDONED, FaultSpec::Nth(2))];
    let node = Node::start_durable_with_faults(CELLS, &dir, faults);
    let mut c = conn_on_cell(&node, 0);
    assert_eq!(replies(&mut c, &cmd(&[b"INF.NS", b"CREATE", b"docs"]), 1), b"+OK\r\n");
    assert_eq!(replies(&mut c, &cmd(&[b"INF.NS", b"USE", b"docs"]), 1), b"+OK\r\n");
    let key = key_for_cell_prefixed(CELLS, 1, "big");
    let doc = format!("{{\"price\":7,\"pad\":\"{}\"}}", "x".repeat(70_000));
    let set = cmd(&[b"JSON.SET", &key, b"$", doc.as_bytes()]);
    assert_eq!(replies(&mut c, &set, 1), b"+OK\r\n");
    let create: [&[u8]; 9] =
        [b"INF.IDX", b"CREATE", b"by_price", b"ON", b"docs", b"PATH", b"$.price", b"TYPE", b"f64"];
    assert_eq!(replies(&mut c, &cmd(&create), 1), b"+OK\r\n");
    let ready = cmd(&[b"INF.QL", b"SELECT COUNT(*) FROM docs WHERE price >= 0"]);
    let deadline = hang::Deadline::hang("the index's first serving");
    while !replies(&mut c, &ready, 1).ends_with(b":1\r\n:1\r\n") {
        deadline.check(|| "the index never served the document".to_owned());
        std::thread::sleep(Duration::from_millis(20));
    }
    let statement = cmd(&[b"INF.QL", b"SELECT * FROM docs WHERE price >= 7"]);
    let document = bulk_frame(doc.as_bytes());
    let served = replies(&mut c, &statement, 1);
    assert!(served.ends_with(&document), "the control: the page streams its pair");
    let mut pipelined = statement.clone();
    pipelined.extend_from_slice(&cmd(&[b"PING"]));
    let broken = replies(&mut c, &pipelined, 2);
    let shown = String::from_utf8_lossy(&broken[..broken.len().min(96)]).into_owned();
    let want: &[u8] = b"-ERR internal: query page\r\n+PONG\r\n";
    assert!(broken == want, "the page's line alone, then the PING: {shown:?}");
    let again = replies(&mut c, &statement, 1);
    assert!(again.ends_with(&document), "the next stream page is served");
    drop(c);
    node.stop();
    std::fs::remove_dir_all(&dir).ok();
    receipt::verified("ql_stream_abandoned", "stream-cancelled-line-alone");
}

/// Writes `request` and reads `count` whole replies.
fn replies(conn: &mut TcpStream, request: &[u8], count: usize) -> Vec<u8> {
    conn.write_all(request).expect("write");
    let mut reply = Vec::new();
    let mut chunk = [0u8; 16_384];
    loop {
        let mut at = 0;
        let mut whole = 0;
        while whole < count {
            match reply_len(&reply, at) {
                Ok(Some(len)) => {
                    at += len;
                    whole += 1;
                }
                Ok(None) => break,
                Err(error) => panic!("not RESP: {error}"),
            }
        }
        if whole == count {
            let shown = String::from_utf8_lossy(&reply[..reply.len().min(96)]).into_owned();
            assert_eq!(at, reply.len(), "nothing behind the replies: {shown:?}");
            return reply;
        }
        let read = conn.read(&mut chunk).expect("read");
        assert!(read > 0, "the server closed mid-reply");
        reply.extend_from_slice(&chunk[..read]);
    }
}
