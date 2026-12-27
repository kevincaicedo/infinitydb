//! The measure's read chain on a cell (ADR-0058 A1.4): a chunk that will not
//! read back is asked for eight times and no more, a queue that takes no read is
//! none of those, and a cell whose files are counted reads nothing. Each test
//! runs the cell's own MAINTAIN step and chain over a simulated disk and stands
//! in the driver's place.

use std::cell::Cell;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use inf_foundation::bounded::CapCensus;
use inf_log::{TierFlushConfig, TierNames};
use inf_runtime::{ColdReads, LifetimeId, ReadClass, TierFileId};
use inf_store::{
    AddressSpaceConfig, DemotionConfig, InstanceIssuer, MeasureStats, recover_tiered_ns,
};

use super::tiered_identity_tests::{BLOB_THRESHOLD, Landed, NS, Rig};
use super::*;
use crate::durable::DurableCell;
use crate::tier_cell::{CompactRead, TaskRoom, TierScan};

/// How often a chunk is asked for (ADR-0058 A1.4).
const ASKS: usize = 8;

/// A cell after a crash, by an image that says of its one tier file no more than
/// its length: each fourth record of it is dead, and no byte is counted so.
struct Crashed {
    rig: Rig,
    cold: ColdReads,
}

impl Crashed {
    fn new() -> Crashed {
        let rig = Rig::new(BLOB_THRESHOLD);
        (0..24u8).for_each(|n| rig.ok(&[b"SET", &[b'k', n], &[n; 2_000]]));
        rig.flush();
        let mut slots = Vec::new();
        rig.table(|table| table.scan_slots(0, usize::MAX, |hash, addr| slots.push((hash, addr))));
        let shared = &rig.plane.shared;
        let cold = {
            let mut tier = shared.tier.borrow_mut();
            let tier = tier.as_mut().expect("tier state");
            let end = rig.table(|table| table.space().flushed());
            tier.nth_mut(0).flush.request_commit_seal(end);
            tier.flush_sealed(&mut shared.store.borrow_mut());
            let owner = tier.nth_mut(0);
            let files: Vec<u32> = (0..owner.flush.next_file_id()).collect();
            let demote = DemotionConfig::for_budget(4 << 20, 4 << 10);
            let config = TierFlushConfig {
                shard_dir: owner.dir.clone(),
                cell: 0,
                ns: NS,
                mode: inf_log::TierIoMode::Buffered,
                file_capacity: 1 << 30,
                slice_bytes: 64 << 10,
                record_len_max: demote.record_len_max().bytes(),
            };
            let mut recovered = recover_tiered_ns(
                rig.disk.clone(),
                &TierNames { ns: NS, files },
                1,
                config,
                AddressSpaceConfig {
                    reserve_bytes: demote.ring_reserve_bytes().expect("a valid budget"),
                    page_bytes: 4 << 10,
                    life_origin: LogicalAddr::ZERO,
                },
                demote,
                slots.len(),
                shared.store.borrow().hasher(),
                &CapCensus::new(CellId(0)).0,
                &mut InstanceIssuer::new(),
            )
            .expect("the files recover");
            slots.sort_by_key(|&(_, addr)| addr);
            for (_, &(hash, addr)) in (0..).zip(&slots).filter(|(at, _)| at % 4 > 0) {
                assert!(recovered.table.replay_ref(hash, addr), "{addr:?} lies in a file");
            }
            recovered.replay.end_of_replay(&recovered.table);
            let over = recovered.replay.hand_over(&mut recovered.table).expect("nothing in RAM");
            shared.store.borrow_mut().install_recovered_tiered(NS, recovered.table);
            owner.adopt(over.handed.flush, over.handed.handles);
            tier.cold.clone().expect("an engine")
        };
        let crashed = Crashed { rig, cold };
        let (files, bytes) = crashed.low();
        assert!(files == 1 && bytes > 20_000, "VACUOUS: {files} files of {bytes} bytes are low");
        crashed
    }

    fn low(&self) -> (usize, u64) {
        self.rig.table(|table| table.live_set().low_files())
    }

    /// What `INFO` tells of the cell.
    fn measures(&self) -> MeasureStats {
        self.rig.plane.shared.store.borrow().tiering_measures()
    }

    /// The read one MAINTAIN step asks for.
    fn asks(&self) -> Option<CompactRead> {
        let shared = &self.rig.plane.shared;
        let waits = Cell::new(0);
        let mut room = TaskRoom::new(1, &waits);
        let pass = {
            let mut tier = shared.tier.borrow_mut();
            let mut ks = shared.store.borrow_mut();
            let tier = tier.as_mut().expect("tier state");
            let durable = None::<&DurableCell<inf_log::fs::sim::SimDisk>>;
            tier.maintain_pass(&mut ks, durable, false, 0, &mut room)
        };
        pass.reads.into_iter().next()
    }

