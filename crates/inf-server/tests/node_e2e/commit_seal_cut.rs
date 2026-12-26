//! `ckpt_commit_seal_cut` at the node (ADR-0247 D7): the kill between a
//! commit's last seal and its unit stops the process at the swap's gate, and
//! the boot removes the sealed file no unit names and replays its records.
//! The fail-stop is a child process's (`ns_fail_stop`), so its exit code is
//! the process's own.

// nextest-stall-default: 800 inline SETs put 2.3 MiB in a tiered window of
// 3 MiB, so no write of this file parks.

use std::os::unix::fs::MetadataExt;

use inf_foundation::fault::FaultSpec;
use inf_log::RecoveredUnit;
use inf_log::fault::CKPT_COMMIT_SEAL_CUT;
use inf_log::manifest::MANIFEST_FILE;
use inf_log::tier::{SealReason, probe_tier_file};
use inf_server::StdSegmentFs;

use super::ns_fail_stop::{CHILD_DIR, run_child};
use super::*;

const NS: &[u8] = b"cut";
/// 2.3 MiB of inline values: past two 1 MiB pages, the first of which a flush
/// confirms once the second is written, and below the 3 MiB window, so one
/// tier file is made and no gap seals it.
const KEYS: usize = 800;
const VALUE_BYTES: usize = 3_000;
/// The `SET`s the child sends at once: 48 KiB, far below the window.
const BURST: usize = 16;

fn key(at: usize) -> Vec<u8> {
    format!("k:{at:03}").into_bytes()
}

fn value(at: usize) -> Vec<u8> {
    vec![b'a' + (at % 26) as u8; VALUE_BYTES]
}

/// The unit the node's one shard names; `None` where it names none.
fn unit(dir: &std::path::Path) -> Option<RecoveredUnit> {
    RecoveredUnit::read(&StdSegmentFs, &dir.join("shard-0")).expect("a MANIFEST")
}

/// The tier files the shard's one tiered namespace holds.
fn tier_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let shard = std::fs::read_dir(dir.join("shard-0")).expect("the shard");
    let colds = shard.map(|entry| entry.expect("an entry").path().join("cold"));
    let mut files: Vec<_> = colds
        .filter_map(|cold| std::fs::read_dir(cold).ok())
        .flatten()
        .map(|entry| entry.expect("an entry").path())
        .collect();
    files.sort();
    files
}

/// The child: a one-cell node with the point armed fills `cut` until a tier
/// file holds confirmed bytes, and asks a commit, which stops the process.
#[test]
#[ignore = "child body of a_kill_behind_a_commits_seals_stops_the_node_and_loses_nothing"]
fn a_commit_seal_cut_child() {
    let dir = std::path::PathBuf::from(std::env::var(CHILD_DIR).expect("run by its parent test"));
    let faults = vec![(CKPT_COMMIT_SEAL_CUT, FaultSpec::Nth(1))];
    let node = Node::start_durable_with_faults(1, &dir, faults);
    let mut c = node.connect();
    let options: [&[u8]; 6] =
        [b"FSYNC", b"always", b"MEM-BUDGET", b"3mb", b"MUTABLE-FRACTION", b"1"];
    c.write_all(&tiered_ns_create(NS, &options)).expect("write");
    read_exactly(&mut c, b"+OK\r\n");
    c.write_all(&cmd(&[b"INF.NS", b"USE", NS])).expect("write");
    read_exactly(&mut c, b"+OK\r\n");
    // One barrier a burst, not one a write: 800 barriers one by one outlast the
    // parent's hang bound on a device that takes 300 ms for each.
    for burst in (0..KEYS).step_by(BURST) {
        let keys = burst..KEYS.min(burst + BURST);
        let sets = keys.clone().flat_map(|at| cmd(&[b"SET", &key(at), &value(at)]));
        c.write_all(&sets.collect::<Vec<u8>>()).expect("write");
        read_exactly(&mut c, &b"+OK\r\n".repeat(keys.len()));
    }
    let deadline = hang::Deadline::hang("the fill's first flush");
    while scrape_u64(&mut c, b"tiering", "tiering_flush_confirmed_bytes:") == 0 {
        deadline.check(|| "no flushed byte confirmed".to_owned());
    }
    c.write_all(&cmd(&[b"INF.CKPT", b"WAIT"])).expect("write");
    let reply = read_line(&mut c);
    panic!("the commit was answered {:?}: no fail-stop", String::from_utf8_lossy(&reply));
}

