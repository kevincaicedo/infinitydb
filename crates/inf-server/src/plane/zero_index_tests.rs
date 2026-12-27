//! A database with no index pays the bracket's guard alone at both entries
//! that call it, the parse stage and the inline lane (ADR-0139 A1.1 row 3).
//! The planted zero-index tax (`inf_canary_zero_index_tax`) runs in the
//! guard's no-bracket arm and counts each command it taxes, so these tests,
//! one an entry, are the plant's reachability: its tally reads the writes at
//! each entry, and each test is red at its own. In every other build the tally
//! does not exist and reads 0; the entries' own counts are its engagement.

use crate::plane::wire_rig::{Rig, frame};
use crate::plane::*;

const FD: RawFd = 7;
const WRITES: u64 = 8;

/// The planted tax's tally: the commands it ran, in its build; else none.
fn taxed(rig: &Rig) -> u64 {
    #[cfg(inf_canary_zero_index_tax)]
    return rig.cells[0].plane.zero_index_tax();
    #[cfg(not(inf_canary_zero_index_tax))]
    {
        let _ = rig;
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
    let (staged_before, taxed_before) = (rig.cells[0].plane.parse_stage_commands(), taxed(&rig));
    rig.send(0, FD, &bytes);
    rig.rounds(32);
    let replies = String::from_utf8_lossy(&rig.written(0, FD)).into_owned();
    assert_eq!(replies, "+OK\r\n".repeat(WRITES as usize), "staged {staged}: every write answered");
    let staged_by = rig.cells[0].plane.parse_stage_commands() - staged_before;
    assert_eq!(staged_by, if staged { WRITES } else { 0 }, "staged {staged}: the entry ran");
    taxed(&rig) - taxed_before
}

/// A numbered database's index is kept by its guard alone. A build without the
/// guard, or with the tax a cycle count is read by, is red here, so no flags
/// that carry either cfg pass the suite.
#[test]
fn a_numbered_databases_write_has_its_guard() {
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
