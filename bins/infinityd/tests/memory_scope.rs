#![allow(
    clippy::disallowed_types,
    reason = "test target: std containers in test code, outside cell code (ADR-0163 D2)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test-only: process, socket and filesystem fixtures outside cell code (ADR-0144 D5)"
)]
//! `INFO memory` answers for the node on every connection, with a data
//! directory and without one: a node has one memory board, each cell
//! publishes into it, and whichever cell answers folds the whole of it.
#![cfg(target_os = "linux")]

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;
#[path = "support/resp_client.rs"]
mod resp_client;

use node::{Node, NodeBinary};
use resp_client::Client;

use std::collections::{BTreeMap, BTreeSet};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

const CELLS: &str = "2";
const CONNECTIONS: usize = 8;
/// Keys of the node, about half at each cell.
const KEYS: usize = 200;
/// A cell's receive pool, `--buffers` of `--buf-size` bytes.
const BUFFERS: u64 = 4096;
const BUFFER_BYTES: u64 = 4096;
/// Readings of `used_memory`, more than a cell's turns between two of its
/// publications.
const READINGS: usize = 256;

/// One node of two cells, killed and reaped on drop.
struct Server {
    _child: Node,
    port: u16,
}

fn boot(scratch: &Path, durable: bool) -> Server {
    let stderr = scratch.join("stderr");
    let mut command = NodeBinary::built()
        .command()
        .on_free_port()
        // Every cell answers some of the connections (ADR-0128).
        .args(["--cells", CELLS, "--accept-handoff", "on"])
        .args(["--buffers", &BUFFERS.to_string(), "--buf-size", &BUFFER_BYTES.to_string()]);
    if durable {
        let data = scratch.join("data");
        std::fs::create_dir_all(&data).expect("data directory");
        command = command.args(["--device-probe", "off", "--data-dir"]).arg(data);
    }
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")))
        .spawn()
        .expect("spawn infinityd");
    let deadline = hang::Deadline::hang("the node's boot");
    loop {
        let text = std::fs::read_to_string(&stderr).unwrap_or_default();
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("infinityd exited during boot: {status}: {text}");
        }
        let port = text
            .lines()
            .find_map(|line| line.strip_prefix("infinityd: listening on "))
            .and_then(|port| port.trim().parse().ok());
        if let Some(port) = port
            && TcpStream::connect(("127.0.0.1", port)).is_ok()
        {
            return Server { _child: child, port };
        }
        deadline.check(|| format!("infinityd never came up: {text}"));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The `name:value` lines of one `INFO` section.
fn info(client: &mut Client, section: &[u8]) -> BTreeMap<String, String> {
    let reply = String::from_utf8(client.call(&[b"INFO", section])).expect("utf8");
    reply
        .lines()
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

/// What one connection reads of the node's memory: the scope its sections
/// state, the keyspace pool's bytes and the keys.
fn reading(client: &mut Client) -> [String; 4] {
    let memory = info(client, b"memory");
    let keyspace = info(client, b"keyspace");
    [
        memory["memory_scope"].clone(),
        memory["used_memory_pool"].clone(),
        keyspace["keyspace_scope"].clone(),
        keyspace.get("db0").cloned().unwrap_or_default(),
    ]
}

/// Eight connections, some at each cell, read one total, the node's. A peer's
/// number is its last publication's, up to 64 of its turns old, so the
/// totals are read until they agree; the scope is no matter of time and is
/// judged at the first reading.
fn every_connection_reads_the_node(shape: &str, durable: bool) {
    let scratch = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("memory-scope-{shape}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).expect("scratch directory");
    let server = boot(&scratch, durable);
    let mut clients: Vec<Client> = (0..CONNECTIONS).map(|_| Client::connect(server.port)).collect();
    let cells: BTreeSet<String> =
        clients.iter_mut().map(|client| info(client, b"server")["cell"].clone()).collect();
    assert_eq!(cells.len(), 2, "VACUOUS: the connections stand at cells {cells:?} alone");
    for key in 0..KEYS {
        clients[key % CONNECTIONS].ok(&[b"SET", format!("k:{key}").as_bytes(), &[b'v'; 64]]);
    }
    let keys = format!("keys={KEYS},");
    let deadline = hang::Deadline::hang("one total on every connection");
    loop {
        let readings: Vec<[String; 4]> = clients.iter_mut().map(reading).collect();
        for [memory_scope, _, keyspace_scope, _] in &readings {
            assert_eq!(memory_scope, "node", "{shape}: memory_scope of {readings:?}");
            assert_eq!(keyspace_scope, "node", "{shape}: keyspace_scope of {readings:?}");
        }
        if readings.iter().all(|r| *r == readings[0]) && readings[0][3].starts_with(&keys) {
            break;
        }
        deadline.check(|| format!("{shape}: the connections read {readings:?}"));
        std::thread::sleep(Duration::from_millis(20));
    }
    // Every cell has published, so each total holds each cell's receive pool.
    let pools = cells.len() as u64 * BUFFERS * BUFFER_BYTES;
    for reading in 0..READINGS {
        let memory = info(&mut clients[reading % CONNECTIONS], b"memory");
        let used: u64 = memory["used_memory"].parse().expect("a byte count");
        assert!(used >= pools, "{shape}: reading {reading}: {used} B, under the pools' {pools}");
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn a_memory_only_node_answers_for_every_cell_on_every_connection() {
    every_connection_reads_the_node("memory-only", false);
}

#[test]
fn a_durable_node_answers_for_every_cell_on_every_connection() {
    every_connection_reads_the_node("durable", true);
}
