//! What a tiered table at its `DISK-BUDGET` lets in (ADR-0266): a line for new
//! bytes and one for rewrites, the region's dead bytes against nobody, and what
//! the disk holds at its top. The table is driven by its cell's own steps alone,
//! no command among them.
#![allow(clippy::disallowed_types, reason = "test target: its own record of the keys")]

#[path = "support/room_rig.rs"]
mod room_rig;

use std::collections::BTreeMap;

use inf_foundation::LogicalAddr;
use inf_log::TierDrive;
use inf_log::flush::{TierFileMeta, unlink_tier_file};
use inf_store::{
    CompactionWork, DemotionConfig, MAX_KEY_LEN, OpError, TierFileBytes, TieredLookup,
};
use room_rig::{OVERHEAD, PAGE, Rig, data_of};

/// The records are of a quarter page, the keys of the longest length.
const LEN: usize = PAGE as usize / 4 - OVERHEAD;
const RECORD: u64 = PAGE / 4;
const MEM: u64 = 32 * PAGE;

struct Cell {
    rig: Rig,
    budget: u64,
    ckpt: u64,
    /// The keys the table holds, each with its value's length.
    held: BTreeMap<u32, usize>,
    /// The files taken by compaction that still stand, with what was live in
    /// each as it was taken.
    taken: BTreeMap<u32, u64>,
    seed: u64,
    /// A landing that is owed comes this many turns behind the last one.
    apart: u32,
    since: u32,
    /// What compaction reads in a turn.
    slice: u64,
}

fn name(key: u32) -> Vec<u8> {
    format!("{key:0width$}", width = MAX_KEY_LEN).into_bytes()
}

impl Cell {
    fn new(budget: u64, permille: u32) -> Cell {
        Cell::with_files_of(budget, permille, 64 << 20)
    }

    fn with_files_of(budget: u64, permille: u32, capacity: u64) -> Cell {
        Cell::over(MEM, budget, permille, capacity)
    }

    fn over(mem: u64, budget: u64, permille: u32, capacity: u64) -> Cell {
        let demote =
            DemotionConfig { mutable_permille: permille, ..DemotionConfig::for_budget(mem, PAGE) };
        let mut rig = Rig::with_files_of(demote, capacity);
        rig.table.set_disk_budget(budget);
        let (held, taken) = (BTreeMap::new(), BTreeMap::new());
        let mut cell = Cell {
            rig,
            budget,
            ckpt: 0,
            held,
            taken,
            seed: 7,
            apart: 0,
            since: 0,
            slice: 4 * PAGE,
        };
        cell.refresh();
        cell
    }

    fn random(&mut self, below: usize) -> usize {
        self.seed =
            self.seed.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(0x1405_7B7E_F767_814F);
        ((self.seed >> 33) % below as u64) as usize
    }

    fn refresh(&mut self) {
        self.rig.table.refresh_disk_admission(TierFileBytes::standing(self.rig.flush.disk_bytes()));
    }

    /// The rewrite room of the settings in force, which the table says itself.
    fn room(&self) -> u64 {
        let room = self.rig.table.demotion().mutable_target_bytes().min(self.budget / 8);
        assert_eq!(self.rig.table.disk_rewrite_room(), room, "the region, or an eighth");
        room
    }

    /// The bound a drive is planned by: the budget and the larger of the rewrite
    /// room and one file's live bytes.
    fn within_the_top(&mut self, when: &str) {
        let gross = self.rig.gross();
        let files = self.rig.table.live_set().files();
        self.taken.retain(|id, _| files.iter().any(|file| file.id == *id));
        let one_file = self.taken.values().max().copied().unwrap_or(0);
        // What is still to be filed takes a header, a footer, a last frame cut short
        // and four bytes a frame beside its records.
        let frames = 3 * PAGE + (self.room().max(one_file) + MEM) / 1_000;
        let top = self.budget + self.room().max(one_file) + frames;
        assert!(gross <= top, "PAST THE TOP {when}: {gross} of {top}, budget {}", self.budget);
    }

    /// A `SET` of `key`: let in, or refused for the disk. One that finds no room
    /// at the tail waits for the cell's turns.
    fn set(&mut self, key: u32, len: usize) -> bool {
        let (key_bytes, value) = (name(key), vec![b'v'; len]);
        let hash = self.rig.hasher.hash(&key_bytes);
        for _ in 0..10_000 {
            let table = &mut self.rig.table;
            let done = match table.lookup(&key_bytes, hash, &[]) {
                TieredLookup::Ram(at) | TieredLookup::Cold(at) => {
                    let old = self.held[&key] + OVERHEAD;
                    table.update(&key_bytes, &value, hash, at, old, 0)
                }
                TieredLookup::Miss => table.insert(&key_bytes, &value, hash),
            };
            match done {
                Ok(_) => {
                    self.held.insert(key, len);
                    return true;
                }
                Err(OpError::DiskFull(_)) => return false,
                Err(OpError::OutOfMemory) => {
                    table.write_stall_target(&key_bytes, &value);
                    self.turn();
                }
                Err(other) => panic!("a write of {len} bytes: {other:?}"),
            }
        }
        panic!("no room at the tail for {len} bytes");
    }

