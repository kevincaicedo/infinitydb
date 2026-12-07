//! A database with no index pays the bracket's guard alone at both entries
//! that call it, the parse stage and the inline lane (ADR-0139 A1.1 row 3).
//! The planted zero-index tax (`inf_canary_zero_index_tax`) runs in the
//! guard's no-bracket arm and counts each command it taxes, so this test is
//! the plant's reachability: its tally reads the writes at each entry, and
//! the test is red there. In every other build the tally does not exist and
//! reads 0; the entries' own counts are its engagement.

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

/// `WRITES` `JSON.SET`s on database 0, which holds no index, through the
/// parse stage and then through the inline lane, each on a fresh one-cell
/// node: every write answered, the parse stage's count risen by its writes
/// at that entry alone, and the planted tally by none at either.
#[test]
fn a_zero_index_write_pays_the_guard_alone_at_both_entries() {
    let mut taxed_at = [0; 2];
    for (at, staged) in [(0, true), (1, false)] {
        let mut rig = Rig::new(1);
        rig.cells[0].plane.shared.parse_prefetch.set(staged);
        rig.accept(0, FD);
        rig.rounds(2);
        let bytes: Vec<u8> = (0..WRITES)
            .flat_map(|n| frame(&[b"JSON.SET", b"doc", b"$", format!("{{\"n\":{n}}}").as_bytes()]))
            .collect();
        let (staged_before, taxed_before) =
            (rig.cells[0].plane.parse_stage_commands(), taxed(&rig));
        rig.send(0, FD, &bytes);
        rig.rounds(32);
        let replies = String::from_utf8_lossy(&rig.written(0, FD)).into_owned();
        assert_eq!(
            replies,
            "+OK\r\n".repeat(WRITES as usize),
            "staged {staged}: every write answered"
        );
        let staged_by = rig.cells[0].plane.parse_stage_commands() - staged_before;
        assert_eq!(staged_by, if staged { WRITES } else { 0 }, "staged {staged}: the entry ran");
        taxed_at[at] = taxed(&rig) - taxed_before;
    }
    assert_eq!(taxed_at, [0, 0], "a zero-index write taxed at the parse stage and inline");
}
