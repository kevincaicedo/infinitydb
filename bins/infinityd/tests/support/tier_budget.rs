//! One tiered namespace at its `DISK-BUDGET`, as a client and its data directory
//! show it: what the node tests of the budget share. Included by `#[path]`
//! beside `hang.rs` and `resp_client.rs`; never copied.
#![allow(dead_code, reason = "a target that includes the helper uses a part of it")]
#![allow(clippy::disallowed_types, reason = "test-only: the data directory's files")]
#![allow(clippy::disallowed_methods, reason = "test-only: a wait's pause between two looks")]

use crate::hang;
use crate::resp_client::Client;

use std::path::Path;
use std::time::Duration;

pub const MIB: u64 = 1 << 20;
pub const VALUE: usize = 16 << 10;

/// The number that `INFO` holds for `name`, in a line of its own or in the
/// one tiered namespace's.
pub fn info(c: &mut Client, name: &str) -> u64 {
    let info = String::from_utf8(c.call(&[b"INFO", b"everything"])).expect("utf8");
    let fields = info.lines().flat_map(|line| line.split(','));
    let field = fields.filter_map(|field| field.split_once(['=', ':'])).find(|(at, _)| *at == name);
    field.unwrap_or_else(|| panic!("no {name}: {info}")).1.trim().parse().expect("a count")
}

/// The tier files under `dir`, each by its length.
pub fn tier_file_lens(dir: &Path) -> Vec<u64> {
    let entries = std::fs::read_dir(dir).expect("the data directory");
    let paths = entries.map(|entry| entry.expect("an entry").path());
    paths
        .flat_map(|path| match path.extension().is_some_and(|kind| kind == "itier") {
            // One that an unlink took between the two looks has no bytes.
            true => std::fs::metadata(&path).map_or(vec![], |meta| vec![meta.len()]),
            false if path.is_dir() => tier_file_lens(&path),
            false => vec![],
        })
        .collect()
}

/// The bytes of the tier files under `dir`.
pub fn tier_files(dir: &Path) -> u64 {
    tier_file_lens(dir).iter().sum()
}

/// A durable namespace `name` of `keys`, `c`'s own from here.
pub fn create(c: &mut Client, name: &str, keys: &[&str]) {
    let create = [&["INF.NS", "CREATE", name, "MODE", "durable"][..], keys].concat();
    c.ok(&create.iter().map(|part| part.as_bytes()).collect::<Vec<_>>());
    c.ok(&[b"INF.NS", b"USE", name.as_bytes()]);
}

/// A client whose writes no kill takes back: a namespace of its own, `behind`,
/// under `FSYNC always`.
pub fn behind(port: u16) -> Client {
    let mut behind = Client::connect(port);
    create(&mut behind, "behind", &["FSYNC", "always"]);
    behind
}

/// Returns once every write that the node's one cell answered before stands in its
/// log. An `everysec` write is answered on apply, so a kill right after it may take
/// it, and all that waits with it behind a slow log write. A cell has one log, in
/// the order of its writes, and an `always` answer waits for the sync that covers
/// its own.
pub fn stands(behind: &mut Client) {
    behind.ok(&[b"SET", b"last", b"v"]);
}

/// A write of the new key `key`: taken, or refused for the disk. One whose wait
/// for the flush ran out on a busy box is tried again.
pub fn taken(c: &mut Client, key: &str, value: &[u8]) -> bool {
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
pub fn fill(c: &mut Client, name: &str, value: &[u8]) -> usize {
    let limit = 64 * MIB as usize / VALUE + 1;
    let refused = (0..limit).find(|n| !taken(c, &format!("{name}:{n}"), value));
    refused.expect("VACUOUS: the budget refuses nothing")
}

/// Waits until compaction, asked by the disk's pressure, has nothing it may take:
/// no chunk read between two looks, and emptied files that wait for a landing or
/// a turn that found nothing dead. A checkpoint's walk holds it off, so a client
/// that asks for one after another would leave it no turn.
pub fn compaction_rests(c: &mut Client) {
    let look = |c: &mut Client| {
        let at = ["tiering_compact_slices", "disk_waiting_bytes", "compact_idle_pressure"];
        at.map(|name| info(c, name))
    };
    let deadline = hang::Deadline::hang("compaction to rest");
    let mut last = look(c);
    loop {
        std::thread::sleep(Duration::from_millis(20));
        let now = look(c);
        if now[0] == last[0] && (now[1] > 0 || now[2] > last[2]) {
            return;
        }
        deadline.check(|| format!("slices, waiting and idle turns {last:?}, then {now:?}"));
        last = now;
    }
}

/// Waits until no retired file is left to unlink.
pub fn unlinks_rest(c: &mut Client) {
    let deadline = hang::Deadline::hang("the landed files' unlinks");
    while info(c, "tier_retire_jobs_out") + info(c, "tier_retire_pending") > 0 {
        deadline.check(|| "an unlink still out".to_owned());
        std::thread::sleep(Duration::from_millis(20));
    }
}
