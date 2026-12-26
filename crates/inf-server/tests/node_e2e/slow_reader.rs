//! A client that writes its whole pipeline before it reads a byte (ADR-0249
//! D8, D10, D11): past its connection's reply account its later commands wait
//! unexecuted, where Redis runs them all and keeps their replies; `timeout`
//! still closes it, and once it reads every command is answered, in order.
//!
//! A command that waits is seen by an effect: the pipeline ends in a `SET` of
//! the cell's own key, which another client of the cell looks for. Once a
//! command is held only the client's read frees it, so a `SET` not run then
//! stays not run: no verdict reads a clock.

use super::*;

const CELLS: u16 = 4;

/// The account's bound on a node of up to 32 cells, 2 MiB.
const ACCOUNT_BYTES: u64 = 2 << 20;

/// What one of its receivers counts, a reply chunk.
const CHUNK_BYTES: u64 = 65_536;

/// The pipeline a client of cell 0 wrote, and what it is owed.
struct Pipelined {
    stuck: TcpStream,
    /// Another client of cell 0.
    looker: TcpStream,
    value: Vec<u8>,
    gets: usize,
    done: Vec<u8>,
}

/// `gets` `GET`s of one value of cell 0, then a `SET`, in one write on a
/// client of cell 0 that has read nothing of them.
fn pipelined(node: &Node, value_bytes: usize, gets: usize) -> Pipelined {
    let key = key_for_cell_prefixed(CELLS, 0, "slow");
    let done = key_for_cell_prefixed(CELLS, 0, "done");
    let value = vec![b'v'; value_bytes];
    let mut looker = conn_on_cell(node, 0);
    looker.write_all(&cmd(&[b"SET", &key, &value])).expect("write");
    read_exactly(&mut looker, b"+OK\r\n");
    let mut stuck = conn_on_cell(node, 0);
    let mut pipeline = cmd(&[b"GET", &key]).repeat(gets);
    pipeline.extend(cmd(&[b"SET", &done, b"1"]));
    stuck.write_all(&pipeline).expect("write");
    Pipelined { stuck, looker, value, gets, done }
}

/// Whether the pipeline's `SET` ran, asked on `conn`.
fn ran(conn: &mut TcpStream, done: &[u8]) -> bool {
    conn.write_all(&cmd(&[b"EXISTS", done])).expect("write");
    read_line(conn) == b":1\r\n"
}

/// A tripwire of `conn`'s cell, 0 where its server has none of the name.
fn tripwire(conn: &mut TcpStream, name: &str) -> u64 {
    let text = info_text(conn, b"tripwires");
    let value = text.lines().find_map(|line| line.strip_prefix(&format!("{name}:")));
    value.map_or(0, |value| value.trim().parse().expect("a count"))
}

impl Pipelined {
    /// Waits until a command is held outside dispatch. Red if the `SET`
    /// behind every `GET` ran first: the server made every reply of a client
    /// that reads none.
    fn until_held(&mut self) {
        let deadline = hang::Deadline::hang("a command held for room in its reply account");
        while tripwire(&mut self.looker, "conn_reply_holds") == 0 {
            self.assert_waits();
            deadline.check(|| "no command was held and the pipeline did not end".to_owned());
        }
        self.assert_waits();
    }

    /// Waits until the server executes no more of the pipeline: a command is
    /// held, or the `SET` ran.
    fn until_stopped(&mut self) {
        let deadline = hang::Deadline::hang("the pipeline held or executed to its end");
        while tripwire(&mut self.looker, "conn_reply_holds") == 0
            && !ran(&mut self.looker, &self.done)
        {
            deadline.check(|| "the pipeline neither stopped nor ended".to_owned());
        }
    }

    fn assert_waits(&mut self) {
        assert!(
            !ran(&mut self.looker, &self.done),
            "reply-unpaced: a client that read nothing had its whole pipeline executed"
        );
    }

    /// Reads the pipeline to its end: every reply whole, once, in order, and
    /// the `SET`'s effect.
    fn read_whole(&mut self) {
        for at in 0..self.gets {
            let reply = read_bulk(&mut self.stuck);
            assert!(reply == self.value, "reply-order: reply {at} is not the value it read");
        }
        read_exactly(&mut self.stuck, b"+OK\r\n");
        assert!(ran(&mut self.looker, &self.done), "the pipeline's last command took effect");
    }
}

