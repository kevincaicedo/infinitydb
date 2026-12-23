//! Phase 6e: the `SCAN` batching oracle's own pages, on every seed.
//!
//! The oracle judges a page by the tier reads its cell's device took, and
//! sets it aside when another reader was there (ADR-0208 D2). How many cold
//! keys a page of the other phases holds is what their seed left cold, a few
//! under the oracle's floor as a rule, and whether a file is compacted beside
//! one is its commits' timing. So the phase makes both: keys cold and apart,
//! walked once in a quiet namespace, by commands slow to arrive, and once
//! beside compaction. Each walk names every key, and one that gave the oracle
//! no page of its kind is VACUOUS: no other phase's keys can blind it unseen.

use super::cooling::{self, Rig};
use super::support::walk_cells;
use super::*;
use crate::limits::{SCAN_ORACLE_READS_MIN, SCAN_PAGE_SLOTS};

/// The phase's keys on each cell, all live and cold in both walks.
const KEYS: u64 = 40;
/// The least records behind each key, deleted as they land: with them two
/// keys stand further apart than a tier read's frame, so no read serves two.
const GAP_RECORDS_MIN: u64 = 3;
/// A gap record's value, inline: under the namespace's blob threshold.
const GAP_BYTES: usize = 3_500;
const KEY_BYTES: usize = 1 << 10;

const _: () =
    assert!(KEYS >= 2 * SCAN_ORACLE_READS_MIN, "one page's reads pass the oracle's floor");
const _: () = assert!(GAP_BYTES < BLOB_THRESHOLD_BYTES, "a gap lies between two keys inline");

pub(super) fn phase_6e(
    rig: &mut Rig<'_>,
    audit: &mut MiniClient,
    report: &mut TieredNodeReport,
) -> Result<(), String> {
    let cells = rig.scenario.cells;
    let ratio = cooling::quiet(rig, audit)?;
    let mut keys = Vec::new();
    for cell in 0..usize::from(cells) {
        // The gaps outweigh the cell's live bytes, so a file that holds them is
        // half dead whatever else it holds: compaction's to take.
        let live = cooling::live_bytes(rig.node, cell)?;
        let mut gaps = GAP_RECORDS_MIN.max(1 + live.div_ceil(KEYS * GAP_BYTES as u64));
        // Canary: the keys stand side by side, and a page's few reads serve them all.
        if cfg!(inf_canary_scan_row_no_gaps) {
            gaps = 0;
        }
        keys.extend(write_apart(rig, audit, &cooling::cell_tag(cells, cell), gaps)?);
    }
    let names: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    report.commands_done += 2 * names.len() as u64 + cooling::cool(rig, "6e", &names)?;

    // Each command is held longer than its page has slots, so more steps pass
    // from its send than its page can take reads: no verdict may count them.
    let (judged, slow) = (report.scan_pages_judged, report.scan_pages_slow);
    walk(rig, report, &names, SCAN_PAGE_SLOTS)?;
    let (judged, slow) = (report.scan_pages_judged - judged, report.scan_pages_slow - slow);
    let violating = report.scan_pages_violating > 0;
    if judged < u64::from(cells) || (slow < u64::from(cells) && !violating) {
        return Err(format!(
            "SCAN ORACLE VACUOUS (scan-oracle-vacuous): it judged {judged} pages, {slow} of them \
             slower than their reads, of a walk over {KEYS} cold keys a cell, wanted one a cell"
        ));
    }

    // The gaps are the files' dead bytes, so once a commit has sealed them and
    // the ratio is back compaction reads them, on both cells.
    rig.expect(audit, &[b"INF.CKPT", b"WAIT"], b"+OK\r\n")?;
    cooling::set_back(rig, audit, &ratio)?;
    let aside = report.scan_pages_set_aside;
    walk(rig, report, &names, 0)?;
    if report.scan_pages_set_aside == aside {
        return Err("SCAN ORACLE VACUOUS (scan-oracle-vacuous): it set no page aside in a walk \
                    beside compaction"
            .into());
    }

    for cell_keys in names.chunks(KEYS as usize) {
        let del: Vec<&[u8]> =
            [b"DEL".as_slice()].into_iter().chain(cell_keys.iter().copied()).collect();
        rig.expect(audit, &del, format!(":{KEYS}\r\n").as_bytes())?;
    }
    Ok(())
}

/// Writes the phase's keys of one hashtag, each with its gap behind it.
fn write_apart(
    rig: &mut Rig<'_>,
    client: &mut MiniClient,
    tag: &str,
    gaps: u64,
) -> Result<Vec<Vec<u8>>, String> {
    let mut keys = Vec::new();
    for at in 0..KEYS {
        let names: Vec<Vec<u8>> =
            (0..gaps).map(|gap| format!("{tag}:gap:{at}:{gap}").into_bytes()).collect();
        let key = format!("{tag}:scan:{at}").into_bytes();
        let value = value_bytes(b'x', 995, at, KEY_BYTES);
        let gap = value_bytes(b'x', 995, KEYS + at, GAP_BYTES);
        let mut set: Vec<&[u8]> = vec![b"MSET", &key, &value];
        let mut del: Vec<&[u8]> = vec![b"DEL"];
        for name in &names {
            set.extend([name.as_slice(), &gap]);
            del.push(name);
        }
        rig.expect(client, &set, b"+OK\r\n")?;
        if gaps > 0 {
            rig.expect(client, &del, format!(":{gaps}\r\n").as_bytes())?;
        }
        keys.push(key);
    }
    Ok(keys)
}

/// One walk of the namespace on every cell, which names each of `keys`.
fn walk(
    rig: &mut Rig<'_>,
    report: &mut TieredNodeReport,
    keys: &[&[u8]],
    held_steps: u64,
) -> Result<(), String> {
    let Rig { node, rng, clock, disk, scenario } = rig;
    let named: BTreeSet<Vec<u8>> =
        walk_cells(node, rng, clock, disk, scenario, report, held_steps)?.into_iter().collect();
    match keys.iter().find(|key| !named.contains(**key)) {
        None => Ok(()),
        Some(key) => Err(format!("SCAN VIOLATION: phase 6e's walk did not name {}", preview(key))),
    }
}
