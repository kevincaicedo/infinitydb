//! A streamed reply whose receiver the allocator refuses at the open (ADR-0249 D4) is one whole
//! `-TRYAGAIN` with no byte of its value, on a connection that goes on.

use super::*;

/// Two cells, a client on cell 0, and on cell 1 a document past one chunk, so its reply streams.
/// The fault point `reply_receiver_refused`, armed at each cell's first receiver, refuses the
/// first `JSON.GET`'s. Pipelined behind it, a `PING`, a `GET` on cell 1 and the same `JSON.GET`
/// answer in order, the last whole, so the refused stream gave back its connection's one entry and
/// its slot at cell 1. Engagement: a `-TRYAGAIN` while cell 1 refused no open, so the receiver's.
#[test]
fn a_refused_receiver_answers_one_tryagain_and_its_connection_goes_on() {
    use inf_foundation::fault::FaultSpec;
    const CELLS: u16 = 2;
    let dir = temp_data_dir("receiver-refused");
    let faults = vec![(inf_server::fault::REPLY_RECEIVER_REFUSED, FaultSpec::Nth(1))];
    let node = Node::start_durable_with_faults(CELLS, &dir, faults);
    let mut client = conn_on_cell(&node, 0);
    let mut owner = conn_on_cell(&node, 1);
    let document = format!("{{\"pad\":\"{}\"}}", "x".repeat(100_000)).into_bytes();
    assert!(document.len() > inf_fabric::limits::REPLY_CHUNK_BYTES_MAX, "it streams");
    let key = key_for_cell_prefixed(CELLS, 1, "document");
    let beside = key_for_cell_prefixed(CELLS, 1, "string");
    let mut sets = cmd(&[b"JSON.SET", &key, b"$", &document]);
    sets.extend_from_slice(&cmd(&[b"SET", &beside, b"value"]));
    client.write_all(&sets).expect("write");
    read_exactly(&mut client, b"+OK\r\n+OK\r\n");
    assert_eq!(streams(&mut client).conn_max, 0, "no stream before the armed one");

    let get = cmd(&[b"JSON.GET", &key]);
    let mut pipeline = get.clone();
    pipeline.extend_from_slice(&cmd(&[b"PING"]));
    pipeline.extend_from_slice(&cmd(&[b"GET", &beside]));
    pipeline.extend_from_slice(&get);
    client.write_all(&pipeline).expect("write");
    let refusal = inf_wire::Refusal::CapacityBusy(inf_wire::Domain::Reply).render();
    assert!(refusal.starts_with("TRYAGAIN "), "a refusal a client may retry: {refusal}");
    let mut want = format!("-{refusal}\r\n+PONG\r\n").into_bytes();
    want.extend_from_slice(&bulk_frame(b"value"));
    want.extend_from_slice(&bulk_frame(&document));
    read_exactly(&mut client, &want);

    // The second read opens beside the first, or after it is answered.
    let opened = streams(&mut client).conn_max;
    assert!((1..=2).contains(&opened), "engagement: the client's cell opened {opened} streams");
    let producer = streams(&mut owner);
    assert_eq!(producer.opens_refused, 0, "engagement: the producer refused it, not the receiver");
    assert_eq!(producer.in_use, 0, "stream-leaked: a producer's slot");
    client.write_all(&cmd(&[b"PING"])).expect("write");
    read_exactly(&mut client, b"+PONG\r\n");
    drop((client, owner));
    node.stop();
    std::fs::remove_dir_all(&dir).ok();
    receipt::verified("reply_receiver_refused", "stream-refused-line-alone");
}

/// One cell's reply streams, as its `INFO` reads them.
struct Streams {
    /// The most entries one of its connections had out at once.
    conn_max: u64,
    /// Its producer's streams, and the opens its slots refused.
    in_use: u64,
    opens_refused: u64,
}

fn streams(conn: &mut TcpStream) -> Streams {
    let info = info_text(conn, b"tripwires");
    Streams {
        conn_max: info_field(&info, "conn_streams_max"),
        in_use: info_field(&info, "reply_streams_in_use"),
        opens_refused: info_field(&info, "reply_stream_opens_refused"),
    }
}