/// 64 `GET`s of 1 MiB and a `SET` written before a byte is read, with no
/// output limit: the `SET` waits unexecuted, the account is charged at the
/// most a reply rendered whole for each receiver it has, half the pipeline,
/// and a client that then reads is answered whole. PARSE alone stops at the
/// bound and one reply; the pump, once the sockets took those, promises 32
/// commands before the first settles, so a read of the gauge between the two
/// is no bound of either.
#[test]
fn a_pipeline_written_first_waits_for_its_reader() {
    const VALUE_BYTES: usize = 1 << 20;
    let node = Node::start(CELLS);
    let mut client = pipelined(&node, VALUE_BYTES, 64);
    client.until_held();
    let most = tripwire(&mut client.looker, "conn_reply_bytes_max");
    let bound = ACCOUNT_BYTES / CHUNK_BYTES * (VALUE_BYTES as u64 + CHUNK_BYTES);
    assert!(most <= bound, "reply-bound: {most} B charged, past {bound} B");
    client.read_whole();
    node.stop();
}

/// 512 `GET`s of 60 KiB under a `normal` hard limit of 8 MiB, below the
/// replies' 30 MiB and above the account: Redis closes the client, and here it
/// is paced under the limit and kept. The replies are under one chunk: larger
/// ones are rendered whole, up to 32 at once, and can pass a limit yet. The
/// limit's own control is
/// `client_output_buffer_limit_normal_kills_a_non_reading_client`, at 1 MiB.
#[test]
fn an_output_limit_above_the_account_never_closes_a_paced_client() {
    let node = Node::start(CELLS);
    let mut admin = node.connect();
    let limit: &[u8] = b"normal 8mb 0 0";
    admin
        .write_all(&cmd(&[b"CONFIG", b"SET", b"client-output-buffer-limit", limit]))
        .expect("write");
    read_exactly(&mut admin, b"+OK\r\n");
    let mut client = pipelined(&node, 60 << 10, 512);
    client.until_stopped();
    let assert_kept = |looker: &mut TcpStream, when: &str| {
        let stats = info_text(looker, b"stats");
        let closed = info_field(&stats, "client_output_buffer_limit_disconnections");
        assert_eq!(closed, 0, "limit-closed: the limit closed a client the account paces, {when}");
    };
    assert_kept(&mut client.looker, "unread");
    client.read_whole();
    assert_kept(&mut client.looker, "read");
    assert!(
        tripwire(&mut client.looker, "conn_reply_holds") > 0,
        "VACUOUS limit-unpaced: no command was held"
    );
    let most = tripwire(&mut client.looker, "conn_reply_bytes_max");
    assert!(most <= ACCOUNT_BYTES, "reply-bound: {most} B charged, past {ACCOUNT_BYTES} B");
    node.stop();
}

/// The silent clients whose closes the stuck one is judged by: two on a quiet
/// box, the rest for one whose sockets fill slowly, since each send taken
/// restarts the stuck client's clock. Red once so many were closed.
const SILENT_MIN: usize = 2;
const SILENT_MAX: usize = 8;

/// 256 `GET`s of 60 KiB, past what loopback's socket buffers take of a client
/// that reads nothing, then `timeout 2`: the head waits on that client's read,
/// so the server closes it though commands are queued behind the head, by the
/// time silent clients admitted after it are closed. Its queue then runs to its
/// end with every reply dropped, which the `SET` shows. Engagement: a command
/// was held before `timeout` was set, and the client reads less than its
/// replies before the close.
#[test]
fn timeout_closes_a_client_that_does_not_read_its_pipeline() {
    const GETS: usize = 256;
    let node = Node::start(CELLS);
    let mut client = pipelined(&node, 60 << 10, GETS);
    client.until_held();
    let most = tripwire(&mut client.looker, "conn_reply_bytes_max");
    assert!(most <= ACCOUNT_BYTES, "reply-bound: {most} B charged, past {ACCOUNT_BYTES} B");
    let Pipelined { mut stuck, looker, value, done, .. } = client;
    drop(looker);
    let mut admin = node.connect();
    admin.write_all(&cmd(&[b"CONFIG", b"SET", b"timeout", b"2"])).expect("write");
    read_exactly(&mut admin, b"+OK\r\n");
    let open = |node: &Node| !ran(&mut conn_on_cell(node, 0), &done);
    let mut silent = 0;
    while silent < SILENT_MIN || (silent < SILENT_MAX && open(&node)) {
        assert_closed(&mut conn_on_cell(&node, 0), "a silent client admitted after the stuck one");
        silent += 1;
    }
    assert!(
        !open(&node),
        "unread-kept: {silent} clients admitted after the one that does not read its pipeline \
         are closed, and that one is still open"
    );
    let mut delivered = 0;
    drain_to_close(&mut stuck, "a client that did not read its pipeline", |bytes| {
        delivered += bytes.len();
    });
    assert!(delivered < GETS * value.len(), "VACUOUS unread-fits: the sockets took every reply");
    node.stop();
}