    fn delete(&mut self, key: u32) {
        let len = self.held.remove(&key).expect("a held key") + OVERHEAD;
        let key = name(key);
        let hash = self.rig.hasher.hash(&key);
        match self.rig.table.lookup(&key, hash, &[]) {
            TieredLookup::Ram(at) | TieredLookup::Cold(at) => self.rig.table.delete(hash, at, len),
            TieredLookup::Miss => panic!("a held key is not found"),
        }
    }

    /// One turn of MAINTAIN and what it asks for: one read of a copy, and the
    /// landing that is owed.
    fn turn(&mut self) {
        self.rig.turn();
        self.refresh();
        let pressure = self.rig.table.compaction_pressure(self.rig.flush.disk_bytes());
        let work = self.rig.table.compaction_work(&self.rig.flush, pressure, self.slice);
        if let CompactionWork::Read { file_id, addr, len } = work {
            let files = self.rig.table.live_set().files();
            let file = files.iter().find(|file| file.id == file_id).expect("a file it knows");
            self.taken.entry(file_id).or_insert(file.data_len - file.dead_bytes);
            let sealed = self.rig.flush.sealed();
            let meta = sealed.iter().find(|meta| meta.id == file_id).expect("sealed");
            let from = addr.to_raw() - meta.base.to_raw();
            let bytes = data_of(&self.rig.disk, &meta.path, from, len);
            self.rig.table.compaction_apply(file_id, addr, &bytes);
            self.within_the_top("behind a copy");
        }
        self.since += 1;
        if self.since > self.apart && self.rig.table.landing_owed().is_some() {
            (self.ckpt, self.since) = (self.ckpt + 1, 0);
            self.rig.land(self.ckpt);
            self.refresh();
            self.within_the_top("behind a landing");
        }
    }

    fn turns(&mut self, count: u32) {
        (0..count).for_each(|_| self.turn());
    }

    /// New keys from `from` on until one is refused, turns between them; how many
    /// were let in.
    fn fill(&mut self, from: u32) -> u32 {
        let mut key = from;
        while self.set(key, LEN) {
            key += 1;
            self.turn();
        }
        key - from
    }

    /// Whether a new key is let in within `turns`, tried at each.
    fn let_in_within(&mut self, key: u32, turns: u32) -> bool {
        (0..turns).any(|_| {
            self.turn();
            self.set(key, LEN)
        })
    }

    /// Live record bytes of all the keys.
    fn live(&self) -> u64 {
        self.held.values().map(|len| (len + OVERHEAD) as u64).sum()
    }
}

/// A budget below the mutable region: the table is full before a byte is
/// flushed. Once every key is deleted a write is let in, and the whole budget
/// again behind the cell's own steps.
#[test]
fn a_budget_below_the_region_is_whole_again_once_its_keys_are_deleted() {
    let mut cell = Cell::new(8 * PAGE, 500);
    let first = cell.fill(0);
    assert_eq!(cell.rig.flush.disk_bytes(), 0, "VACUOUS: the region was flushed");
    (0..first).for_each(|key| cell.delete(key));
    assert!(cell.let_in_within(1_000, 1), "FULL FOR GOOD: beside nothing alive");
    for again in 1..first {
        assert!(cell.let_in_within(1_000 + again, 40), "FULL after {again} of {first} keys");
    }
}

/// The newest keys of a full table are deleted, all of them in the region: as
/// many new ones are let in, the first at once, with no command.
#[test]
fn what_is_deleted_from_the_region_of_a_full_table_is_let_in_again() {
    let mut cell = Cell::new(8 * MEM, 500);
    let keys = cell.fill(0);
    cell.turns(20);
    let region =
        cell.rig.table.space().tail().to_raw() - cell.rig.table.space().ro_boundary().to_raw();
    let newest = u32::try_from(region / RECORD).expect("few") - 1;
    assert!(newest > 50, "VACUOUS: {newest} keys in the region");
    (keys - newest..keys).for_each(|key| cell.delete(key));
    assert!(cell.let_in_within(10_000, 1), "FULL FOR GOOD beside {newest} dead records");
    // Less one more file's header, footer and last frame.
    for key in 10_001..10_000 + newest - 12 {
        assert!(cell.let_in_within(key, 2_000), "FULL at {key} of {newest}");
    }
}

