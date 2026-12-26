#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and stamps, not cell code"
)]
//! A tiered namespace at its `DISK-BUDGET`, at the wire: what its files hold on
//! the disk while compaction works for the writes it refuses (ADR-0063 D3). The
//! node takes no checkpoint for the log's growth, so a landing is one that the
//! test asked for.
//!
//! What is on the disk is read off the data directory, beside `INFO`'s own
//! reading of it.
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
    MIB, VALUE, compaction_rests, create, info, taken, tier_file_lens, unlinks_rest,
};

use std::path::Path;
use std::time::Duration;

const BUDGET: u64 = 64 * MIB;
/// Three quarters of it live.
const KEYS: usize = 48 * MIB as usize / VALUE;

/// Reads the namespace's usage twice, by `INFO` and by the files' own lengths,
/// and holds both to the bound: the budget, or the limit where writes stop with
/// one file's live bytes, and one part in a hundred of frames and headers.
/// Returns the larger.
fn within_the_bound(c: &mut Client, dir: &Path, longest: &mut u64) -> u64 {
    let lens = tier_file_lens(dir);
    *longest = lens.iter().copied().fold(*longest, u64::max);
    let used = info(c, "disk_used_bytes").max(lens.iter().sum());
    let bound = BUDGET.max(BUDGET - BUDGET / 20 + *longest) * 101 / 100;
    assert!(used <= bound, "OVER THE BUDGET: {used} on disk of {BUDGET}, at most {bound}");
    used
}

/// 48 MiB of live values on 64, their keys written over in a fixed order. No
/// checkpoint is asked for until compaction rests beside the files it emptied:
/// it copied one file past the budget at most. Then one is asked for at each
/// refusal, and a quarter of a file's worth of writes goes in, the disk within the same
/// bound. Copies that ask the budget nothing take file after file meanwhile, and
/// fill the drive for every other namespace.
#[test]
fn compaction_keeps_a_namespace_that_refuses_writes_within_its_budget() {
    let dir = data_root("disk-budget");
    let node = Server::boot(&dir, &["--ckpt-interval-bytes", "0"]).expect("boots");
    let mut c = Client::connect(node.port);
    let stall = ["TAIL-STALL-TIMEOUT", &hang::STALL_MS.to_string()];
    let keys = ["FSYNC", "everysec", "MEM-BUDGET", "8mb", "DISK-BUDGET", "64mb"];
    create(&mut c, "t", &[&keys[..], &stall].concat());
    let value = vec![b'v'; VALUE];
    for key in 0..KEYS {
        assert!(taken(&mut c, &format!("k:{key}"), &value), "VACUOUS: refused while filling");
    }
    let mut longest = 0;
    let over = |write: usize| format!("k:{}", write * 997 % KEYS);
    let first = (0..2 * KEYS).find(|write| !taken(&mut c, &over(*write), &value));
    let mut write = first.expect("VACUOUS: the budget refuses nothing");

    // Refused, a write asks for its bytes; let in, it is one more to refuse.
    let copied = hang::Deadline::hang("emptied files that wait");
    while info(&mut c, "disk_waiting_bytes") == 0 {
        within_the_bound(&mut c, &dir, &mut longest);
        write += usize::from(taken(&mut c, &over(write), &value));
        copied.check(|| "no file was emptied".to_owned());
        std::thread::sleep(Duration::from_millis(5));
    }
    compaction_rests(&mut c);
    within_the_bound(&mut c, &dir, &mut longest);
    assert!(info(&mut c, "tiering_compaction_bytes") > 0, "VACUOUS: nothing was copied");
    assert_eq!(info(&mut c, "ckpts_completed"), 0, "VACUOUS: a checkpoint landed unasked");

    let enough = write + longest as usize / VALUE / 4;
    let given = hang::Deadline::hang("a quarter of a file in writes");
    while write < enough {
        if taken(&mut c, &over(write), &value) {
            write += 1;
            continue;
        }
        compaction_rests(&mut c);
        let used = within_the_bound(&mut c, &dir, &mut longest);
        c.call(&[b"INF.CKPT", b"WAIT"]);
        unlinks_rest(&mut c);
        given.check(|| format!("{used} on disk of {BUDGET}, {} writes to go", enough - write));
    }
    within_the_bound(&mut c, &dir, &mut longest);
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}