/// Crash-matrix row `ckpt_commit_seal_cut`, through the driver's fail-stop:
/// the process ends with the durable code, no unit names the file its commit
/// sealed, the boot unlinks that very file, every acknowledged key serves,
/// and the next commit names each file whole.
#[test]
fn a_kill_behind_a_commits_seals_stops_the_node_and_loses_nothing() {
    let dir = temp_data_dir("commit-seal-cut");
    let (code, stderr) = run_child("commit_seal_cut::a_commit_seal_cut_child", &dir);
    assert_eq!(code, Some(inf_server::EXIT_DURABLE_FAILSTOP), "the child's stderr: {stderr}");
    let line = "checkpoint commit failed (fail-stop): injected fault: ckpt_commit_seal_cut";
    assert!(stderr.contains(line), "the stderr line names the commit and the point: {stderr}");
    let named = unit(&dir).map_or(0, |unit| unit.tiers().iter().map(|t| t.files.len()).sum());
    assert_eq!(named, 0, "a unit names a file of the commit the kill cut");
    let files = tier_files(&dir);
    assert_eq!(files.len(), 1, "VACUOUS: the fill made one tier file: {files:?}");
    let (_, footer) = probe_tier_file(&StdSegmentFs, &files[0]).expect("the commit's file");
    let reason = footer.map(|footer| footer.reason);
    assert_eq!(reason, Some(SealReason::Commit), "VACUOUS: the commit sealed its file");
    // Held open across the boot: its name's loss is read from the file itself,
    // since the next life mints the same name again.
    let sealed = std::fs::File::open(&files[0]).expect("open the sealed file");
    assert_eq!(sealed.metadata().expect("stat").nlink(), 1);

    let node = Node::start_durable(1, &dir);
    let mut c = node.connect();
    c.write_all(&cmd(&[b"INF.NS", b"USE", NS])).expect("write");
    read_exactly(&mut c, b"+OK\r\n");
    for at in 0..KEYS {
        c.write_all(&cmd(&[b"GET", &key(at)])).expect("write");
        assert_eq!(read_get(&mut c).expect("served"), value(at), "key {at} after the boot");
    }
    assert_eq!(sealed.metadata().expect("stat").nlink(), 0, "the boot removed the un-named file");
    // A commit names the files whose bytes a flush confirmed, so one waits
    // here for the boot's first, as the child does for the fill's.
    let deadline = hang::Deadline::hang("the boot's first flush");
    while scrape_u64(&mut c, b"tiering", "tiering_flush_confirmed_bytes:") == 0 {
        deadline.check(|| "no flushed byte confirmed".to_owned());
    }
    c.write_all(&cmd(&[b"INF.CKPT", b"WAIT"])).expect("write");
    read_exactly(&mut c, b"+OK\r\n");
    drop(c);
    node.stop();
    let unit = unit(&dir).expect("the next commit's unit");
    let named: Vec<u32> = unit.tiers().iter().flat_map(|tier| tier.files.clone()).collect();
    let stated = std::fs::read(dir.join("shard-0").join(MANIFEST_FILE)).expect("the unit's file");
    assert!(!named.is_empty(), "VACUOUS: the next commit named no tier file");
    for id in named {
        let cold = files[0].parent().expect("the cold directory");
        let path = cold.join(inf_log::tier_file_name(id));
        let (header, footer) = probe_tier_file(&StdSegmentFs, &path).expect("a named file");
        let data_len = footer.expect("a named file is sealed").data_len;
        // The file states the range the unit's commit wrote of it.
        let base = header.identity.base.to_raw();
        let whole = [&id.to_le_bytes()[..], &base.to_le_bytes(), &data_len.to_le_bytes()].concat();
        assert!(stated.windows(whole.len()).any(|bytes| bytes == whole), "file {id} named whole");
    }
    std::fs::remove_dir_all(&dir).ok();
    receipt::verified("ckpt_commit_seal_cut", "sealed-unnamed-removed");
}