/// The region's dead bytes stand on the disk until they are given back, whoever
/// they stand against: new keys that take their place stop where the rewrites do,
/// at 99 % of the budget (ADR-0266 D2).
#[test]
fn new_keys_beside_the_regions_dead_bytes_stop_at_the_rewrites_line() {
    let mut cell = Cell::new(16 * PAGE, 500);
    let first = cell.fill(0);
    (0..first).for_each(|key| cell.delete(key));
    cell.refresh();
    let more = (1_000..).take_while(|key| cell.set(*key, LEN)).count();
    assert!(more > 0, "VACUOUS: no key takes a dead one's place");
    let (gross, line) = (cell.rig.gross(), 16 * PAGE * 99 / 100);
    assert!(gross <= line, "THE DISK'S OWN LINE: {gross} of {line} beside dead bytes");
}

/// A round that is in its file, and whose end no frame claims yet, is on the disk
/// and nowhere else: it is counted there and not a second time with the bytes that
/// no file holds (ADR-0266 D2).
#[test]
fn the_open_files_last_round_is_counted_once() {
    let mut rig = Rig::with_one_round_open(4);
    let gross = rig.gross();
    // Room for a byte or more, and for less than the round's page.
    rig.table.set_disk_budget((gross + PAGE / 2) * 20 / 19);
    rig.table.refresh_disk_admission(TierFileBytes::standing(rig.flush.disk_bytes()));
    assert!(rig.table.disk_full().is_none(), "COUNTED TWICE: the page of a round in its file");
}

/// New keys let in before the first refusal, by the budget in eighths of the
/// memory, as the build before the two lines let them in.
const BEFORE_THE_FIRST_REFUSAL: [(u64, u32); 6] =
    [(4, 48), (8, 109), (16, 231), (32, 474), (50, 748), (128, 1_933)];

#[test]
fn no_fewer_new_keys_are_let_in_than_by_one_line() {
    let mut fell = vec![];
    for (eighths, before) in BEFORE_THE_FIRST_REFUSAL {
        let keys = Cell::new(MEM / 8 * eighths, 250).fill(0);
        if keys < before {
            fell.push((eighths, keys, before));
        }
    }
    assert_eq!(fell, [], "FEWER NEW KEYS: eighths of the memory, let in, before");
}

/// Uniform rewrites of one length at a full budget, for `steps`, a new key tried
/// at every eighth; one is deleted for each new key let in. How many rewrites
/// and new keys were let in.
fn uniform(budget: u64, steps: u32) -> (u32, u32) {
    let mut cell = Cell::new(budget, 250);
    let mut next = cell.fill(0);
    // A tenth of the keys die, all over the files: the live bytes allow new ones.
    for key in (0..next).step_by(10) {
        cell.delete(key);
    }
    let (mut rewrites, mut adds) = (0, 0);
    for step in 0..steps {
        let at = cell.random(cell.held.len());
        let key = *cell.held.keys().nth(at).expect("in range");
        rewrites += u32::from(cell.set(key, LEN));
        if step % 8 == 0 && cell.set(next, LEN) {
            (next, adds) = (next + 1, adds + 1);
            let at = cell.random(cell.held.len());
            let key = *cell.held.keys().nth(at).expect("in range");
            cell.delete(key);
        }
        if step % 4 == 0 {
            cell.turn();
        }
        cell.within_the_top("beside rewrites");
    }
    assert!(cell.live() < budget);
    (rewrites, adds)
}

/// Rewrites and new keys let in of 6,000 and 750, by the budget in eighths of the
/// memory, as the build before the two lines let them in.
const BESIDE_REWRITES: [(u64, (u32, u32)); 4] =
    [(8, (1_832, 0)), (32, (2_040, 83)), (50, (1_686, 76)), (128, (847, 53))];

/// Steady rewrites take no new key's place, and the disk stays within its top
/// beside half dead files, looked at behind each write, copy and landing.
#[test]
fn rewrites_at_a_full_budget_starve_no_new_key() {
    let mut fell = vec![];
    for (eighths, before) in BESIDE_REWRITES {
        let now = uniform(MEM / 8 * eighths, 6_000);
        if now.0 < before.0 || now.1 < before.1 {
            fell.push((eighths, now, before));
        }
    }
    assert_eq!(fell, [], "FEWER LET IN: eighths of the memory, now, before");
}

/// A key that left the region of a full table is written again at its length:
/// the budget has a room for it that no new key takes.
#[test]
fn a_rewrite_out_of_the_region_goes_on_where_a_new_key_does_not() {
    let mut cell = Cell::new(8 * MEM, 250);
    let keys = cell.fill(0);
    cell.turns(20);
    assert!(!cell.set(keys, LEN), "VACUOUS: a new key is let in");
    let hot = u32::try_from(cell.room() * 15 / 16 / RECORD).expect("few");
    for key in 0..hot {
        assert!(cell.set(key, LEN), "REFUSED: rewrite {key} of {hot}");
    }
    assert!(!cell.set(keys, LEN), "a new key takes the rewrites' room");
    let longer = cell.set(hot + 1, LEN + 1);
    assert!(!longer, "a longer value adds bytes, and is no rewrite");
    assert!(cell.set(hot + 1, LEN - 1), "a shorter one is");
}

