#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and stamps, not cell code"
)]
//! A tiered namespace whose node is killed with deletes in the log's tail, at
//! the wire: the tail's markers name the place of each record that is gone and
//! not its length, so what the boot counts dead of a tier file decides whether
//! the namespace ever gets the bytes back (ADR-0058 A1).
//!
//! What is on the disk is read off the data directory, never off the node.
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

use std::path::Path;
use std::time::Duration;

const MIB: u64 = 1 << 20;
const VALUE: usize = 16 << 10;

/// The number that `INFO` holds for `name`, in a line of its own or in the
/// one tiered namespace's.
fn info(c: &mut Client, name: &str) -> u64 {
    let info = String::from_utf8(c.call(&[b"INFO", b"everything"])).expect("utf8");
    let fields = info.lines().flat_map(|line| line.split(','));
    let field = fields.filter_map(|field| field.split_once(['=', ':'])).find(|(at, _)| *at == name);
    field.unwrap_or_else(|| panic!("no {name}: {info}")).1.trim().parse().expect("a count")
}

/// The bytes of the tier files under `dir`.
fn tier_files(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .expect("the data directory")
        .map(|entry| entry.expect("an entry").path())
        .map(|path| match path.extension().is_some_and(|kind| kind == "itier") {
            // One that an unlink took between the two looks has no bytes.
            true => std::fs::metadata(&path).map_or(0, |meta| meta.len()),
            false if path.is_dir() => tier_files(&path),
            false => 0,
        })
        .sum()
}

/// A durable namespace `name` of `keys`, `c`'s own from here.
fn create(c: &mut Client, name: &str, keys: &[&str]) {
    let create = [&["INF.NS", "CREATE", name, "MODE", "durable"][..], keys].concat();
    c.ok(&create.iter().map(|part| part.as_bytes()).collect::<Vec<_>>());
    c.ok(&[b"INF.NS", b"USE", name.as_bytes()]);
}

/// A write of the new key `key`: taken, or refused for the disk. One whose wait
/// for the flush ran out on a busy box is tried again.
fn taken(c: &mut Client, key: &str, value: &[u8]) -> bool {
    let stalled = hang::Deadline::hang("a write past the flush");
    loop {
        let reply = c.call(&[b"SET", key.as_bytes(), value]);
        let said = String::from_utf8_lossy(&reply);
        let full = said.starts_with("-DISKFULL");
        if full || said == "+OK\r\n" {
            return !full;
        }
        assert!(said.starts_with("-STALLED"), "NEITHER TAKEN NOR FULL: {key}: {said}");
        stalled.check(|| format!("{key}: {said}"));
    }
}

/// New keys `name:<n>` until one is refused for the disk; how many were taken.
fn fill(c: &mut Client, name: &str, value: &[u8]) -> usize {
    let limit = 64 * MIB as usize / VALUE + 1;
    let refused = (0..limit).find(|n| !taken(c, &format!("{name}:{n}"), value));
    refused.expect("VACUOUS: the budget refuses nothing")
}

/// Waits until compaction, asked by the disk's pressure, finds nothing left to
/// take: a turn that found none, with no chunk read since the look before.
fn compaction_rests(c: &mut Client) {
    let look =
        |c: &mut Client| (info(c, "tiering_compact_slices"), info(c, "compact_idle_pressure"));
    let deadline = hang::Deadline::hang("compaction to rest");
    let mut last = look(c);
    loop {
        std::thread::sleep(Duration::from_millis(20));
        let now = look(c);
        if now.0 == last.0 && now.1 > last.1 {
            return;
        }
        deadline.check(|| format!("slices and idle turns {last:?}, then {now:?}"));
        last = now;
    }
}

/// Waits until no retired file is left to unlink.
fn unlinks_rest(c: &mut Client) {
    let deadline = hang::Deadline::hang("the landed files' unlinks");
    while info(c, "tier_retire_jobs_out") + info(c, "tier_retire_pending") > 0 {
        deadline.check(|| "an unlink still out".to_owned());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A 64 MiB `DISK-BUDGET` filled once and landed, every second key deleted, and
/// the node killed before another checkpoint. The boot takes half of the records
/// out of each file. Under the budget's pressure compaction takes those files,
/// one landing gives them back, and a new key is let in. A boot that counts
/// nothing dead leaves them for good, and the namespace refuses every write
/// beside files that are half dead.
#[test]
fn a_crash_beside_half_dead_files_gives_their_bytes_back_at_a_landing() {
    let dir = data_root("tier-crash");
    let value = vec![b'v'; VALUE];
    let node = Server::boot(&dir, &[]).expect("boots");
    let mut c = Client::connect(node.port);
    create(&mut c, "t", &["FSYNC", "everysec", "MEM-BUDGET", "8mb", "DISK-BUDGET", "64mb"]);
    let keys = fill(&mut c, "k", &value);
    c.call(&[b"INF.CKPT", b"WAIT"]);
    let gone: Vec<Vec<u8>> = (0..keys).step_by(2).map(|n| format!("k:{n}").into_bytes()).collect();
    for some in gone.chunks(64) {
        let delete: Vec<&[u8]> =
            std::iter::once(&b"DEL"[..]).chain(some.iter().map(Vec::as_slice)).collect();
        assert_eq!(c.call(&delete), format!(":{}\r\n", some.len()).into_bytes());
    }
    // The cell has one log, so an `always` write behind the deletes is answered
    // once they are durable: the kill takes none back.
    let mut behind = Client::connect(node.port);
    create(&mut behind, "behind", &["FSYNC", "always"]);
    behind.ok(&[b"SET", b"last", b"v"]);
    node.end(End::Cut);
    let node = Server::boot(&dir, &[]).expect("boots after the kill");
    let mut c = Client::connect(node.port);
    c.ok(&[b"INF.NS", b"USE", b"t"]);
    let killed_with = tier_files(&dir);
    assert!(killed_with > 48 * MIB, "VACUOUS: the kill left {killed_with} bytes of tier files");
    // A refusal is what presses a table that the boot left under 7/8.
    fill(&mut c, "after", &value);
    compaction_rests(&mut c);
    c.call(&[b"INF.CKPT", b"WAIT"]);
    unlinks_rest(&mut c);
    let left = tier_files(&dir);
    assert!(left <= 32 * MIB, "NEVER GIVEN BACK: {left} bytes of tier files after a landing");
    assert!(taken(&mut c, "new", &value), "refused with {left} bytes of tier files");
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}
