#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and stamps, not cell code"
)]
//! A tiered namespace at its `DISK-BUDGET`, at the wire: what its files hold on
//! the disk while compaction works for the writes it refuses (ADR-0063 D3), and
//! the checkpoints that disk pressure begins, whose landing lets them in again
//! (ADR-0236 A2). Nobody asks for a checkpoint and the log's growth begins none,
//! so each landing is of that cause.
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
use tier_budget::{MIB, VALUE, behind, create, info, stands, taken, tier_file_lens, tier_files};

use std::path::PathBuf;
use std::time::Duration;

use inf_log::RecoveredUnit;
use inf_log::fs::StdSegmentFs;

/// A node with one namespace `t` of `mem` MiB of memory and `disk` of tier.
struct Budget {
    node: Server,
    c: Client,
    dir: PathBuf,
    bytes: u64,
    value: Vec<u8>,
    /// Writes that were answered `-DISKFULL`.
    refusals: u64,
}

impl Budget {
    fn of(tag: &str, mem: u64, disk: u64) -> Budget {
        Budget::with(tag, mem, disk, &[])
    }

    fn with(tag: &str, mem: u64, disk: u64, more: &[&str]) -> Budget {
        let dir = data_root(tag);
        let node = Server::boot(&dir, &["--ckpt-interval-bytes", "0"]).expect("boots");
        let mut c = Client::connect(node.port);
        let (mem, bytes) = (format!("{mem}mb"), disk * MIB);
        let budget = bytes.to_string();
        let keys = ["FSYNC", "everysec", "MEM-BUDGET", &mem, "DISK-BUDGET", &budget];
        let stall = ["TAIL-STALL-TIMEOUT", &hang::STALL_MS.to_string()];
        create(&mut c, "t", &[&keys[..], &stall, more].concat());
        Budget { node, c, dir, bytes, value: vec![b'v'; VALUE], refusals: 0 }
    }

    fn taken(&mut self, key: usize) -> bool {
        let taken = taken(&mut self.c, &format!("k:{key}"), &self.value);
        self.refusals += u64::from(!taken);
        taken
    }

    /// `keys` new keys, each taken.
    fn hold(&mut self, keys: usize) {
        for key in 0..keys {
            assert!(self.taken(key), "VACUOUS: refused while filling");
        }
    }

    /// New keys until one stands refused, with every sealed byte in a file; that
    /// one.
    fn fill(&mut self) -> usize {
        let settles = hang::Deadline::hang("a refusal that stands");
        let (mut key, mut looks) = (0, 0);
        while looks < 3 {
            if self.taken(key) {
                (key, looks) = (key + 1, 0);
                assert!(key <= self.bytes as usize / VALUE, "VACUOUS: the budget refuses nothing");
            } else {
                // Nothing is dead yet, so that the files hold what was sealed.
                let sealed = self.info("ro_boundary");
                looks += u32::from(self.info("disk_used_bytes") >= sealed);
                settles.check(|| format!("k:{key}, {sealed} bytes sealed"));
            }
        }
        key
    }

    fn info(&mut self, name: &str) -> u64 {
        info(&mut self.c, name)
    }

    /// Deletes `keys`, each held.
    fn delete(&mut self, keys: std::ops::Range<usize>) {
        let held = keys.len();
        let keys: Vec<String> = keys.map(|key| format!("k:{key}")).collect();
        let mut del: Vec<&[u8]> = vec![b"DEL"];
        del.extend(keys.iter().map(|key| key.as_bytes()));
        assert_eq!(self.c.call(&del), format!(":{held}\r\n").as_bytes());
    }

