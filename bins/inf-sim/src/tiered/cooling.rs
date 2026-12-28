//! Keys made cold ahead of the rows that stand on it, by the owning cell's
//! own lookup, and compaction kept from them while a row stands.
//!
//! A checkpoint's commit seals the tier file its walk counted on (ADR-0247
//! D3), and a sealed file half dead is compacted (ADR-0059 D1): its live
//! records, a key written once before the cut among them, move to the tail
//! and are in RAM again. So a key flushed once is not cold for good. A row
//! quiets copy-forward and pushes its keys out ([`quiet_and_cool`]), and sets
//! the namespace's ratio back behind its last step ([`set_back`]).
//!
//! The push leaves no key behind: a `SCAN` page over live filler holds
//! hundreds of cold keys, and the batching oracle would judge the filler.

use super::support::owner_cell;
use super::*;
use crate::resp::{Reply, try_parse_reply};

/// Records one batch writes, and their value: 64 KiB a batch.
const BATCH_KEYS: u64 = 32;
const VALUE_BYTES: usize = 2 << 10;
/// Batches one cell takes at most: 16 MiB, four times the namespace's window.
const BATCHES_MAX: u64 = 256;
/// Steps behind a round of batches, for MAINTAIN to demote and release.
const SETTLE_STEPS: u32 = 8;
/// Steps in a row with no slice of compaction, behind which none is under
/// way: a candidate's next slice waits for one tier read and a MAINTAIN pass.
const QUIET_STEPS: u32 = 64;

/// The quiet's compaction dead ratio, in percent: at 100 the dead-ratio arm
/// takes a file only with every byte dead.
const QUIET_DEAD_RATIO_PCT: &[u8] = b"100";

/// What every command of this module runs against.
pub(super) struct Rig<'a> {
    pub(super) node: &'a mut Node,
    pub(super) rng: &'a mut SplitMix64,
    pub(super) clock: &'a Rc<VirtualClock>,
    pub(super) disk: &'a SimDisk,
    pub(super) scenario: &'a TieredScenario,
}

impl Rig<'_> {
    fn call(&mut self, client: &mut MiniClient, argv: &[&[u8]]) -> Result<Vec<u8>, String> {
        let step = self.scenario.step_ns_max;
        let what = String::from_utf8_lossy(argv[0]);
        match client.call(self.node, self.rng, self.clock, self.disk, step, argv) {
            Ok(Some(reply)) => Ok(reply),
            Ok(None) => Err(format!("cooling: {what} was not answered")),
            Err(err) => Err(format!("cooling: {what}: {err}")),
        }
    }

    pub(super) fn expect(
        &mut self,
        client: &mut MiniClient,
        argv: &[&[u8]],
        want: &[u8],
    ) -> Result<(), String> {
        let reply = self.call(client, argv)?;
        if reply == want {
            return Ok(());
        }
        let what = String::from_utf8_lossy(argv[0]);
        Err(format!("cooling: {what} answered {}, wanted {}", preview(&reply), preview(want)))
    }

    fn steps(&mut self, count: u32) -> Result<(), String> {
        for _ in 0..count {
            self.node
                .step(self.rng, self.clock, self.disk, self.scenario.step_ns_max)
                .map_err(|err| format!("cooling: {err}"))?;
        }
        Ok(())
    }
}

/// Stops copy-forward in the namespace: no file is taken from here on, and
/// the candidate already taken, if any, is scanned to its end. The pressure
/// arm takes the widest dead ratio whatever the setting, but only under a
/// disk budget, so the namespace must have none. Returns the ratio it read,
/// for [`set_back`].
pub(super) fn quiet(rig: &mut Rig<'_>, client: &mut MiniClient) -> Result<Vec<u8>, String> {
    let reply = rig.call(client, &[b"INF.NS", b"INFO", NS_NAME])?;
    let field = |name: &[u8]| {
        ns_info_field(&reply, name)
            .ok_or_else(|| format!("cooling: INF.NS INFO has no tier block: {}", preview(&reply)))
    };
    let (ratio, budget) = (field(b"compaction-dead-ratio")?, field(b"disk-budget")?);
    if budget != b"0" {
        return Err(format!(
            "COOLING VACUOUS: the namespace's disk-budget is {}, so compaction's pressure arm \
             may give a cold key back to RAM",
            String::from_utf8_lossy(&budget)
        ));
    }
    set_back(rig, client, QUIET_DEAD_RATIO_PCT)?;
    let (mut slices, mut steady) = (compact_slices(rig)?, 0);
    for _ in 0..STALL_STEPS {
        rig.steps(1)?;
        let now = compact_slices(rig)?;
        steady = if now == slices { steady + 1 } else { 0 };
        slices = now;
        if steady == QUIET_STEPS {
            return Ok(ratio);
        }
    }
    Err(format!("COOLING VACUOUS: compaction runs {STALL_STEPS} steps after its last candidate"))
}

/// Sets the namespace's compaction dead ratio to `ratio`, in percent.
pub(super) fn set_back(
    rig: &mut Rig<'_>,
    client: &mut MiniClient,
    ratio: &[u8],
) -> Result<(), String> {
    let set: &[&[u8]] = &[b"INF.NS", b"SET", NS_NAME, b"COMPACTION-DEAD-RATIO", ratio];
    rig.expect(client, set, b"+OK\r\n")
}

/// `field`'s value in an `INF.NS INFO` reply, an array of field and value
/// bulks.
fn ns_info_field(reply: &[u8], field: &[u8]) -> Option<Vec<u8>> {
    let Ok(Reply::Array(items)) = try_parse_reply(reply) else {
        return None;
    };
    items.chunks_exact(2).find_map(|pair| match pair {
        [Reply::Bulk(name), Reply::Bulk(value)] if name == field => Some(value.clone()),
        _ => None,
    })
}