/// The mutable region can begin at the ring's top, behind a hole that no record fills
/// and that the flush has crossed. Nothing sealed waits for a file then, so the dead
/// bytes of the region are given back to a refused write as they are elsewhere.
#[test]
fn a_region_that_begins_at_the_rings_top_is_cut_for_a_refused_write() {
    // A record a few bytes short of a quarter page, so that the ring ends in a hole.
    let len = LEN - 8;
    let mut cell = Cell::new(64 * MEM, 500);
    let ring = cell.rig.table.space().ring_bytes();
    let begins = |cell: &Cell| cell.rig.table.space().ro_boundary().to_raw();
    let mut keys = 0;
    while begins(&cell) == 0 || begins(&cell) % ring != 0 {
        assert!(keys < 1_000, "VACUOUS: the region never begins at the ring's top");
        assert!(cell.set(keys, len), "a budget far off");
        (keys, _) = (keys + 1, cell.rig.idle());
    }
    assert!(cell.rig.table.space().counters().seal_holes > 0, "VACUOUS: no hole behind it");
    // A third of the region dies, and the budget holds what stands and no record more.
    let region = u32::try_from((cell.rig.table.space().tail().to_raw() - begins(&cell)) / RECORD);
    let region = region.expect("few");
    (keys - region / 3..keys).for_each(|key| cell.delete(key));
    cell.budget = cell.rig.gross() * 100 / 99;
    cell.rig.table.set_disk_budget(cell.budget);
    cell.refresh();
    assert!(!cell.set(keys, len), "VACUOUS: the budget holds one more");
    assert!(cell.let_in_within(keys, 100), "FULL FOR GOOD: the region is never cut");
}

/// A table that is all live gives nothing for the writes it refuses: no seal, no
/// flush, no copy, no landing, and its keys in the region stay there.
#[test]
fn a_table_all_live_moves_nothing_for_what_it_refuses() {
    let mut cell = Cell::new(4 * MEM, 250);
    let keys = cell.fill(0);
    cell.turns(50);
    let space = |cell: &Cell| {
        let space = cell.rig.table.space();
        (space.ro_boundary(), space.flushed(), space.tail(), cell.ckpt)
    };
    let before = (space(&cell), cell.rig.reads, cell.rig.table.write_accounting());
    for _ in 0..500 {
        assert!(!cell.set(keys, LEN), "VACUOUS: a new key is let in");
        cell.turn();
    }
    let after = (space(&cell), cell.rig.reads, cell.rig.table.write_accounting());
    assert_eq!(after, before, "MOVED for a write that is refused after it too");
    assert!(cell.rig.table.compact_idle_pressure() > 0, "and the owner is told");
}

/// `DISK-BUDGET` lowered under what stands, and `MEM-BUDGET` with it: nothing is
/// let in above the new lines, and the deletes that make room are answered with
/// no command.
#[test]
fn a_lowered_setting_is_met_by_deletes_alone() {
    let mut cell = Cell::new(6 * MEM, 250);
    let keys = cell.fill(0);
    cell.budget = 4 * MEM;
    cell.rig.table.set_disk_budget(cell.budget);
    let demote =
        DemotionConfig { mutable_permille: 250, ..DemotionConfig::for_budget(MEM / 2, PAGE) };
    cell.rig.table.set_demotion(demote).expect("a smaller window");
    assert!(!cell.set(keys, LEN) && !cell.set(0, LEN), "let in above the budget");
    let copied = cell.rig.table.write_accounting().compaction_bytes;
    for _ in 0..20 {
        cell.rig.turn();
        cell.refresh();
        assert!(!cell.set(0, LEN), "a rewrite above the budget");
    }
    assert_eq!(cell.rig.table.write_accounting().compaction_bytes, copied, "copies for nothing");
    // The newest half goes, the region with it.
    (keys / 2..keys).for_each(|key| cell.delete(key));
    for ckpt in 0..200 {
        cell.rig.turn();
        cell.refresh();
        if cell.set(0, LEN) && cell.set(keys, LEN) {
            return;
        }
        let pressure = cell.rig.table.compaction_pressure(cell.rig.flush.disk_bytes());
        if pressure {
            cell.rig.compact();
        }
        if cell.rig.table.landing_owed().is_some() {
            cell.rig.land(1_000 + ckpt);
        }
    }
    panic!("FULL FOR GOOD below a lowered budget");
}

