//! A database with no index pays the bracket's guard alone at both entries
//! that call it, the parse stage and the inline lane (ADR-0139 A1.1 row 3),
//! and a named namespace its own check at each of its two sites, the local
//! pump and the fabric's owner (ADR-0227 D3).
//! The planted zero-index tax (`inf_canary_zero_index_tax`) runs where a guard
//! opens no bracket and counts each command it taxes, so these tests, one an
//! entry, are the plant's reachability: its tally reads the writes at each
//! entry, and each test is red at its own. In every other build the tally does
//! not exist and reads 0; the entries' own counts are its engagement.

use crate::plane::wire_rig::{Rig, frame};
use crate::plane::*;

const FD: RawFd = 7;
const WRITES: u64 = 8;

/// The planted tax's tally on `cell`: the commands it ran there, in its
/// build; else none.
fn taxed(rig: &Rig, cell: usize) -> u64 {
    #[cfg(inf_canary_zero_index_tax)]
    return rig.cells[cell].plane.zero_index_tax();
    #[cfg(not(inf_canary_zero_index_tax))]
    {
        let _ = (rig, cell);
        0
    }
}

/// `WRITES` `JSON.SET`s on database 0, which holds no index, through one
/// entry on a fresh one-cell node: every write answered, the parse stage's
/// count risen by the writes at that entry alone, and the planted tally by
/// none: the commands it taxed at that entry.
fn taxed_at(staged: bool) -> u64 {
    let mut rig = Rig::new(1);
    rig.cells[0].plane.shared.parse_prefetch.set(staged);
    rig.accept(0, FD);
    rig.rounds(2);
    let bytes: Vec<u8> = (0..WRITES)
        .flat_map(|n| frame(&[b"JSON.SET", b"doc", b"$", format!("{{\"n\":{n}}}").as_bytes()]))
        .collect();
    let (staged_before, taxed_before) = (rig.cells[0].plane.parse_stage_commands(), taxed(&rig, 0));
    rig.send(0, FD, &bytes);
    rig.rounds(32);
    let replies = String::from_utf8_lossy(&rig.written(0, FD)).into_owned();
    assert_eq!(replies, "+OK\r\n".repeat(WRITES as usize), "staged {staged}: every write answered");
    let staged_by = rig.cells[0].plane.parse_stage_commands() - staged_before;
    assert_eq!(staged_by, if staged { WRITES } else { 0 }, "staged {staged}: the entry ran");
    taxed(&rig, 0) - taxed_before
}

/// `WRITES` `JSON.SET`s in a memory namespace that holds no index, sent to
/// cell 0 and owned by `owner`: every write answered and in the owner's store,
/// and the planted tally there by none: the commands it taxed at that site.
fn taxed_in_a_namespace(owner: u16) -> u64 {
    let id = inf_store::NsId(inf_store::FIRST_NAMED_NS_ID);
    let spec = inf_store::NsSpec {
        id,
        name: b"named".to_vec(),
        mode: inf_store::NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    };
    let mut rig = Rig::with_namespaces(owner + 1, &[spec]);
    rig.accept(0, FD);
    rig.send(0, FD, &frame(&[b"INF.NS", b"USE", b"named"]));
    rig.rounds(32);
    let (key, at) = (rig.key_on(owner, "doc"), usize::from(owner));
    let write = |n| frame(&[b"JSON.SET", &key, b"$", format!("{{\"n\":{n}}}").as_bytes()]);
    let before = taxed(&rig, at);
    rig.send(0, FD, &(0..WRITES).flat_map(write).collect::<Vec<u8>>());
    rig.rounds(64);
    let replies = String::from_utf8_lossy(&rig.written(0, FD)).into_owned();
    assert_eq!(
        replies,
        "+OK\r\n".repeat(WRITES as usize + 1),
        "cell {owner}: every write answered"
    );
    let stored = rig.cells[at].plane.shared.store.borrow().ns_store(id).map_or(0, |s| s.len());
    assert_eq!(stored, 1, "cell {owner}: the site ran");
    taxed(&rig, at) - before
}

/// An index is kept by its guard alone, a numbered database's and a named
/// namespace's. A build without the guards, or with the tax a cycle count is
/// read by, is red here, so no flags that carry either cfg pass the suite.
#[test]
fn a_write_has_its_guard() {
    let measuring = [cfg!(inf_measure_no_index_guard), cfg!(inf_measure_tax_in_cycles)];
    assert_eq!(measuring, [false; 2], "no index is maintained, or a write pays 40 steps");
}

/// The parse stage's entry: red under the plant there alone.
#[test]
fn a_zero_index_write_pays_the_guard_alone_at_the_parse_stage() {
    assert_eq!(taxed_at(true), 0, "a zero-index write taxed at the parse stage");
}

/// The inline lane's entry: red under the plant there alone.
#[test]
fn a_zero_index_write_pays_the_guard_alone_inline() {
    assert_eq!(taxed_at(false), 0, "a zero-index write taxed inline");
}

/// The local pump's site: red under the plant there alone.
#[test]
fn a_zero_index_write_of_a_namespace_pays_its_check_alone_at_home() {
    assert_eq!(taxed_in_a_namespace(0), 0, "a namespace's zero-index write taxed at home");
}

/// The fabric's site: red under the plant there alone.
#[test]
fn a_zero_index_write_of_a_namespace_pays_its_check_alone_at_its_owner() {
    assert_eq!(taxed_in_a_namespace(1), 0, "a namespace's zero-index write taxed at its owner");
}
