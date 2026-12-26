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
#[path = "support/tier_budget.rs"]
mod tier_budget;

use resp_client::Client;
use server::{End, Server, data_root};
use tier_budget::{MIB, VALUE, compaction_rests, create, fill, taken, tier_files, unlinks_rest};

/// A 64 MiB `DISK-BUDGET` filled once and landed, every second key deleted, and
/// the node killed before another checkpoint. The boot takes half of the records
/// out of each file. Under the budget's pressure compaction takes those files,
/// one at a time where its copy passes the budget, and landings give them back
/// until a quarter of the budget went in anew. A boot that counts nothing dead
/// leaves them for good, and the namespace refuses every write beside files that
/// are half dead.
#[test]
fn a_crash_beside_half_dead_files_gives_their_bytes_back_at_landings() {
    let dir = data_root("tier-crash");
    let value = vec![b'v'; VALUE];
    let node = Server::boot(&dir, &[]).expect("boots");
    let mut c = Client::connect(node.port);
    let stall = ["TAIL-STALL-TIMEOUT", &hang::STALL_MS.to_string()];
    let keys = ["FSYNC", "everysec", "MEM-BUDGET", "8mb", "DISK-BUDGET", "64mb"];
    create(&mut c, "t", &[&keys[..], &stall].concat());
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
    // Half of the budget is free of live bytes: a quarter of it goes in, each
    // key tried again until it is taken.
    let given = hang::Deadline::hang("a quarter of the budget's writes");
    let mut landings = 0;
    for n in 0..16 * MIB as usize / VALUE {
        while !taken(&mut c, &format!("new:{n}"), &value) {
            let left = tier_files(&dir);
            // A handful of files, and each landing gives one back.
            assert!(landings < 24, "NEVER GIVEN BACK: {left} bytes of tier files refuse new:{n}");
            compaction_rests(&mut c);
            c.call(&[b"INF.CKPT", b"WAIT"]);
            unlinks_rest(&mut c);
            landings += 1;
            given.check(|| format!("new:{n} refused beside {left} bytes of tier files"));
        }
    }
    assert!(landings > 0, "VACUOUS: the boot left room for every write");
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}