/// What `read` finds in the namespace's table on `cell`.
fn on_table<T>(
    node: &Node,
    cell: usize,
    read: impl FnOnce(&inf_store::TieredTable) -> T,
) -> Result<T, String> {
    let ks = node.plane(cell).keyspace();
    let table = ks.ns_get(NS_NAME).and_then(|spec| ks.tiered_store(spec.id));
    table.map(read).ok_or_else(|| "cooling: the namespace has no table".to_owned())
}

/// The compaction slices every cell has applied to the namespace.
fn compact_slices(rig: &Rig<'_>) -> Result<u64, String> {
    (0..usize::from(rig.scenario.cells))
        .map(|cell| on_table(rig.node, cell, |table| table.space().counters().compact_slices))
        .sum()
}

/// What [`quiet_and_cool`] leaves its row: the ratio to set back, and the
/// commands it sent.
pub(super) struct Cooled {
    pub(super) ratio: Vec<u8>,
    pub(super) commands: u64,
}

/// Compaction quiet, then every key of `keys` cold: each stays so until the
/// row writes it or sets the ratio back.
pub(super) fn quiet_and_cool(
    rig: &mut Rig<'_>,
    client: &mut MiniClient,
    row: &str,
    keys: &[&[u8]],
) -> Result<Cooled, String> {
    let ratio = quiet(rig, client)?;
    let commands = cool(rig, row, keys)?;
    Ok(Cooled { ratio, commands })
}

/// The bytes of the namespace's live records on `cell`.
pub(super) fn live_bytes(node: &Node, cell: usize) -> Result<u64, String> {
    on_table(node, cell, |table| {
        let space = table.space().report();
        space.allocated_bytes - space.dead_bytes
    })
}

/// Whether `key` has no record in RAM on the cell that owns it.
pub(super) fn is_cold(node: &Node, cells: u16, key: &[u8]) -> Result<bool, String> {
    Ok(!cold_slots(node, cells, key)?.is_empty())
}

/// The tier addresses the index offers a reader of `key`, in the order it
/// probes them; none while the key has a record in RAM.
pub(super) fn cold_slots(
    node: &Node,
    cells: u16,
    key: &[u8],
) -> Result<Vec<inf_store::LogicalAddr>, String> {
    match offered(node, cells, key)? {
        (_, true) => Ok(Vec::new()),
        (slots, false) if slots.is_empty() => Err(format!("cooling: {} is lost", preview(key))),
        (slots, false) => Ok(slots),
    }
}

/// The cold slots a write of `key`, which has no record, reads before it lands:
/// records of other keys that the index cannot tell from it.
pub(super) fn strangers(
    node: &Node,
    cells: u16,
    key: &[u8],
) -> Result<Vec<inf_store::LogicalAddr>, String> {
    offered(node, cells, key).map(|(slots, _)| slots)
}

/// Each cold slot the index offers a reader of `key`, in its order, and whether
/// the key has a record in RAM.
fn offered(
    node: &Node,
    cells: u16,
    key: &[u8],
) -> Result<(Vec<inf_store::LogicalAddr>, bool), String> {
    on_table(node, owner_cell(cells, key), |table| {
        let mut slots = Vec::new();
        // Bound: the slots of one filter in one probe chain.
        loop {
            match table.lookup(key, table.hash_key(key), &slots) {
                inf_store::TieredLookup::Cold(at) => slots.push(at),
                inf_store::TieredLookup::Ram(_) => return (slots, true),
                inf_store::TieredLookup::Miss => return (slots, false),
            }
        }
    })
}

/// A hashtag whose slot is `cell`'s: a key under it is that cell's.
pub(super) fn cell_tag(cells: u16, cell: usize) -> String {
    (0u32..)
        .map(|at| format!("{{cool-{at}}}"))
        .find(|tag| owner_cell(cells, tag.as_bytes()) == cell)
        .expect("each cell owns slots")
}

/// Pushes every key of `keys` out of RAM on the cell that owns it, and
/// answers the commands sent. Records of 2 KiB, each deleted as it lands:
/// they fill the tail, and none is a live key behind the call.
pub(super) fn cool(rig: &mut Rig<'_>, row: &str, keys: &[&[u8]]) -> Result<u64, String> {
    let cells = rig.scenario.cells;
    let mut fillers = Vec::new();
    for cell in 0..usize::from(cells) {
        let mut client = MiniClient::connect(rig.node, cell);
        rig.expect(&mut client, &[b"INF.NS", b"USE", NS_NAME], b"+OK\r\n")?;
        fillers.push((client, cell_tag(cells, cell)));
    }
    let mut commands = 0;
    for batch in 0..BATCHES_MAX {
        let mut warm = BTreeSet::new();
        for key in keys {
            if !is_cold(rig.node, cells, key)? {
                warm.insert(owner_cell(cells, key));
            }
        }
        if warm.is_empty() {
            return Ok(commands);
        }
        for cell in warm {
            let (client, tag) = &mut fillers[cell];
            for at in 0..BATCH_KEYS {
                let ordinal = batch * BATCH_KEYS + at;
                let key = format!("{tag}:{row}:{ordinal}").into_bytes();
                let value = value_bytes(b'w', 996, ordinal, VALUE_BYTES);
                rig.expect(client, &[b"SET", &key, &value], b"+OK\r\n")?;
                rig.expect(client, &[b"DEL", &key], b":1\r\n")?;
                commands += 2;
            }
        }
        rig.steps(SETTLE_STEPS)?;
    }
    Err(format!("COOLING VACUOUS: {BATCHES_MAX} batches a cell left a key in RAM"))
}
