//! A write that needs its old value reads the cold record again after each wait
//! for the staging's room, and nothing counts those waits. Clients that write
//! more than the staging holds take each buffer as it opens, so what ends the
//! wait is the order of the turn: its waiters are woken before the full buffer is
//! sealed, find no room and wait on, and a read that crosses the turn's end comes
//! back to an empty one.

use super::*;

const CELLS: u16 = 3;
const PEER: usize = 2;
/// A frame's write takes ten turns or so, longer than the clients fill the next.
const WRITE_NS: u64 = 10_000_000;

/// Clients that each have one write under way, of a value of `len` bytes, to
/// warm keys of their own kind.
struct Kind {
    clients: Vec<usize>,
    keys: Vec<Vec<u8>>,
    len: usize,
    next: usize,
}

impl Kind {
    fn new(rig: &mut Rig, cell: usize, count: usize, keys: usize, len: usize) -> Kind {
        let stem = format!("warm:{cell}:{len}");
        let keys = (0..keys).map(|n| owned_by(CELLS, OWNER, &stem, n)).collect();
        Kind { clients: rig.users(cell, count), keys, len, next: 0 }
    }

    fn write(&mut self, rig: &mut Rig) {
        for &client in &self.clients {
            if rig.clients[client].owed == 0 {
                assert!(rig.replies(client).iter().all(|reply| reply == OK));
                let key = &self.keys[self.next % self.keys.len()];
                rig.send(client, &[b"SET", key, &vec![b'w'; self.len]]);
                self.next += 1;
            }
        }
    }
}

/// `GETSET`s of cold keys from an origin of their own, the staging full to its
/// last bytes as each is sent, and nobody else reads the device: each ends, and
/// none reads its record more than four times.
#[test]
fn a_write_that_reads_again_after_a_wait_for_room_ends() {
    const BOUTS: usize = 6;
    const READS: u64 = 4;
    let mut again = 0;
    for seed in 0..2 {
        let leg = ExtentWindowLeg::Peer;
        let shape = BootShape { mesh: leg.mesh(), ..BootShape::default() };
        let mut harness = ExtentWindowScenario::m4_extent_window(SEED, leg).harness();
        let device = harness.stall.expect("the leg's device");
        harness.stall = Some(StallConfig { wedge_every_writes: 1, wedge_ns: WRITE_NS, ..device });
        harness.cells = CELLS;
        let mut rig = Rig::over(harness, shape, ALWAYS, b"4kb");
        let writer = rig.users(ORIGIN, 1)[0];
        let cold: Vec<_> = (0..BOUTS).map(|n| owned_by(CELLS, OWNER, "cold", n)).collect();
        for key in &cold {
            assert_eq!(rig.call(writer, &[b"SET", key, b"old"]), OK);
        }
        rig.make_cold(writer, &cold);
        rig.rng = SplitMix64::new(seed);
        let mut kinds = [
            Kind::new(&mut rig, OWNER, 512, 32, 4000),
            Kind::new(&mut rig, OWNER, 64, 32, 300),
            Kind::new(&mut rig, OWNER, 64, 32, 1),
            Kind::new(&mut rig, PEER, 16, 32, 4000),
        ];
        let mut turn = |rig: &mut Rig| {
            kinds.iter_mut().for_each(|kind| kind.write(rig));
            rig.step();
        };
        let reads = |rig: &Rig| rig.owner(|node| node.tiering_split.get()[12]);
        let full = |rig: &Rig| pump_stands_for_room(rig.node(), PEER, &cold[0]);
        for key in &cold {
            let waited = (0..STALL_STEPS).find(|_| {
                turn(&mut rig);
                full(&rig)
            });
            assert!(waited.is_some(), "VACUOUS: the staging was never full");
            let before = reads(&rig);
            rig.send(writer, &[b"GETSET", key, &[b'n'; 4000]]);
            while rig.clients[writer].owed > 0 {
                turn(&mut rig);
                let read = reads(&rig) - before;
                assert!(read <= READS, "read-again-without-end: {read} reads of one record");
            }
            assert_eq!(rig.replies(writer), [bulk(b"old")]);
            again += (reads(&rig) - before).saturating_sub(1);
        }
    }
    assert!(again > 0, "VACUOUS: no write waited for room after its read");
}