/// Rewrites that outrun compaction, over files of twice the memory: what a landing
/// gives is more than the rewrite room, and less than what lies between the two
/// lines. A new key waits at the lower one. The rewrites stop at the room above it
/// and leave the rest to that key, or they would take all of it each time, for as
/// long as they go on (ADR-0266 D2).
#[test]
fn a_new_key_that_waits_is_let_in_beside_steady_rewrites() {
    const M: u64 = 8 * MEM;
    let mut cell = Cell::over(M, 16 * M, 250, 2 * M);
    cell.slice = PAGE;
    let mut next = cell.fill(0);
    let live = 16 * M / 100 * 85 / RECORD;
    let mut key = 0;
    while cell.held.len() as u64 > live {
        key = (key + 7_919) % next;
        if cell.held.contains_key(&key) {
            cell.delete(key);
        }
    }
    let held = |cell: &mut Cell, below: u32| loop {
        let key = cell.random(below as usize) as u32;
        if cell.held.contains_key(&key) {
            return key;
        }
    };
    let (mut rewrites, mut adds) = (0, 0);
    for step in 0..24 * 10_000 {
        let key = held(&mut cell, next);
        rewrites += u32::from(cell.set(key, LEN));
        if step % 8 == 0 && cell.set(next, LEN) {
            (next, adds) = (next + 1, adds + 1);
            let key = held(&mut cell, next);
            cell.delete(key);
        }
        if step % 24 == 0 {
            cell.turn();
        }
    }
    println!("{rewrites} rewrites and {adds} new keys let in, {} landings", cell.ckpt);
    assert!(cell.ckpt > 4 && rewrites > 1_000, "VACUOUS: {} landings", cell.ckpt);
    assert!(adds >= 4 * cell.ckpt as u32, "STARVED: {adds} new keys beside {rewrites} rewrites");
}

/// Landings far apart, so that one file waits emptied for its landing as the next
/// is copied, a record a turn: rewrites that come in a burst then fill what the
/// first gives back, and leave the copy under way the bytes that it will still
/// add. The disk's top holds behind each write and each part of a copy (ADR-0266
/// D3).
#[test]
fn rewrites_beside_a_copy_leave_it_the_rest_of_its_bytes() {
    let mut most = 0;
    for (apart, quarters) in [(50, 16), (200, 16), (800, 1), (2_000, 1)] {
        let mut cell = Cell::with_files_of(16 * MEM, 250, 2 * MEM);
        let keys = cell.fill(0);
        for key in (0..keys).filter(|key| key % 5 < 2) {
            cell.delete(key);
        }
        (cell.apart, cell.slice) = (apart, quarters * RECORD);
        for step in 0..20_000 {
            let at = cell.random(cell.held.len());
            let key = *cell.held.keys().nth(at).expect("in range");
            cell.set(key, LEN);
            cell.within_the_top("beside a copy");
            let a_turn = if cell.taken.len() > 1 { 100 } else { 2 };
            if step % a_turn == 0 {
                cell.turn();
            }
            most = most.max(cell.taken.len());
        }
    }
    assert!(most > 1, "VACUOUS: no file is copied beside one that waits");
}

/// A setting made while a round is out reads the files as the last look counted
/// them, and with it where they ended: a span that was filed since is no room.
#[test]
fn a_setting_beside_a_round_finds_the_room_that_the_look_left() {
    let mut cell = Cell::new(64 * MEM, 500);
    let mut key = 0;
    while !cell.rig.table.flush_pending(&cell.rig.flush) {
        assert!(cell.set(key, LEN), "a budget far off");
        key += 1;
        cell.rig.table.seal_slice();
    }
    cell.refresh();
    let room = |cell: &Cell| {
        let refused = |bytes: &usize| cell.rig.table.budget_refuses_add(*bytes);
        let steps = (0..64 * MEM as usize).step_by(OVERHEAD);
        steps.into_iter().find(refused).expect("a budget")
    };
    let left = room(&cell);
    let filed = cell.rig.table.live_set().filed_end();
    let span = cell.rig.table.stage_flush_round(&mut cell.rig.flush).expect("stages");
    assert!(cell.rig.table.live_set().filed_end() > filed, "VACUOUS: no span is filed");
    cell.rig.table.set_disk_budget(cell.budget);
    assert_eq!(room(&cell), left, "GIVEN TWICE: the {span} bytes of the round");
    cell.rig.run_round();
}

