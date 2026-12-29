//! What a tiered table keeps in memory (ADR-0053 D1): the head follows the flush
//! once the committed window is within a slice of the budget, or a write waits for
//! room, or the disk is pressed. Until then a flushed record is read from memory.

#[path = "support/room_rig.rs"]
mod room_rig;

use inf_store::{CompactionWork, MAX_KEY_LEN, OpError, TierFileBytes, TieredLookup};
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

/// A pressed disk has the head follow the flush, and so has a device that refused a
/// round: compaction takes a file that lies wholly below the head, so one that the
/// budget holds would keep its dead bytes.
#[test]
fn a_pressed_disk_takes_the_files_the_budget_would_hold() {
    let held = || {
        let mut rig = Rig::new(WINDOW, 250);
        rig.pages_to(0, LOW);
        rig.idle();
        assert_eq!(rig.table.release_if_due(rig.flush.disk_bytes()), 0, "VACUOUS: it is due");
        assert_eq!(rig.table.space().head().to_raw(), 0, "VACUOUS: the head moved before");
        rig
    };
    let mut rig = held();
    rig.table.set_disk_budget(rig.flush.disk_bytes());
    rig.idle();
    let space = rig.table.space();
    assert_eq!(space.head(), space.flushed(), "the head stands on a pressed disk");

    let mut rig = held();
    rig.table.note_flush_device_full();
    let released = rig.table.release_if_due(rig.flush.disk_bytes());
    assert!(released > 0, "the head stands on a full device");
}

/// A write that the disk budget refused, though not at 7/8 of it, is remembered until the
/// head is past the file that has its bytes, and compaction takes that file (ADR-0063 D3):
/// nobody is told that nothing is left to give while the file lies in memory.
#[test]
fn a_refused_write_has_the_head_pass_the_file_that_holds_its_bytes() {
    let len = PAGE as usize - OVERHEAD;
    let mut rig = Rig::new(WINDOW, 250);
    rig.pages_to(0, WINDOW / 2);
    rig.idle();
    rig.commit_seal(1);
    for key in 1..=5 {
        let at = inf_foundation::LogicalAddr::from_raw(u64::from(key) * PAGE).expect("in range");
        rig.delete_at(key, at, len);
    }
    let file = &rig.table.live_set().files()[0];
    let (end, dead) = (file.base + file.data_len, file.dead_bytes);
    assert_eq!(dead, 5 * PAGE, "VACUOUS: the file's dead bytes");
    assert_eq!(rig.table.space().head().to_raw(), 0, "VACUOUS: the head moved before");

    // Half a page is left below the line of new bytes, and a page is asked for.
    let refresh = |rig: &mut Rig| {
        let standing = TierFileBytes::standing(rig.flush.disk_bytes());
        rig.table.refresh_disk_admission(standing);
    };
    rig.table.set_disk_budget((rig.gross() + PAGE / 2).div_ceil(19) * 20);
    refresh(&mut rig);
    let (key, value) = ([b'k'; MAX_KEY_LEN], vec![b'v'; len]);
    let refused = rig.table.insert(&key, &value, rig.hasher.hash(&key));
    assert!(matches!(refused, Err(OpError::DiskFull(_))), "VACUOUS: {refused:?}");
    assert!(rig.table.disk_full().is_some() || rig.table.compaction_pressure(0), "VACUOUS");
    assert!(!rig.table.disk_pressure(rig.flush.disk_bytes()), "VACUOUS: 7/8 are used");

    // The cell's turns: its release step, the look at the disk, compaction's question.
    let taken = (0..2 * WINDOW).any(|_| {
        rig.turn();
        refresh(&mut rig);
        let used = rig.flush.disk_bytes();
        let pressure = rig.table.compaction_pressure(used);
        let work = rig.table.compaction_work(&rig.flush, pressure, 1 << 30);
        matches!(work, CompactionWork::Read { .. })
    });
    let (head, told) = (rig.table.space().head().to_raw(), rig.table.compact_idle_pressure());
    assert!(taken, "FORGOTTEN: the head rests at {head} below {end}, {dead} bytes dead");
    assert_eq!(told, 0, "the owner is told that nothing is left to give");
}
