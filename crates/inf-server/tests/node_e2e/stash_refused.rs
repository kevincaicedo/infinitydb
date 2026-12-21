//! A stopped connection whose kept bytes the allocator refuses (ADR-0229 D7) closes unanswered:
//! the commands its reader queued before the stop run, nothing after them does, and the next
//! connection is served.

use super::*;

/// Two cells and a client on cell 0, whose `INF.NS CREATE` waits on a held catalog swap, so its
/// pump runs none of the `SET`s behind it: the reader stops at the queue's 1,024 entries with
/// megabytes of the pipeline still coming, and the buffer that arrives next would start its stash.
/// The fault point `conn_stash_reserve_fail`, armed at each cell's first growth, refuses it.
/// Engagement, read before the swap lands: one stop, one refusal, no close at the stash's bound.
/// The queue holds the 1,024 `SET`s, or 1,023 where one take brought it the `CREATE` too.
#[test]
fn a_refused_stash_closes_its_connection_and_the_commands_before_the_stop_run() {
    use inf_foundation::fault::FaultSpec;
    const SETS: usize = 100_000;
    const QUEUED: usize = inf_server::limits::CONN_QUEUE_ENTRIES_HIGH_WATER;
    let dir = temp_data_dir("stash-refused");
    let node = Node::start_cfg_default(
        2,
        Some(dir.clone()),
        CkptTrigger::Manual,
        Default::default(),
        vec![(inf_server::fault::CONN_STASH_RESERVE_FAIL, FaultSpec::Nth(1))],
        false,
        false,
        false,
        None,
        inf_log::SegmentIoMode::Buffered,
        None,
        Default::default(),
        Some(Arc::new(AtomicBool::new(true))),
        None,
        None,
        Vec::new(),
        NodeExtras::default(),
    );
    let mut observer = conn_on_cell(&node, 0);
    let mut client = conn_on_cell(&node, 0);
    let name = |number: usize| format!("before-the-stop:{number}").into_bytes();
    let mut writer = client.try_clone().expect("a second handle");
    let sender = std::thread::spawn(move || {
        let mut pipeline = cmd(&[b"INF.NS", b"CREATE", b"held", b"MODE", b"memory"]);
        for number in 0..SETS {
            pipeline.extend_from_slice(&cmd(&[b"SET", &name(number), &[b'v'; 64]]));
        }
        // The node closes the connection as the pipeline arrives, so a write may be refused.
        let _ = writer.write_all(&pipeline);
    });
    let deadline = hang::Deadline::hang("the stash's refusal");
    while readers(&mut observer)[1] == 0 {
        deadline.check(|| "engagement: no kept byte met the armed fault".to_owned());
        std::thread::yield_now();
    }
    assert_eq!(
        readers(&mut observer),
        [1, 1, 0],
        "engagement: one stop, one refusal, none at the bound"
    );
    let mut answered = Vec::new();
    // An end or a reset: the kernel resets a socket closed over unread bytes. A read that meets
    // its hang bound is a connection the refusal left open.
    if let Err(error) = client.read_to_end(&mut answered) {
        let reset = error.kind() == std::io::ErrorKind::ConnectionReset;
        assert!(reset, "stash-refused: the connection is still open: {error}");
    }
    assert!(answered.is_empty(), "the connection closes unanswered");
    sender.join().expect("the sender");
    assert_eq!(size(&mut observer), 0, "engagement: the queue waits on the CREATE");
    node.land_held_persists(1);
    let deadline = hang::Deadline::hang("the queue's run");
    while size(&mut observer) < QUEUED - 1 {
        deadline.check(|| "the commands before the stop never ran".to_owned());
        std::thread::yield_now();
    }
    let mut next = conn_on_cell(&node, 0);
    let ran = (0..QUEUED).filter(|&number| {
        next.write_all(&cmd(&[b"EXISTS", &name(number)])).expect("write");
        read_line(&mut next) == b":1\r\n"
    });
    let ran: Vec<usize> = ran.collect();
    assert!(ran.len() >= QUEUED - 1, "queue-ran: {} of the {QUEUED} queued", ran.len());
    assert!(ran.iter().copied().eq(0..ran.len()), "queue-ran: a queued SET was passed over");
    assert_eq!(size(&mut observer), ran.len(), "a SET behind the stop ran");
    assert_eq!(readers(&mut observer)[2], 0, "no stash passed its bound");
    drop((client, next));
    node.stop();
    std::fs::remove_dir_all(&dir).ok();
    receipt::verified("conn_stash_reserve_fail", "stash-refused-closes-queue-ran");
}

/// The cell's stops, its stashes the allocator refused, and those closed at their bound.
fn readers(conn: &mut TcpStream) -> [u64; 3] {
    let info = info_text(conn, b"tripwires");
    ["conn_stops", "conn_stash_alloc_refused", "conn_stash_closes"]
        .map(|field| info_field(&info, field))
}

/// The node's keys.
fn size(conn: &mut TcpStream) -> usize {
    conn.write_all(&cmd(&[b"DBSIZE"])).expect("write");
    let line = String::from_utf8(read_line(conn)).expect("ascii");
    line.trim_start_matches(':').trim().parse().expect("an integer reply")
}