/// What ends an answer: the `ECHO` behind its command.
#[cfg(feature = "query")]
const MARK: &[u8] = b"$3\r\nEND\r\n";

/// `command`'s whole answer, read as it comes.
#[cfg(feature = "query")]
fn answer(conn: &mut TcpStream, command: &[u8]) -> Vec<u8> {
    conn.write_all(&[command, &cmd(&[b"ECHO", b"END"])].concat()).expect("write");
    let (mut read, mut piece) = (Vec::new(), [0; 4096]);
    while !read.ends_with(MARK) {
        let got = conn.read(&mut piece).expect("an answer");
        assert!(got > 0, "the node closed the client: {} B read", read.len());
        read.extend_from_slice(&piece[..got]);
    }
    read.truncate(read.len() - MARK.len());
    read
}

/// The shipped node of one cell, where a gather's one leg is its own and a page of an index still
/// wants three receivers: 512 of each command that asks for its legs' receivers, and a `SET`,
/// written before a byte is read, wait within the account, and a client that then reads is answered
/// whole and in order (ADR-0249 D2, D8). The simulator's schedules of those commands need a peer.
#[cfg(feature = "query")]
#[test]
fn one_cells_gathers_and_pages_wait_for_their_reader() {
    const COMMANDS: usize = 512;
    let dir = temp_data_dir("one-cell-reader");
    let node = Node::start_durable(1, &dir);
    let mut looker = node.connect();
    let mut set = |command: &[&[u8]]| assert_eq!(answer(&mut looker, &cmd(command)), b"+OK\r\n");
    let value = vec![b'v'; 40 << 10];
    set(&[b"SET", b"wide", &value]);
    for at in 0..256 {
        set(&[b"SET", format!("list:{at:0>200}").as_bytes(), b"1"]);
    }
    let document = |price: usize| format!(r#"{{"price":{price},"body":"{}"}}"#, "b".repeat(2_000));
    set(&[b"JSON.SET", b"doc", b"$", document(0).as_bytes()]);
    set(&[b"INF.NS", b"CREATE", b"docs", b"MODE", b"memory"]);
    set(&[b"INF.NS", b"USE", b"docs"]);
    set(&[
        b"INF.IDX",
        b"CREATE",
        b"by_price",
        b"ON",
        b"docs",
        b"PATH",
        b"$.price",
        b"TYPE",
        b"i64",
    ]);
    for at in 0..20 {
        set(&[b"JSON.SET", format!("d{at}").as_bytes(), b"$", document(at).as_bytes()]);
    }
    let mut looker = node.connect();
    let page = cmd(&[b"INF.QL", b"SELECT * FROM docs WHERE price >= 0"]);
    let deadline = hang::Deadline::hang("the index's first whole page");
    while answer(&mut looker, &page).len() < 40_000 {
        deadline.check(|| "the index never served its documents".to_owned());
    }
    let documents: Vec<&[u8]> = [&b"JSON.MGET"[..]]
        .into_iter()
        .chain(std::iter::repeat_n(&b"doc"[..], 20))
        .chain([&b"$"[..]])
        .collect();
    let commands = [
        ("MGET", cmd(&[b"MGET", b"wide", b"none"])),
        ("KEYS", cmd(&[b"KEYS", b"list:*"])),
        ("JSON.MGET", cmd(&documents)),
        ("INF.QL", page),
    ];
    for (name, command) in commands {
        let one = answer(&mut looker, &command);
        assert!((40_000..CHUNK_BYTES as usize).contains(&one.len()), "{name}: {} B", one.len());
        let waited = tripwire(&mut looker, "conn_reply_holds");
        let mut stuck = node.connect();
        let done = format!("done:{name}").into_bytes();
        let pipeline = [command.repeat(COMMANDS), cmd(&[b"SET", &done, b"1"])].concat();
        stuck.write_all(&pipeline).expect("write");
        let deadline = hang::Deadline::hang("a command held for room in its reply account");
        while tripwire(&mut looker, "conn_reply_holds") == waited {
            deadline.check(|| format!("{name}: no command was held"));
        }
        assert!(!ran(&mut looker, &done), "reply-unpaced: {name}: the whole pipeline ran unread");
        for at in 0..COMMANDS {
            let mut read = vec![0; one.len()];
            stuck.read_exact(&mut read).expect("an answer");
            assert!(read == one, "reply-order: {name}: answer {at} is not the one read alone");
        }
        read_exactly(&mut stuck, b"+OK\r\n");
        assert!(ran(&mut looker, &done), "{name}: the pipeline's last command took effect");
    }
    let most = tripwire(&mut looker, "conn_reply_bytes_max");
    assert!(most <= ACCOUNT_BYTES, "reply-bound: {most} B charged, past {ACCOUNT_BYTES} B");
    node.stop();
}