    /// One MAINTAIN step and the chain it asks for, whose reads come as `landed`
    /// says. Whose the turn was, and its reads.
    fn turn(&self, landed: Landed) -> Option<(TierScan, usize)> {
        let shared = &self.rig.plane.shared;
        let read = self.asks()?;
        let scan = read.scan;
        let mut chain = pin!(crate::plane::pumps::compact_pump(Rc::clone(shared), read));
        let mut cx = Context::from_waker(Waker::noop());
        let mut reads = 0;
        while chain.as_mut().poll(&mut cx) == Poll::Pending {
            let mut ops = Vec::new();
            self.cold.drain(|op| ops.push(op));
            assert_eq!(ops.len(), 1, "a chain waits on one read");
            self.rig.land(&self.cold, ops.pop().expect("one read"), landed);
            reads += 1;
        }
        Some((scan, reads))
    }

    /// Turns until none asks for a read, and the reads they made: the file is
    /// counted.
    fn counts_its_file(&self) -> usize {
        let turn = || self.turn(Landed::Whole);
        let reads = std::iter::from_fn(turn).take(64).map(|(scan, reads)| {
            assert_eq!(scan, TierScan::Measure, "a quarter dead: compaction leaves it");
            reads
        });
        let reads = reads.sum();
        assert_eq!((self.low(), turn()), ((0, 0), None));
        reads
    }

    /// The table at its disk budget, and what the picker's next turn answers.
    fn turns_with_nothing_left(&self) -> u64 {
        self.rig.table(|table| {
            table.set_disk_budget(1);
            table.compact_idle_pressure()
        })
    }
}

/// A chunk that the device fails, or whose frame fails its check, is asked for
/// eight times, one a turn, and then no more. The file is passed over, so a
/// table under pressure hears that nothing is left and does not wait for a count
/// that never comes.
#[test]
fn a_chunk_that_never_reads_back_ends_its_files_measure() {
    for bad in [Landed::Spoiled, Landed::Failed] {
        let cell = Crashed::new();
        for ask in 0..ASKS {
            assert_eq!(cell.measures().passed, 0, "given up after {ask}");
            assert_eq!(cell.turn(bad), Some((TierScan::Measure, 1)), "ask {ask}");
        }
        assert_eq!(cell.turn(bad), None, "FOR EVER: a chunk is asked for again");
        assert_eq!((cell.measures().passed, cell.low().0), (1, 1));
        let before = cell.turns_with_nothing_left();
        assert_eq!(cell.turn(bad), None);
        assert_eq!(cell.turns_with_nothing_left(), before + 1, "WAITS for a file passed over");
    }
}

/// A queue that takes no read says nothing about the file: however often the
/// chain ends at it, the file is counted once the queue has room.
#[test]
fn a_queue_kept_full_passes_no_file_over() {
    let cell = Crashed::new();
    let mut held = Vec::new();
    let key = inf_runtime::PinKey::new(LifetimeId::new(0), TierFileId::new(0));
    while let Ok(wait) = cell.cold.enqueue(-1, key, 0, 4 << 10, ReadClass::Maintain, 0) {
        held.push(wait);
    }
    let refused = cell.cold.counters().queue_full;
    for _ in 0..3 * ASKS {
        let turn = cell.turn(Landed::Whole);
        assert_eq!(cell.measures().passed, 0, "REFUSED: a full queue counts as a bad read");
        assert_eq!(turn, Some((TierScan::Measure, 0)), "VACUOUS: a read went out");
    }
    assert_eq!(cell.cold.counters().queue_full, refused + 3 * ASKS as u64);
    drop(held);
    cell.cold.drain(|_| panic!("nobody waits for the reads that were queued"));
    assert!(cell.counts_its_file() > 0);
    assert_eq!(cell.measures().passed, 0);
}

/// The file is counted by one read of each byte, and then the cell reads
/// nothing for it.
#[test]
fn a_cell_whose_files_are_counted_reads_nothing() {
    let cell = Crashed::new();
    let (_, unknown) = cell.low();
    let reads = cell.counts_its_file();
    let stats = MeasureStats { bytes: unknown, disagreed: 0, passed: 0 };
    assert_eq!(cell.measures(), stats, "each byte once, in {reads} reads");
    assert_eq!(
        (0..16).find_map(|_| cell.turn(Landed::Whole)),
        None,
        "AGAIN: the file is read again"
    );
    let dead = cell.rig.table(|table| table.live_set().files()[0].dead_bytes);
    assert!(dead > 7 * 2_000, "each fourth of 26 records: {dead} bytes");
}

/// Bytes that are no record of the file set no count, and the cell tells of it:
/// it is the one sign that an index and its files are apart.
#[test]
fn a_scan_that_met_no_record_is_told() {
    let cell = Crashed::new();
    let read = cell.asks().expect("the file is low");
    let low = cell.low();
    let applied = cell.rig.table(|table| table.measure_apply(read.file_id, read.addr, &[0xFF; 64]));
    assert!(applied.file_scanned && applied.consumed == 0, "{applied:?}");
    assert_eq!(cell.measures(), MeasureStats { bytes: 0, disagreed: 1, passed: 1 });
    assert_eq!(cell.low(), low, "the floor stands");
}
