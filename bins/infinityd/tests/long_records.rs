#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and stamps, not cell code"
)]
//! Records near a tiered namespace's budget, at the wire (ADR-0257 D1): what
//! an operator reads of the longest inline record that the settings in force
//! take, and a tier file which a longer one holds.
//!
//! One cell, no restart: `lowered_settings.rs` has the boots.
#![cfg(target_os = "linux")]

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;
#[path = "support/resp_client.rs"]
mod resp_client;
#[path = "support/server.rs"]
mod server;

use resp_client::Client;
use server::{End, Server, data_root};

use std::time::Duration;

const MIB: usize = 1 << 20;

/// A namespace `t` of `keys` on `c`'s connection, its tail stall at the
/// ceiling: no write of a test here waits on it.
fn create(c: &mut Client, keys: &[&str]) {
    let stall = hang::STALL_MS.to_string();
    let mut create: Vec<&[u8]> =
        vec![b"INF.NS", b"CREATE", b"t", b"MODE", b"durable", b"FSYNC", b"everysec"];
    create.extend([&b"TAIL-STALL-TIMEOUT"[..], stall.as_bytes()]);
    create.extend(keys.iter().map(|key| key.as_bytes()));
    c.ok(&create);
    c.ok(&[b"INF.NS", b"USE", b"t"]);
}

fn set(c: &mut Client, keys: &[&str]) {
    let mut set: Vec<&[u8]> = vec![b"INF.NS", b"SET", b"t"];
    set.extend(keys.iter().map(|key| key.as_bytes()));
    c.ok(&set);
}

/// The counter `name` of `INFO tiering`.
fn tiering(c: &mut Client, name: &str) -> u64 {
    let info = String::from_utf8(c.call(&[b"INFO", b"tiering"])).expect("utf8");
    let field = info.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
    field.unwrap_or_else(|| panic!("no {name}: {info}")).trim().parse().expect("a count")
}

/// Waits until `INFO tiering` reads `want` for `name`.
fn until(c: &mut Client, name: &'static str, want: u64) {
    let deadline = hang::Deadline::hang(name);
    loop {
        let read = tiering(c, name);
        if read == want {
            return;
        }
        deadline.check(|| format!("{name} reads {read}, not {want}"));
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn inline_record_max(c: &mut Client) -> usize {
    let info = c.strings(&[b"INF.NS", b"INFO", b"t"]);
    let at = info.iter().position(|key| key == "inline-record-max").expect("the key");
    info[at + 1].parse().expect("a length")
}

/// The budget is lowered under a 3 MiB record that a sealed tier file holds,
/// with dead ones around it. Compaction empties the rest of the file and
/// leaves that record: the operator reads one kept file, and an idle node
/// reads the device no more. Each read of the record serves it from there,
/// and none promotes it. The budget raised again moves it and the file goes.
#[test]
fn a_file_kept_for_a_long_record_costs_an_idle_node_no_read() {
    let dir = data_root("long-kept");
    let node = Server::boot(&dir, &[]).expect("boots");
    let mut c = Client::connect(node.port);
    create(&mut c, &["MEM-BUDGET", "12mb", "COMPACTION-DEAD-RATIO", "50"]);
    assert_eq!(inline_record_max(&mut c), 8 * MIB, "half of a 16 MiB ring");

    let long = vec![b'l'; 3 * MIB];
    c.ok(&[b"SET", b"long", &long]);
    let small = vec![b's'; 32 << 10];
    let keys: Vec<Vec<u8>> = (0..900).map(|key| format!("s:{key}").into_bytes()).collect();
    for some in keys.chunks(16) {
        let sets: Vec<Vec<&[u8]>> = some.iter().map(|key| vec![b"SET", &key[..], &small]).collect();
        c.ok_all(&sets);
    }
    set(&mut c, &["MEM-BUDGET", "3mb", "BLOB-THRESHOLD", "1mb"]);
    assert_eq!(inline_record_max(&mut c), 2 * MIB, "half of the ring a boot would derive");
    for key in &keys {
        assert_eq!(c.call(&[b"DEL", key]), b":1\r\n");
    }

    until(&mut c, "tiering_long_kept", 1);
    let info = String::from_utf8(c.call(&[b"INFO", b"tiering"])).expect("utf8");
    let of_ns = info.lines().find(|line| line.starts_with("tiering_ns")).expect("the namespace's");
    assert!(of_ns.split(',').any(|field| field.trim_end() == "long_kept=1"), "{of_ns}");
    let served = [b"$3145728\r\n", &long[..], b"\r\n"].concat();
    for read in 1..=3 {
        assert!(c.call(&[b"GET", b"long"]) == served, "read {read} of the long record");
    }
    assert!(tiering(&mut c, "tiering_promote_skip_long") >= 1, "no read offered it to the tail");
    assert_eq!(tiering(&mut c, "tiering_promotions"), 0);
    let reads = tiering(&mut c, "cold_reads_issued");
    // The time a busy loop has to show itself: 11,000 reads a second.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(tiering(&mut c, "cold_reads_issued"), reads, "an idle node reads the device");

    set(&mut c, &["MEM-BUDGET", "12mb"]);
    until(&mut c, "tiering_long_kept", 0);
    assert!(c.call(&[b"GET", b"long"]) == served, "the record in the raised budget");
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}