    /// Each of `keys` is let in with nobody's help.
    fn let_in(&mut self, keys: std::ops::Range<usize>) {
        for key in keys {
            let stands = hang::Deadline::hang("a deleted key's bytes");
            while !self.taken(key) {
                stands.check(|| format!("FULL FOR GOOD: k:{key}"));
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// Kills the node; whether no checkpoint had landed in its life.
    fn cut(self) -> (PathBuf, bool) {
        self.node.end(End::Cut);
        let unit = RecoveredUnit::read(&StdSegmentFs, &self.dir.join("shard-0"));
        (self.dir, unit.expect("the shard's root").is_none())
    }

    /// Ends the node by a graceful stop, which exits 0, whatever stands refused.
    fn stop(self) {
        self.node.end(End::Stop);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Reads the namespace's usage twice, by `INFO` and by the files' own lengths,
/// and holds both to the bound (ADR-0266 D3): the budget with the larger of the
/// rewrite room and one file's live bytes, and one part in a hundred of frames and
/// headers.
fn within_the_bound(t: &mut Budget, longest: &mut u64) {
    let lens = tier_file_lens(&t.dir);
    *longest = lens.iter().copied().fold(*longest, u64::max);
    let used = t.info("disk_used_bytes").max(lens.iter().sum());
    let bound = (t.bytes + t.info("disk_rewrite_room").max(*longest)) * 101 / 100;
    assert!(used <= bound, "OVER THE BUDGET: {used} on disk of {}, at most {bound}", t.bytes);
}

/// 48 MiB of live values on 64, their keys written over in a fixed order, each
/// refused write tried again until it is let in, till a file's worth went in. At
/// no look does the disk hold more than the bound: compaction copies one file
/// past the budget at most, and the next once that one's bytes are back. Copies
/// that ask the budget nothing take file after file meanwhile, and fill the
/// drive for every other namespace.
#[test]
fn compaction_keeps_a_namespace_that_refuses_writes_within_its_budget() {
    let mut t = Budget::of("disk-budget", 8, 64);
    let keys = 48 * MIB as usize / VALUE;
    t.hold(keys);
    let over = |write: usize| write * 997 % keys;
    let first = (0..2 * keys).find(|write| !t.taken(over(*write)));
    let mut write = first.expect("VACUOUS: the budget refuses nothing");
    let mut longest = 0;
    within_the_bound(&mut t, &mut longest);
    let enough = write + longest as usize / VALUE;
    let given = hang::Deadline::hang("a file's worth of writes");
    while write < enough {
        write += usize::from(t.taken(over(write)));
        within_the_bound(&mut t, &mut longest);
        given.check(|| format!("{} writes to go", enough - write));
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(t.info("tiering_compaction_bytes") > 0, "VACUOUS: nothing was copied");
    t.stop();
}

/// Each refused write is let in with nobody's help, whether the dead bytes lie
/// in sealed files or all in the open one, which only a landing seals: three
/// landings in a row, each refused key tried again until it is in. A node that
/// asks for no landing refuses for good beside them. Between two of them it
/// serves the pause, which `INFO` counts down: the cell told its pace that the
/// one before is over (ADR-0236 A2.2).
#[test]
fn a_refused_write_is_let_in_by_itself_wherever_the_dead_bytes_lie() {
    for (mem, disk) in [(8, 64), (32, 16)] {
        let mut t = Budget::of("disk-budget-by-itself", mem, disk);
        let keys = (disk * 3 / 4 * MIB) as usize / VALUE;
        t.hold(keys);
        let mut waited = 0;
        let mut write = 0;
        let mut paused = false;
        while t.info("ckpt_pressure_attempts") < 3 || !paused && write < 8 * keys {
            assert!(write < 64 * keys, "VACUOUS: the budget refuses nothing");
            let key = write * 997 % keys;
            if !t.taken(key) {
                if waited == 0 {
                    let sealed = tier_file_lens(&t.dir).len() > 1;
                    assert_eq!(sealed, mem < disk, "VACUOUS: where the dead bytes lie");
                }
                waited += 1;
                let stands = hang::Deadline::hang("a refused write");
                while !t.taken(key) {
                    // nextest-clock: that a pause stands is read, and never how long
                    paused |= t.info("ckpt_pressure_wait_ms") > 0;
                    let attempts = t.info("ckpt_pressure_attempts");
                    stands.check(|| format!("FULL FOR GOOD: k:{key}, {attempts} attempts"));
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            write += 1;
        }
        assert!(waited > 0, "VACUOUS: no write was refused");
        assert!(paused, "UNPACED: {write} writes, and no pause before a checkpoint");
        // A landing answers the request it was begun for: the next need is one more.
        let attempts = t.info("ckpt_pressure_attempts");
        let requests = t.info("ckpt_pressure_requests");
        assert!(requests >= attempts, "NOT ANSWERED: {requests} requests, {attempts} attempts");
        t.stop();
    }
}

/// A client that deletes most of its keys, is refused a value longer than what is
/// left below the disk's own line and sends nothing after it, finds the budget
/// free: the landing that seals the open file and the one that gives it back, two
/// seconds apart, are the node's own. The client watches the data directory.
#[test]
fn a_silent_clients_dead_bytes_are_given_back() {
    let mut t = Budget::of("disk-budget-silent", 32, 16);
    let refused = t.fill();
    let stood = tier_files(&t.dir);
    assert!(stood > 4 * MIB, "VACUOUS: {stood} bytes on the disk");
    // One in eight stays, so that the sealed file is copied before it goes.
    let dead: Vec<String> =
        (0..refused).filter(|key| key % 8 > 0).map(|key| format!("k:{key}")).collect();
    let mut del: Vec<&[u8]> = vec![b"DEL"];
    del.extend(dead.iter().map(|key| key.as_bytes()));
    t.c.send(&del);
    // What died in the region stands against no new byte below 99 % of the budget
    // (ADR-0266 D2), which a value of a sixteenth of it passes.
    t.value = vec![b'v'; MIB as usize];
    let key = format!("k:{refused}");
    t.c.send(&[b"SET", key.as_bytes(), &t.value]);
    assert_eq!(t.c.take(), format!(":{}\r\n", dead.len()).as_bytes());
    assert!(t.c.take().starts_with(b"-DISKFULL"), "VACUOUS: let in beside the open file");

    let silent = hang::Deadline::hang("a silent client's bytes");
    while tier_files(&t.dir) > stood / 2 {
        silent.check(|| format!("NOBODY ASKED: {} of {stood} bytes", tier_files(&t.dir)));
        std::thread::sleep(Duration::from_millis(20));
    }
    // The directory shows an unlink before the cell counts it, and a write goes
    // by the count. It is asked once: a refusal would ask for the rest itself.
    while t.info("disk_used_bytes") > stood / 2 {
        silent.check(|| format!("NOT COUNTED: {} bytes on the disk", tier_files(&t.dir)));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(t.taken(refused), "TOO LATE: its first try after the silence is refused");
    assert!(t.info("ckpt_pressure_attempts") >= 2);
    t.stop();
}

/// A namespace that holds nothing dead refuses writes and begins no checkpoint
/// for them: a landing would image the cell and give nothing back. Counted in
/// turns that found nothing to compact. The control: one key deleted, and one
/// begins.
#[test]
fn a_namespace_all_live_begins_no_checkpoint_for_what_it_refuses() {
    const TURNS: u64 = 256;
    let mut t = Budget::of("disk-budget-live", 8, 64);
    let refused = t.fill();
    let idle = hang::Deadline::hang("idle turns under pressure");
    while t.info("compact_idle_pressure") < TURNS {
        assert!(!t.taken(refused), "VACUOUS: let in with nothing dead");
        idle.check(|| "too few turns".to_owned());
    }
    let begun = ["ckpt_pressure_requests", "ckpt_pressure_attempts", "ckpts_completed"];
    assert_eq!(begun.map(|name| t.info(name)), [0; 3], "FOR NOTHING: a checkpoint of live bytes");
    assert_eq!(t.info("tiering_diskfull_refusals"), t.refusals, "each refusal is counted");
    assert_eq!(t.c.call(&[b"DEL", b"k:0"]), b":1\r\n");
    let control = hang::Deadline::hang("the control's checkpoint");
    while t.info("ckpt_pressure_attempts") == 0 {
        control.check(|| "one dead record, and no attempt".to_owned());
        std::thread::sleep(Duration::from_millis(5));
    }
    t.stop();
}

/// A batch import fails at the budget and takes its own keys back, all of them in
/// the mutable region: the next write is let in, and the batch again, by the node
/// itself. With a budget below the region no file exists as the table is full; with
/// one above it no file holds a dead byte (ADR-0266 D2, D6).
#[test]
fn what_a_client_deletes_from_the_region_is_let_in_again_with_no_command() {
    for (mem, disk) in [(32, 4), (8, 16)] {
        let mut t = Budget::of("disk-budget-region", mem, disk);
        let refused = t.fill();
        let region = t.info("tail") - t.info("ro_boundary");
        let below = t.bytes < mem * MIB / 4;
        assert_eq!(tier_files(&t.dir) == 0, below, "VACUOUS: whether the region was flushed");
        let newest = (region as usize / (VALUE + 64)).min(refused) - 1;
        assert!(newest > 64, "VACUOUS: {newest} keys in the region");
        t.delete(refused - newest..refused);
        let before = t.refusals;
        // Less one file's header, footer and last frame, and the seal's stride.
        t.let_in(refused - newest..refused - 8);
        let (tries, dead) = (t.refusals - before, t.info("disk_region_dead"));
        println!("{mem}/{disk} MiB: {newest} deleted, let in with {tries} refusals, {dead} dead");
        t.stop();
    }
}

/// At a table that is full and all live a key that left the memory is written over
/// at its length, by a shadow write or behind its read, and a new key is not: the
/// rewrites have a room that nothing else takes (ADR-0266 D1, D2).
#[test]
fn a_cold_key_is_written_over_where_a_new_key_is_refused() {
    for shadow in ["yes", "no"] {
        let mut t = Budget::of("disk-budget-rewrite", 8, 64);
        t.c.ok(&[b"CONFIG", b"SET", b"tiered-shadow-overwrite", shadow.as_bytes()]);
        let refused = t.fill();
        assert_eq!(t.info("disk_adds_limit"), t.bytes - t.bytes / 20, "where new bytes stop");
        // The room is an eighth of the budget or the region, less a sixteenth.
        let hot = t.info("disk_rewrite_room") as usize * 15 / 16 / (VALUE + 64);
        assert!(hot > 64, "VACUOUS: a room of {hot} records");
        let taken = (0..hot).filter(|key| t.taken(*key)).count();
        println!("shadow {shadow}: {taken} of {hot} cold keys written over");
        assert_eq!(taken, hot, "REFUSED beside the rewrites' room, shadow {shadow}");
        assert!(!t.taken(refused), "a new key takes the rewrites' room");
        t.stop();
    }
}

/// A value out of line is written over beside a full budget as an inline one is, by
/// the bytes of the extent that it displaces, and a new key's is refused (ADR-0266
/// D1).
#[test]
fn a_value_out_of_line_is_written_over_where_a_new_key_is_refused() {
    let more = ["BLOB-THRESHOLD", "262144"];
    let mut t = Budget::with("disk-budget-extent", 8, 64, &more);
    let value = vec![b'x'; 512 << 10];
    assert!(taken(&mut t.c, "blob", &value), "an empty table");
    assert_eq!(t.info("blob_extents_live"), 1, "VACUOUS: the value lies in the log");
    t.fill();
    assert!(!taken(&mut t.c, "another", &value), "a new key takes the rewrites' room");
    assert!(taken(&mut t.c, "blob", &value), "REFUSED: an extent in the place of one as long");
    t.stop();
}

/// A node killed once the region was cut out to its file, and before a checkpoint
/// lands, boots with the deletes in its log alone: none of the deleted keys is
/// back, each held one is there, and the batch is let in again. The kill waits
/// until the last delete stands in the log. A life whose
/// checkpoint landed ahead of the kill is no such state, and is lived again.
#[test]
fn a_node_killed_between_the_regions_cut_and_its_landing_gives_the_bytes_back() {
    const KEPT: usize = 40;
    let lives = hang::Deadline::hang("a kill ahead of the landing");
    let (dir, refused, bytes) = loop {
        let mut t = Budget::of("disk-budget-region-cut", 32, 4);
        let mut behind = behind(t.node.port);
        let refused = t.fill();
        t.delete(KEPT..refused);
        // New keys till one is refused again, which has the region cut.
        let more = (refused..).find(|key| !t.taken(*key)).expect("the budget is 4 MiB");
        t.delete(refused..more);
        stands(&mut behind);
        let cut = hang::Deadline::hang("the region's cut");
        while tier_files(&t.dir) == 0 {
            t.taken(more);
            cut.check(|| "FULL FOR GOOD: the region stays in memory".to_owned());
        }
        let (bytes, (dir, ahead)) = (t.bytes, t.cut());
        if ahead {
            break (dir, more, bytes);
        }
        lives.check(|| "each checkpoint landed ahead of the kill".to_owned());
        let _ = std::fs::remove_dir_all(&dir);
    };
    let node = Server::boot(&dir, &["--ckpt-interval-bytes", "0"]).expect("boots");
    let mut c = Client::connect(node.port);
    c.ok(&[b"INF.NS", b"USE", b"t"]);
    let mut t = Budget { node, c, dir, bytes, value: vec![b'v'; VALUE], refusals: 0 };
    let held = [format!("${VALUE}\r\n").into_bytes(), t.value.clone(), b"\r\n".to_vec()].concat();
    for key in 0..refused {
        let reply = t.c.call(&[b"GET", format!("k:{key}").as_bytes()]);
        match key < KEPT {
            true => assert!(reply == held, "LOST: k:{key}"),
            false => assert_eq!(reply, b"$-1\r\n", "BACK: k:{key}"),
        }
    }
    let full = bytes as usize / (VALUE + 64) * 9 / 10;
    t.let_in(KEPT..full);
    t.stop();
}