/// The sums of a disk budget (ADR-0266 D2) counted anew from the files on the
/// disk, those given up and not unlinked among them, and from the test's own
/// record of what was written, copied and died.
struct Books {
    cell: Cell,
    /// Files that a landing gave up and whose unlink is out.
    out: Vec<TierFileMeta>,
    /// Bytes of the files on the disk, and of those unlinked since, as of the last
    /// look: the table hears of neither before the next.
    disk: u64,
    gone: u64,
    /// Records that died, whatever holds them: where each began, its length.
    dead: BTreeMap<u64, u64>,
    /// Bytes copied out of each file that no landing gave up yet.
    copied: BTreeMap<u32, u64>,
    /// The file under a scan, and where its records begin and end.
    scan: Option<(u32, u64, u64)>,
    /// The file taken past the budget last, with its live bytes.
    past: Option<(u32, u64)>,
    /// What each line had left as the table last looked: new bytes', rewrites',
    /// and rewrites' beside a new key that waits.
    left: [i128; 3],
    /// Whether a new key was ever refused, so that one may wait.
    waits: bool,
    /// Whether a landing stands between its scan of the files and its commit.
    landing: bool,
    /// The flush by slices, as a boot drives it, instead of by rounds.
    slices: bool,
    /// The setting that the changes of it stay about.
    about: u64,
    /// How often each thing happened: a run that never met one says nothing of it.
    seen: BTreeMap<&'static str, u32>,
}

impl Books {
    fn new(budget: u64, permille: u32, capacity: u64, seed: u64) -> Books {
        let mut cell = Cell::with_files_of(budget, permille, capacity);
        cell.seed = seed;
        let slices = seed.is_multiple_of(4);
        if slices {
            cell.rig.flush.set_drive(TierDrive::Seam);
        }
        let mut books = Books {
            cell,
            out: vec![],
            disk: 0,
            gone: 0,
            dead: BTreeMap::new(),
            copied: BTreeMap::new(),
            scan: None,
            past: None,
            left: [0; 3],
            waits: false,
            landing: false,
            slices,
            about: budget,
            seen: BTreeMap::new(),
        };
        books.look();
        books
    }

    fn see(&mut self, what: &'static str) {
        *self.seen.entry(what).or_default() += 1;
    }

    /// Where the held `key` stands.
    fn at(&self, key: u32) -> u64 {
        let (bytes, rig) = (name(key), &self.cell.rig);
        match rig.table.lookup(&bytes, rig.hasher.hash(&bytes), &[]) {
            TieredLookup::Ram(at) | TieredLookup::Cold(at) => at.to_raw(),
            TieredLookup::Miss => panic!("a held key is not found"),
        }
    }

    /// The held keys in `[from, to)`, by each one's own place.
    fn within(&self, from: u64, to: u64) -> Vec<(u32, u64)> {
        let held = self.cell.held.iter();
        let of = held.filter(|&(&key, _)| (from..to).contains(&self.at(key)));
        of.map(|(&key, &len)| (key, (len + OVERHEAD) as u64)).collect()
    }

    fn live_in(&self, from: u64, to: u64) -> u64 {
        self.within(from, to).iter().map(|(_, len)| len).sum()
    }

    /// The bytes of every tier file that lies on the disk.
    fn on_disk(&self) -> u64 {
        let disk = &self.cell.rig.disk;
        let files = disk.names_where(|path| path.extension().is_some_and(|end| end == "itier"));
        files.iter().map(|path| disk.contents(path).expect("it lies there").len() as u64).sum()
    }

    /// Those of the last look, and all that no file holds yet.
    fn gross(&self) -> u64 {
        let (flush, space) = (&self.cell.rig.flush, self.cell.rig.table.space());
        let sealed = flush.sealed().last().map(|meta| meta.base.to_raw() + meta.data_len);
        let open = flush.active().map(|(_, base, data_len, _, _)| base.to_raw() + data_len);
        let filed = open.or(sealed).unwrap_or(0).max(space.flushed().to_raw());
        self.disk + space.tail().to_raw() - filed
    }

    /// The two lines, less the sums as they are (ADR-0266 D2).
    fn recount(&mut self) {
        let table = &self.cell.rig.table;
        let (budget, gross) = (i128::from(self.cell.budget), i128::from(self.gross()));
        let ro = table.space().ro_boundary().to_raw();
        let region_dead = i128::from(self.dead.range(ro..).map(|(_, len)| len).sum::<u64>());
        let out: u64 = self.out.iter().map(TierFileMeta::disk_bytes).sum();
        let mut coming = i128::from(out + self.gone);
        let mut places: Vec<u64> = self.cell.held.keys().map(|&key| self.at(key)).collect();
        places.sort_unstable();
        for file in table.live_set().files() {
            let scanned = self.scan.is_some_and(|(id, ..)| id == file.id);
            let first = places.get(places.partition_point(|&at| at < file.base));
            if scanned || first.is_none_or(|&at| at >= file.base + file.data_len) {
                coming += i128::from(self.copied.get(&file.id).copied().unwrap_or(0));
            }
        }
        let stands = |id: u32| {
            table.live_set().files().iter().any(|file| file.id == id)
                || self.out.iter().any(|meta| meta.id == id)
        };
        self.past = self.past.filter(|&(id, _)| stands(id));
        let past = i128::from(self.past.map_or(0, |(_, live)| live));
        let to_copy = i128::from(self.scan.map_or(0, |(_, from, to)| self.live_in(from, to)));
        let room = i128::from(self.cell.room());
        let (adds, rewrites) = (budget - budget / 20, budget - budget / 100);
        let top = (budget + room.max(past) - to_copy).max(adds);
        let of = |line: i128| (line + coming - gross).min(top - gross);
        let waits = if self.waits { rewrites.min(adds + room) } else { rewrites };
        self.left = [(adds - gross + region_dead).min(rewrites - gross), of(rewrites), of(waits)];
    }

