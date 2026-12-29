//! What a tiered table keeps in memory (ADR-0053 D1): the head follows the flush
//! once the committed window is within a slice of the budget, or a write waits for
//! room, or the disk is pressed. Until then a flushed record is read from memory.

#[path = "support/room_rig.rs"]
mod room_rig;

use inf_store::TieredLookup;
use room_rig::{OVERHEAD, PAGE, Rig};

/// The window of every table here, its budget and one slice of a page.
const WINDOW: u64 = 64;
/// The committed pages above which the head follows the flush.
const LOW: u64 = WINDOW - 2;

/// Pages of the table in memory.
fn committed(rig: &Rig) -> u64 {
    rig.table.space().report().committed_bytes / PAGE
}

/// Whether the record of `key` is read from memory.
fn in_memory(rig: &Rig, key: u32) -> bool {
    let key = format!("{key:0width$}", width = inf_store::MAX_KEY_LEN).into_bytes();
    let found = rig.table.lookup(&key, rig.hasher.hash(&key), &[]);
    assert!(!matches!(found, TieredLookup::Miss), "the key was written");
    !matches!(found, TieredLookup::Cold(_))
}

#[test]
fn a_flushed_record_stays_in_memory_while_the_budget_holds_it() {
    let mut rig = Rig::new(WINDOW, 250);
    rig.pages_to(0, LOW);
    rig.idle();
    let flushed = rig.table.space().flushed().to_raw();
    assert!(flushed > LOW / 2 * PAGE, "VACUOUS: {flushed} bytes are flushed");
    assert_eq!(rig.table.space().head().to_raw(), 0, "the head left records the budget holds");
    assert!(in_memory(&rig, 0), "the oldest record is read from the disk");

    // Each page past it lets the oldest go, and no other.
    for page in LOW + 1..=3 * WINDOW {
        rig.pages_to(page as u32, page);
        rig.idle();
        assert_eq!(committed(&rig), LOW, "at {page} pages written");
    }
    assert!(!in_memory(&rig, 0), "VACUOUS: nothing was let go");
}

/// A write longer than the room the budget leaves above it is answered: its need
/// moves the head, though the window is not within a slice of the budget.
#[test]
fn a_long_write_finds_room_under_a_budget_that_is_not_full() {
    let mut rig = Rig::new(WINDOW, 250);
    rig.pages_to(0, LOW);
    rig.idle();
    let len = rig.longest();
    assert!((len + OVERHEAD) as u64 > 2 * PAGE, "VACUOUS: the room is there");
    assert_eq!(rig.table.space().head().to_raw(), 0, "VACUOUS: the head moved before");
    rig.set_waiting(1 << 20, len).expect("the write is answered");
    assert!(rig.table.space().head().to_raw() > 0, "VACUOUS: no need was left");
}

/// Dead files the budget would hold are given back once the disk is pressed.
#[test]
fn a_pressed_disk_takes_the_files_the_budget_would_hold() {
    let mut rig = Rig::new(WINDOW, 250);
    rig.pages_to(0, LOW);
    rig.idle();
    rig.commit_seal(1);
    let file = rig.table.live_set().files()[0].clone();
    assert_eq!(rig.table.space().head().to_raw(), 0, "VACUOUS: the head moved before");
    rig.table.set_disk_budget(rig.gross() + PAGE);
    rig.idle();
    let head = rig.table.space().head().to_raw();
    assert!(head >= file.dead_bytes.max(PAGE), "the head stands at {head} on a pressed disk");
}
