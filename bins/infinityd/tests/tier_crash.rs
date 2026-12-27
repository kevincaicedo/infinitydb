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
use tier_budget::{
    MIB, VALUE, compaction_rests, create, fill, info, taken, tier_files, unlinks_rest,
};

use std::path::Path;
use std::time::Duration;

/// Deletes the keys `k:<n>` of `gone`, and has them durable when it returns: the
/// cell has one log, so an `always` write behind the deletes is answered once
/// they are, and a kill takes none back.
fn delete(c: &mut Client, port: u16, gone: impl Iterator<Item = usize>) {
    let gone: Vec<Vec<u8>> = gone.map(|n| format!("k:{n}").into_bytes()).collect();
    for some in gone.chunks(64) {
        let delete: Vec<&[u8]> =
            std::iter::once(&b"DEL"[..]).chain(some.iter().map(Vec::as_slice)).collect();
        assert_eq!(c.call(&delete), format!(":{}\r\n", some.len()).into_bytes());
    }
    let mut behind = Client::connect(port);
    create(&mut behind, "behind", &["FSYNC", "always"]);
    behind.ok(&[b"SET", b"last", b"v"]);
}

/// The node on `dir` again, and a client in the namespace `t`.
fn boot_again(dir: &Path) -> (Server, Client) {
    let node = Server::boot(dir, &[]).expect("boots again");
    let mut c = Client::connect(node.port);
    c.ok(&[b"INF.NS", b"USE", b"t"]);
    (node, c)
}

