//! The hashes of its keys that a write's durability adds, on its key's own
//! cell and across the fabric. A `SET` adds none: its execution's pair serves
//! its post-image. Another write adds one a key for the post-image, one where
//! admission reads the current image, and one where a document's log form is
//! chosen; a refused one stages nothing and pays for admission alone.

use inf_foundation::keys_hashed;

use super::park::Quiet;
use super::{DurableScenario, MiniClient};

/// One write, after `seed`, and the hashes its durability adds.
struct Write {
    seed: &'static [&'static [u8]],
    run: &'static [&'static [u8]],
    added: u64,
}

const WRITES: [Write; 7] = [
    Write { seed: &[], run: &[b"SET", b"{h}k", b"v"], added: 0 },
    Write { seed: &[b"SET", b"{h}n", b"1"], run: &[b"INCR", b"{h}n"], added: 2 },
    // Refused.
    Write { seed: &[b"SET", b"{h}w", b"word"], run: &[b"INCR", b"{h}w"], added: 1 },
    Write { seed: &[], run: &[b"MSET", b"{h}a", b"1", b"{h}b", b"2", b"{h}c", b"3"], added: 3 },
    Write { seed: &[], run: &[b"JSON.SET", b"{h}d", b"$", b"{\"n\":1}"], added: 3 },
    Write {
        seed: &[b"JSON.SET", b"{h}e", b"$", b"{\"n\":1}"],
        run: &[b"JSON.NUMINCRBY", b"{h}e", b"$.n", b"1"],
        added: 2,
    },
    Write { seed: &[b"SET", b"{h}x", b"v"], run: &[b"DEL", b"{h}x"], added: 1 },
];

/// The hashes made from `write`'s send to its reply, its keys seeded first.
fn hashes(quiet: &mut Quiet, client: &mut MiniClient, write: &Write) -> u64 {
    if !write.seed.is_empty() {
        let seeded = quiet.call(client, write.seed, "the seed");
        assert_eq!(seeded, b"+OK\r\n", "the seed is refused");
    }
    let before = keys_hashed();
    quiet.call(client, write.run, "the write");
    keys_hashed() - before
}

#[test]
fn a_sets_durability_adds_no_hash_and_no_writes_adds_an_unused_one() {
    let mut quiet = Quiet::boot(2, DurableScenario::SPIN_ITERS, 0);
    let mut unequal = Vec::new();
    for cell in 0..2 {
        let mut clients = [&b"kept"[..], b"held"].map(|name| {
            let mut client = MiniClient::connect(&mut quiet.node, cell);
            if cell == 0 {
                let durable: &[&[u8]] =
                    &[b"INF.NS", b"CREATE", name, b"MODE", b"durable", b"FSYNC", b"everysec"];
                let memory: &[&[u8]] = &[b"INF.NS", b"CREATE", name, b"MODE", b"memory"];
                let create = if name == b"kept" { durable } else { memory };
                assert_eq!(quiet.call(&mut client, create, "CREATE"), b"+OK\r\n");
            }
            let named = quiet.call(&mut client, &[b"INF.NS", b"USE", name], "USE");
            assert_eq!(named, b"+OK\r\n");
            client
        });
        for write in &WRITES {
            let [durable, memory] =
                clients.each_mut().map(|client| hashes(&mut quiet, client, write));
            if durable != memory + write.added {
                let name = String::from_utf8_lossy(write.run[0]);
                unequal.push(format!(
                    "client of cell {cell}: {name}: {durable} durable, {memory} in memory, not \
                     {} more",
                    write.added
                ));
            }
        }
    }
    assert!(unequal.is_empty(), "write-hashes: {unequal:#?}");
}