    /// The table looks, and what its lines leave is counted anew.
    fn look(&mut self) {
        let unlinking = self.out.iter().map(TierFileMeta::disk_bytes).sum();
        let used = self.cell.rig.flush.disk_bytes() + unlinking;
        self.cell.rig.table.refresh_disk_admission(TierFileBytes { used, unlinking });
        (self.disk, self.gone) = (self.on_disk(), 0);
        self.recount();
    }

    /// The setting changes to `budget` bytes between two turns.
    fn set_budget(&mut self, budget: u64) {
        self.cell.budget = budget;
        self.cell.rig.table.set_disk_budget(budget);
        self.recount();
    }

    /// One turn of the cell: a round, or a slice, a look, one read of a copy.
    fn turn(&mut self) {
        let rig = &mut self.cell.rig;
        if self.slices {
            if rig.table.demote_due() {
                rig.table.seal_slice();
            }
            let slice = rig.table.flush_slice(&mut rig.flush).expect("the slice flushes");
            rig.table.release_if_due(rig.flush.disk_bytes());
            if slice.gaps_crossed > 0 {
                self.see("a hole crossed by a slice");
            }
        } else {
            rig.turn();
        }
        self.look();
        let used = self.cell.rig.table.disk_admission_used();
        let pressure = self.cell.rig.table.compaction_pressure(used);
        let rig = &mut self.cell.rig;
        let work = rig.table.compaction_work(&rig.flush, pressure, 4 * PAGE);
        let CompactionWork::Read { file_id, addr, len } = work else { return };
        let sealed = self.cell.rig.flush.sealed();
        let meta = sealed.iter().find(|meta| meta.id == file_id).expect("a sealed file");
        let (from, to) = (meta.base.to_raw(), meta.base.to_raw() + meta.data_len);
        let bytes = data_of(&self.cell.rig.disk, &meta.path, addr.to_raw() - from, len);
        if self.scan.is_none_or(|(id, ..)| id != file_id) {
            self.scan = Some((file_id, from, to));
            let live = self.live_in(from, to);
            if self.gross() + live > self.cell.budget {
                self.past = Some((file_id, live.max(self.past.map_or(0, |(_, live)| live))));
                self.see("taken past the budget");
            }
        }
        let before = self.within(addr.to_raw(), addr.to_raw() + len);
        let applied = self.cell.rig.table.compaction_apply(file_id, addr, &bytes);
        let after = self.within(addr.to_raw(), addr.to_raw() + len);
        let sum = |records: &[(u32, u64)]| records.iter().map(|(_, len)| len).sum::<u64>();
        *self.copied.entry(file_id).or_default() += sum(&before) - sum(&after);
        if applied.file_scanned {
            self.scan = None;
        }
    }

    /// A write of `len` bytes, judged by the count of what its line leaves.
    fn write(&mut self, key: u32, len: usize) {
        let (bytes, value, asked) = (name(key), vec![b'v'; len], (len + OVERHEAD) as u64);
        let hash = self.cell.rig.hasher.hash(&bytes);
        for _ in 0..10_000 {
            let old = self.cell.held.get(&key).map(|&len| (self.at(key), (len + OVERHEAD) as u64));
            let line = usize::from(old.is_some_and(|(_, held)| asked <= held));
            let tail = self.cell.rig.table.space().tail();
            let table = &mut self.cell.rig.table;
            let done = match old {
                Some((at, held)) => {
                    let at = LogicalAddr::from_raw(at).expect("48-bit");
                    table.update(&bytes, &value, hash, at, held as usize, 0)
                }
                None => table.insert(&bytes, &value, hash),
            };
            let room = |line: usize| self.left[line];
            match done {
                Ok(_) if self.cell.rig.table.space().tail() == tail => {}
                Ok(_) => {
                    let room = room(line);
                    assert!(i128::from(asked) <= room, "LET IN PAST THE LINE: {asked} of {room}");
                    self.left = self.left.map(|left| left - i128::from(asked));
                    self.see(["a new key let in", "a rewrite let in"][line]);
                    self.dead.extend(old);
                }
                Err(OpError::DiskFull(_)) => {
                    let room = room(2 * line);
                    assert!(i128::from(asked) > room, "REFUSED WITH ROOM: {asked} of {room}");
                    self.see(["a new key refused", "a rewrite refused"][line]);
                    if line == 0 {
                        (self.left[0], self.waits) = (room.min(0), true);
                    }
                    return;
                }
                Err(OpError::OutOfMemory) => {
                    self.cell.rig.table.write_stall_target(&bytes, &value);
                    self.turn();
                    continue;
                }
                Err(other) => panic!("a write of {len} bytes: {other:?}"),
            }
            self.cell.held.insert(key, len);
            return;
        }
        panic!("no room at the tail for {len} bytes");
    }

