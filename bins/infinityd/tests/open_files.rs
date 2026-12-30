//! A node takes the hard open-file limit at its start, and refuses a start
//! that even the hard one cannot carry.
//!
//! A shell and systemd give a soft limit of 1,024, and a tiered namespace holds
//! a directory open on each cell, three of them while a node starts. Under the
//! soft limit alone a node that ran would be refused its next start by its own
//! catalog. Each verdict reads the node's own words, its descriptor table or
//! its exit; the limit is the shell's, set before it runs the node.
#![cfg(target_os = "linux")]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // harness process, not cell code

// nextest-stall-default: no value is written, so no write waits for a tail.

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;
#[path = "support/resp_client.rs"]
mod resp_client;
#[path = "support/server.rs"]
mod server;

use std::path::Path;

use inf_foundation::CellCount;
use node::Ulimit;
use resp_client::Client;
use server::{End, Server, data_root};

const CELLS: &[&str] = &["--cells", "4"];
/// The bound of tiered namespaces a node: 256 directories held on four cells.
const NAMESPACES: usize = 64;
/// Under what the directories alone take.
const SOFT: u32 = 256;

/// What the node says it may hold at once at its start.
fn need() -> u32 {
    let cells = CellCount::new(4).expect("a legal count");
    u32::try_from(inf_server::boot_descriptors(cells, NAMESPACES)).expect("a small count")
}

/// A directory whose catalog holds the namespaces, its node stopped.
fn made(tag: &str) -> std::path::PathBuf {
    let dir = data_root(tag);
    let node = Server::boot(&dir, CELLS).expect("the first life");
    let mut client = Client::connect(node.port);
    for nth in 0..NAMESPACES {
        let name = format!("t{nth}");
        client.ok(&[
            b"INF.NS",
            b"CREATE",
            name.as_bytes(),
            b"MODE",
            b"durable",
            b"FSYNC",
            b"everysec",
            b"MEM-BUDGET",
            b"3mb",
            b"MAINTAIN-SLICE",
            b"1mb",
        ]);
    }
    node.end(End::Stop);
    dir
}

fn boot(dir: &Path, limit: Ulimit) -> Result<Server, String> {
    Server::boot_under(dir, CELLS, Some(limit))
}

#[test]
fn a_node_takes_the_hard_limit_and_starts_over_more_files_than_the_soft_one() {
    let dir = made("open-files-soft");
    let node = boot(&dir, Ulimit::SoftOpenFiles(SOFT)).expect("a start under a soft limit of 256");
    let held = node.open_descriptors();
    assert!(held > SOFT as usize, "vacuous: {held} descriptors fit the soft limit");
    let told = node.text();
    let line = told.lines().find(|line| line.contains("open files: limit")).expect("the boot line");
    assert!(line.contains(&format!("started with {SOFT}")), "the limit found, untold: {line}");
    assert!(
        line.contains(&format!("holds {}, and each client", need())),
        "the need, untold: {line}"
    );
    assert!(held as u64 <= u64::from(need()), "{held} descriptors held, {} counted", need());
    node.end(End::Stop);
}

#[test]
fn a_start_that_the_hard_limit_cannot_carry_is_refused_with_its_need() {
    let dir = made("open-files-hard");
    let need = need();
    let Err(told) = boot(&dir, Ulimit::OpenFiles(need - 1)) else {
        panic!("a start one file short of its need went on");
    };
    assert!(told.contains("boot refused") && told.contains("ulimit -Hn"), "no refusal: {told}");
    assert!(told.contains(&format!("hold {need} files")), "the need, untold: {told}");
    assert!(!told.contains("listening on"), "refused after a cell listened: {told}");
    // The need is one: a start that may hold it and no more goes through, and
    // the refusal changed nothing.
    let node = boot(&dir, Ulimit::OpenFiles(need)).expect("a start at its need");
    node.end(End::Stop);
}