/// Waits until the node, with nobody asking, counted every tier file.
fn files_counted(c: &mut Client) {
    let deadline = hang::Deadline::hang("the boot's files to be counted");
    loop {
        let files = info(c, "low_files");
        if files == 0 {
            return;
        }
        assert!(files < 1_000, "the files are counted, not their bytes: {files}");
        deadline.check(|| format!("{files} files, {} bytes", info(c, "low_bytes")));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A 64 MiB `DISK-BUDGET` filled once and landed, every second key deleted, and
/// the node killed before another checkpoint. The boot takes half of the records
/// out of each file. Under the budget's pressure compaction takes those files,
/// one at a time where its copy passes the budget, and the landings that the
/// pressure begins give them back, until a quarter of the budget went in anew:
/// nobody asks for a checkpoint. A boot that counts nothing dead, and never
/// reads what is, leaves the files for good, and the namespace refuses every
/// write beside them.
#[test]
fn a_crash_beside_half_dead_files_leaves_a_budget_that_takes_writes() {
    let dir = data_root("tier-crash");
    let value = vec![b'v'; VALUE];
    let node = Server::boot(&dir, &[]).expect("boots");
    let mut c = Client::connect(node.port);
    let stall = ["TAIL-STALL-TIMEOUT", &hang::STALL_MS.to_string()];
    let keys = ["FSYNC", "everysec", "MEM-BUDGET", "8mb", "DISK-BUDGET", "64mb"];
    create(&mut c, "t", &[&keys[..], &stall].concat());
    let keys = fill(&mut c, "k", &value);
    c.call(&[b"INF.CKPT", b"WAIT"]);
    delete(&mut c, node.port, (0..keys).step_by(2));
    node.end(End::Cut);
    let (node, mut c) = boot_again(&dir);
    let killed_with = tier_files(&dir);
    assert!(killed_with > 48 * MIB, "VACUOUS: the kill left {killed_with} bytes of tier files");
    // Half of the budget is free of live bytes: a quarter of it goes in, each
    // key tried again until it is taken.
    let given = hang::Deadline::hang("a quarter of the budget's writes");
    let mut refused = 0;
    for n in 0..16 * MIB as usize / VALUE {
        while !taken(&mut c, &format!("new:{n}"), &value) {
            refused += 1;
            std::thread::sleep(Duration::from_millis(20));
            given.check(|| {
                format!("NEVER GIVEN BACK: new:{n} refused beside {} bytes", tier_files(&dir))
            });
        }
    }
    assert!(refused > 0, "VACUOUS: the boot left room for every write");
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 96 MiB with no `DISK-BUDGET`, four of five keys deleted, and the node killed
/// before a checkpoint. No write follows. The markers said of no record how long
/// it was, so by the boot's own count every file is far below half dead; the node
/// reads each once, by itself, and then takes them all: past the next landing the
/// disk holds little more than what lives.
#[test]
fn an_idle_node_counts_the_files_a_crash_left_and_gives_their_bytes_back() {
    let dir = data_root("tier-crash-idle");
    let value = vec![b'v'; VALUE];
    let node = Server::boot(&dir, &[]).expect("boots");
    let mut c = Client::connect(node.port);
    let stall = ["TAIL-STALL-TIMEOUT", &hang::STALL_MS.to_string()];
    create(&mut c, "t", &[&["FSYNC", "everysec", "MEM-BUDGET", "8mb"][..], &stall].concat());
    let keys = 96 * MIB as usize / VALUE;
    assert!((0..keys).all(|n| taken(&mut c, &format!("k:{n}"), &value)), "no budget refuses one");
    c.call(&[b"INF.CKPT", b"WAIT"]);
    delete(&mut c, node.port, (0..keys).filter(|n| n % 5 > 0));
    node.end(End::Cut);
    let (node, mut c) = boot_again(&dir);
    let killed_with = tier_files(&dir);
    assert!(killed_with > 80 * MIB, "VACUOUS: the kill left {killed_with} bytes of tier files");
    files_counted(&mut c);
    assert_eq!(info(&mut c, "tiering_measure_passed"), 0);
    assert_eq!(info(&mut c, "tiering_measure_disagreed"), 0);
    let read = info(&mut c, "tiering_measured_bytes");
    assert!((1..=killed_with).contains(&read), "each file once: {read} of {killed_with} bytes");
    // 19 MiB live. A landing beside a compaction that is still at work gives a
    // part back, so a busy box takes a few.
    let mut landings = 0;
    while tier_files(&dir) > 24 * MIB {
        assert!(landings < 24, "NOT GIVEN BACK: {} bytes of tier files", tier_files(&dir));
        compaction_rests(&mut c);
        c.call(&[b"INF.CKPT", b"WAIT"]);
        unlinks_rest(&mut c);
        landings += 1;
    }
    for n in (0..keys).step_by(5).step_by(37) {
        let got = c.call(&[b"GET", format!("k:{n}").as_bytes()]);
        assert!(got.ends_with(b"v\r\n") && got.len() > VALUE, "k:{n} is lost");
    }
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What a landed checkpoint knew of each file the next life takes from it
/// (ADR-0058 A1.3): a node that was stopped with a third of its records dead
/// reads no byte of a tier file to count them.
#[test]
fn a_stopped_nodes_files_are_not_read_again() {
    let dir = data_root("tier-stop-counted");
    let value = vec![b'v'; VALUE];
    let node = Server::boot(&dir, &[]).expect("boots");
    let mut c = Client::connect(node.port);
    let stall = ["TAIL-STALL-TIMEOUT", &hang::STALL_MS.to_string()];
    create(&mut c, "t", &[&["FSYNC", "everysec", "MEM-BUDGET", "8mb"][..], &stall].concat());
    let keys = 32 * MIB as usize / VALUE;
    assert!((0..keys).all(|n| taken(&mut c, &format!("k:{n}"), &value)));
    delete(&mut c, node.port, (0..keys).step_by(3));
    assert!(info(&mut c, "dead_bytes") > 8 * MIB, "VACUOUS: no file is partly dead");
    c.call(&[b"INF.CKPT", b"WAIT"]);
    node.end(End::Stop);
    let (node, mut c) = boot_again(&dir);
    assert!(tier_files(&dir) > 20 * MIB, "VACUOUS: the node wrote no tier file");
    files_counted(&mut c);
    assert_eq!(info(&mut c, "tiering_measured_bytes"), 0, "READ AGAIN after a clean stop");
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}