    /// A checkpoint up to its scan of the files, or then its end: landed, or, one
    /// in four, aborted.
    fn step_landing(&mut self) {
        if !std::mem::replace(&mut self.landing, true) {
            self.cell.ckpt += 1;
            let rig = &mut self.cell.rig;
            rig.table.begin_ckpt_walk(self.cell.ckpt);
            rig.table.end_ckpt_walk();
            if !self.slices {
                rig.table.request_commit_seal(&mut rig.flush, self.cell.ckpt);
            }
            while self.cell.rig.flush.commit_seals_owed() > 0 {
                self.turn();
            }
            let rig = &mut self.cell.rig;
            rig.table.retire_scan(self.cell.ckpt, &rig.flush);
            let live_set = rig.table.live_set();
            self.scan = self.scan.filter(|&(id, ..)| !live_set.is_retiring(id));
            return;
        }
        self.landing = false;
        if self.cell.random(4) == 0 {
            self.cell.rig.table.abort_retirement();
            self.see("a landing aborted");
            return;
        }
        for id in self.cell.rig.table.commit_retirement() {
            let meta = self.cell.rig.flush.detach_sealed(id).expect("a retired file is sealed");
            self.copied.remove(&id);
            self.out.push(meta);
            self.see("a file given up");
        }
        if self.out.len() > 1 {
            self.see("two unlinks out");
        }
    }

    /// The unlink of one file that was given up is done.
    fn unlink_one(&mut self) {
        if self.out.is_empty() {
            return;
        }
        let at = self.cell.random(self.out.len());
        let meta = self.out.swap_remove(at);
        #[allow(
            clippy::disallowed_methods,
            reason = "unlink: none needed: a test's disk, whose power is never cut"
        )]
        unlink_tier_file(&self.cell.rig.disk, &meta).expect("unlinks");
        self.gone += meta.disk_bytes();
        self.see("a file unlinked");
    }

    /// One step drawn at random.
    fn step(&mut self, next: &mut u32) {
        let held = self.cell.held.len();
        match self.cell.random(100) {
            0..45 if held > 0 => {
                let at = self.cell.random(held);
                let (&key, &len) = self.cell.held.iter().nth(at).expect("in range");
                let len = if self.cell.random(8) == 0 { self.cell.random(LEN) + 1 } else { len };
                self.write(key, len);
            }
            45..65 => {
                let len = self.cell.random(LEN) + 1;
                *next += 1;
                self.write(*next, len);
            }
            65..69 if held > 0 => {
                let at = self.cell.random(held);
                let (&key, &len) = self.cell.held.iter().nth(at).expect("in range");
                self.dead.insert(self.at(key), (len + OVERHEAD) as u64);
                self.cell.delete(key);
            }
            69..90 => self.turn(),
            90..94 => self.step_landing(),
            94..98 => self.unlink_one(),
            98 => {
                let budget = self.cell.budget;
                let to = self.about * (90 + self.cell.random(20) as u64) / 100;
                self.set_budget(to);
                if to < budget && !self.out.is_empty() {
                    self.see("a budget lowered beside an unlink");
                }
            }
            _ => {}
        }
    }
}

const SEEDS: u64 = 24;

/// Whatever comes between a landing and an unlink, another landing, one that aborts,
/// a lowered budget, an unlink that is slow, each write is let in or refused as a
/// count of the files themselves says: no sum stays too high or too low.
#[test]
fn each_write_is_judged_as_a_recount_of_the_files_says() {
    let mut seen = BTreeMap::new();
    for seed in 1..=SEEDS {
        let capacity = [64 << 20, 24 * PAGE, 8 * PAGE][seed as usize % 3];
        let budget = MEM * [2, 3, 5][seed as usize / 3 % 3];
        let mut books = Books::new(budget, [250, 500][seed as usize % 2], capacity, seed);
        let mut next = 0;
        (0..2_500).for_each(|_| books.step(&mut next));
        for (what, times) in books.seen {
            *seen.entry(what).or_insert(0) += times;
        }
    }
    let all = [
        "a new key let in",
        "a new key refused",
        "a rewrite let in",
        "a rewrite refused",
        "a file given up",
        "a landing aborted",
        "two unlinks out",
        "a budget lowered beside an unlink",
        "taken past the budget",
        "a hole crossed by a slice",
    ];
    for what in all {
        assert!(seen.get(what).is_some_and(|&times| times > 5), "VACUOUS: {what}: {seen:?}");
    }
}
