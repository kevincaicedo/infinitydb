//! What a read counts in `INFO stats`, against the oracle's `GET`: a served read and a wrong type
//! are one hit, a missing key one miss, whatever the value's length and whichever cell the client
//! is on. The oracle has no `JSON.GET`, so a document's read is held to the `GET` of the same
//! case: a module's read opens its key with the same lookup, which counts unless it is told not to.

use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::Path;

use compat::harness::{hang, infinityd, oracle, read_frames};
use inf_foundation::CellId;
use inf_store::SlotRouter;

/// The reads of one case.
const READS: u64 = 5;

/// A value past one chunk of a reply, 64 KiB: a document's, read from another cell, is a stream.
const LONG: usize = 200_000;

/// What the key holds when it is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    Short,
    Long,
    WrongType,
    Missing,
}

/// What the read asks its key for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asks {
    Text,
    Document,
}

impl Asks {
    fn command(self) -> &'static [u8] {
        match self {
            Asks::Text => b"GET",
            Asks::Document => b"JSON.GET",
        }
    }
}

#[test]
fn a_read_counts_as_the_oracles_get_wherever_its_client_is() {
    let (_oracle_guard, mut redis) = oracle();
    let cases = [Case::Short, Case::Long, Case::WrongType, Case::Missing];
    let expected = cases.map(|case| {
        let key = format!("counted:{case:?}").into_bytes();
        match case {
            Case::Short => set(&mut redis, &[b"SET", &key, b"v"]),
            Case::Long => set(&mut redis, &[b"SET", &key, &[b'v'; LONG]]),
            Case::WrongType => {
                assert_eq!(call(&mut redis, &[b"RPUSH", &key, b"v"]), b":1\r\n");
            }
            Case::Missing => {}
        }
        let before = counters(&mut redis);
        for _ in 0..READS {
            shape(case, &call(&mut redis, &[b"GET", &key]));
        }
        since(before, counters(&mut redis))
    });
    assert_eq!(expected, [(READS, 0), (READS, 0), (READS, 0), (0, READS)], "the oracle's own");
    let mut failures = Vec::new();
    for cells in [1u16, 4] {
        let Some((_guard, first)) = infinityd(cells, Path::new(env!("CARGO_TARGET_TMPDIR"))) else {
            eprintln!("SKIPPED: INFINITYD_BIN unset — a read's INFO counters not run");
            return;
        };
        let addr = first.peer_addr().expect("the node's address");
        let owner = cells - 1;
        let mut at_owner = client_on(addr, owner);
        for reader in (0..cells).filter(|cell| *cell == 0 || *cell == owner) {
            let mut client = client_on(addr, reader);
            for (case, want) in cases.into_iter().zip(expected) {
                for asks in [Asks::Text, Asks::Document] {
                    let stem = format!("counted:{case:?}:{asks:?}");
                    let key = key(cells, owner, &stem);
                    store(&mut at_owner, case, asks, &key);
                    let before = counters(&mut at_owner);
                    for _ in 0..READS {
                        shape(case, &call(&mut client, &[asks.command(), &key]));
                    }
                    let counted = since(before, counters(&mut at_owner));
                    if counted != want {
                        failures.push(format!(
                            "{stem}, {cells} cells, read at cell {reader} of a key of {owner}: \
                             {counted:?}, the oracle {want:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "miscounted reads:\n{}", failures.join("\n"));
}

/// The case's value under `key`: a document's for a read of documents, a string's for `GET`, and
/// the other's where the type is wrong.
fn store(node: &mut TcpStream, case: Case, asks: Asks, key: &[u8]) {
    let length = match case {
        Case::Missing => return,
        Case::Short | Case::WrongType => 1,
        Case::Long => LONG,
    };
    let text = "v".repeat(length);
    if (asks == Asks::Document) == (case != Case::WrongType) {
        set(node, &[b"JSON.SET", key, b"$", format!("\"{text}\"").as_bytes()]);
    } else {
        set(node, &[b"SET", key, text.as_bytes()]);
    }
}

/// The reply is the case's: a value of its length, a type error or the null.
fn shape(case: Case, reply: &[u8]) {
    let met = match case {
        Case::Short => reply.starts_with(b"$") && reply.len() < 16,
        Case::Long => reply.starts_with(b"$") && reply.len() > LONG,
        Case::WrongType => reply.starts_with(b"-WRONGTYPE"),
        Case::Missing => reply == b"$-1\r\n",
    };
    assert!(met, "{case:?}: {:?}", String::from_utf8_lossy(&reply[..reply.len().min(64)]));
}

fn set(server: &mut TcpStream, argv: &[&[u8]]) {
    assert_eq!(call(server, argv), b"+OK\r\n");
}

fn since(before: (u64, u64), after: (u64, u64)) -> (u64, u64) {
    (after.0 - before.0, after.1 - before.1)
}

/// The connection's cell's hits and misses.
fn counters(server: &mut TcpStream) -> (u64, u64) {
    let info = call(server, &[b"INFO", b"stats"]);
    let text = std::str::from_utf8(&info).expect("INFO text");
    let field = |name: &str| {
        let line = text.lines().find_map(|line| line.strip_prefix(name));
        line.expect("the counter").trim().parse().expect("a count")
    };
    (field("keyspace_hits:"), field("keyspace_misses:"))
}

/// A client whose connection is on `cell`.
fn client_on(addr: SocketAddr, cell: u16) -> TcpStream {
    let connected = |_| {
        let mut client = TcpStream::connect(addr).expect("a client");
        client.set_read_timeout(Some(hang::HANG)).expect("the hang bound");
        let info = call(&mut client, &[b"INFO", b"server"]);
        let text = std::str::from_utf8(&info).expect("INFO text");
        let on = text.lines().find_map(|line| line.strip_prefix("cell:")).expect("its cell");
        (on.trim().parse() == Ok(cell)).then_some(client)
    };
    (0..256).find_map(connected).expect("a client on the cell")
}

fn call(server: &mut TcpStream, argv: &[&[u8]]) -> Vec<u8> {
    let mut wire = format!("*{}\r\n", argv.len()).into_bytes();
    for arg in argv {
        wire.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        wire.extend_from_slice(arg);
        wire.extend_from_slice(b"\r\n");
    }
    server.write_all(&wire).expect("write command");
    read_frames(server, &mut Vec::new(), 1)
}

fn key(cells: u16, owner: u16, stem: &str) -> Vec<u8> {
    let router = SlotRouter::new_contiguous(cells);
    (0..10_000)
        .map(|n| format!("{stem}:{n}").into_bytes())
        .find(|key| router.cell_of(SlotRouter::slot_of(key)) == CellId(owner))
        .expect("the owner has a key")
}
