//! Keys made cold ahead of the rows that stand on it, by the owning cell's
//! own lookup.
//!
//! A checkpoint's commit seals the tier file its walk counted on (ADR-0247
//! D3), and a sealed file mostly dead is compacted: its few live keys, those
//! written once before the cut, move to the tail and are in RAM again. So a
//! key flushed once is not cold for good, and a head past the tail it had
//! does not say it is: the lookup does. Filler on the owning cell pushes the
//! key out, and lies live in the file it lands in, which is not compacted.

use super::support::{owner_cell, value_bytes};
use super::*;

/// Keys one batch writes, each new, and their value: 64 KiB a batch.
const BATCH_KEYS: u64 = 32;
const VALUE_BYTES: usize = 2 << 10;
/// Batches one cell takes at most: 16 MiB, four times the namespace's window.
const BATCHES_MAX: u64 = 256;
/// Steps behind a round of batches, for MAINTAIN to demote and release.
const SETTLE_STEPS: u32 = 8;

/// Whether `key` is cold on the cell that owns it.
fn cold(node: &Node, cells: u16, key: &[u8]) -> Result<bool, String> {
    let ks = node.plane(owner_cell(cells, key)).keyspace();
    let table = ks.ns_get(NS_NAME).and_then(|spec| ks.tiered_store(spec.id));
    let table = table.ok_or("cooling: the namespace has no table")?;
    match table.lookup(key, table.hash_key(key), &[]) {
        inf_store::TieredLookup::Cold(_) => Ok(true),
        inf_store::TieredLookup::Ram(_) => Ok(false),
        inf_store::TieredLookup::Miss => Err(format!("cooling: {} is lost", preview(key))),
    }
}

/// Fills until every key of `keys` is cold at once. Answers the filler keys
/// written, all live.
pub(super) fn cool(
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &SimDisk,
    scenario: &TieredScenario,
    keys: &[&[u8]],
) -> Result<u64, String> {
    let step = scenario.step_ns_max;
    // The filler's hashtags: each one's slot is its cell's.
    let tag = |cell: usize| {
        (0u32..)
            .map(|at| format!("{{cool-{at}}}"))
            .find(|tag| owner_cell(scenario.cells, tag.as_bytes()) == cell)
            .expect("each cell owns slots")
    };
    let mut fillers = Vec::new();
    for cell in 0..usize::from(scenario.cells) {
        let mut client = MiniClient::connect(node, cell);
        let used = client.call(node, rng, clock, disk, step, &[b"INF.NS", b"USE", NS_NAME]);
        if !matches!(&used, Ok(Some(reply)) if reply == b"+OK\r\n") {
            return Err(format!("cooling cell {cell}: USE answered {used:?}"));
        }
        fillers.push((client, tag(cell)));
    }
    let mut written = 0;
    for batch in 0..BATCHES_MAX {
        let mut warm = BTreeSet::new();
        for key in keys {
            if !cold(node, scenario.cells, key)? {
                warm.insert(owner_cell(scenario.cells, key));
            }
        }
        if warm.is_empty() {
            return Ok(written);
        }
        for cell in warm {
            let (client, tag) = &mut fillers[cell];
            for at in 0..BATCH_KEYS {
                let ordinal = batch * BATCH_KEYS + at;
                let key = format!("{tag}:{ordinal}").into_bytes();
                let value = value_bytes(b'w', 996, ordinal, VALUE_BYTES);
                let set: &[&[u8]] = &[b"SET", &key, &value];
                match client.call(node, rng, clock, disk, step, set) {
                    Ok(Some(reply)) if reply == b"+OK\r\n" => written += 1,
                    other => return Err(format!("cooling cell {cell}: SET answered {other:?}")),
                }
            }
        }
        for _ in 0..SETTLE_STEPS {
            node.step(rng, clock, disk, step).map_err(|err| format!("cooling: {err}"))?;
        }
    }
    Err(format!("COOLING VACUOUS: {BATCHES_MAX} batches a cell left a key in RAM"))
}
