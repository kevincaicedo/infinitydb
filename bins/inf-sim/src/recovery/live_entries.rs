//! The dead bytes of every tier file against the bytes themselves (ADR-0058
//! D4 and A1; ADR-0247 A1): after each boot, and between the turns of a life.
//! The records that a file's slots name are read from the disk and their lengths
//! summed; the counters have no part in it. The pipeline files on between a
//! file's entry and its commit's seal, so a named file may be longer than its
//! entry: the bytes past the entry are dead at the boot, since no ref of the
//! image names one.

use std::collections::BTreeMap;

use inf_foundation::hash64;
use inf_log::TierFlush;
use inf_log::flush::TierFileMeta;
use inf_log::fs::sim::SimDisk;
use inf_store::{FileLiveSet, TieredTable};

use super::{Life, RecoveryReport, read_cold};
use crate::driver::Clause;
use crate::unit::NamedTier;

/// What a walk wrote of one tier file in its image's 0x04 section.
#[derive(Copy, Clone, Debug)]
pub(super) struct WrittenEntry {
    pub(super) data_len: u64,
    pub(super) dead_bytes: u64,
}

/// The published image's entries, by file id.
pub(super) type WrittenEntries = BTreeMap<u32, WrittenEntry>;

/// What the slots of one file name: how many, and the bytes of their records.
#[derive(Copy, Clone, Default, Debug)]
struct Named {
    slots: u64,
    bytes: u64,
}

/// The slots of the index by the sealed file that holds their record, and the
/// watermark of the walk that listed them.
struct SlotTruth {
    watermark: u64,
    files: BTreeMap<u32, Named>,
    /// Slots below the watermark that lie in no sealed file.
    outside: Vec<u64>,
}

/// Enumerates the index through a pinned walk (every slot below the walk's
/// watermark emits as a ref) and reads the length of each record it names. A
/// ticket's winner is imaged by the walk even below its watermark (ADR-0093
/// A12), so the refs never name it: its bytes are live where it lies.
fn slot_truth(
    table: &mut TieredTable,
    (disk, flush): (&SimDisk, &TierFlush<SimDisk>),
    walk_id: u64,
) -> SlotTruth {
    let catalogue = flush.sealed();
    let of = |addr: u64| {
        let holds =
            |f: &&TierFileMeta| addr >= f.base.to_raw() && addr < f.base.to_raw() + f.data_len;
        catalogue.iter().find(holds).map(|f| f.id)
    };
    let len = |addr: u64| {
        let head = read_cold(disk, flush, addr, TieredTable::RECORD_HEADER_LEN);
        head.map_or(0, |h| TieredTable::record_len_from_header(&h) as u64)
    };
    let watermark = table.begin_ckpt_walk(walk_id).to_raw();
    let mut truth = SlotTruth { watermark, files: BTreeMap::new(), outside: Vec::new() };
    let mut cursor = 0u64;
    loop {
        let mut refs: Vec<u64> = Vec::new();
        cursor = table.ckpt_walk_slice(cursor, 256, |_, addr| refs.push(addr.to_raw()), |_| {});
        for addr in refs {
            let Some(id) = of(addr) else {
                truth.outside.push(addr);
                continue;
            };
            let named = truth.files.entry(id).or_default();
            named.slots += 1;
            named.bytes += len(addr);
        }
        if cursor == 0 {
            break;
        }
    }
    // In a namespace that demoted, the rebuild tickets two distinct keys with one
    // hash (ADR-0174 D3) and the winner can lie in a boot file.
    let mut winners: Vec<u64> = table.shadow_tickets().map(|t| t.winner.to_raw()).collect();
    winners.sort_unstable();
    winners.dedup();
    for addr in winners.into_iter().filter(|addr| *addr < watermark) {
        if let Some(id) = of(addr) {
            truth.files.entry(id).or_default().bytes += len(addr);
        }
    }
    table.end_ckpt_walk();
    truth
}

/// The M4-S14 post-recovery consistency oracle. A recovered file's slot count
/// must equal the slots that name it, and its dead bytes lie between what its
/// entry in the published image gives and what the records its slots name leave
/// (ADR-0247 A1), at the latter where the count is called exact (ADR-0058 A1.3).
/// A file a demoting boot sealed (ADR-0174 D5) answers by bytes: byte-exact, its
/// live bytes equal to the lengths of the records its slots name. A boot that
/// wrote no tier file walks from the manifested watermark; one that demoted, from
/// at or above it.
pub(super) fn check_live_set(
    table: &mut TieredTable,
    tier: &NamedTier,
    (disk, flush): (&SimDisk, &TierFlush<SimDisk>),
    walk_id: u64,
    entries: &WrittenEntries,
    report: &mut RecoveryReport,
    life_index: u64,
) {
    let boot_files = flush.sealed().iter().any(|f| tier.files.iter().all(|m| m.id != f.id));
    let truth = slot_truth(table, (disk, flush), walk_id);
    let w = truth.watermark;
    // The origin is the named files' greatest end (ADR-0247 D4.4).
    let origin = tier.end();
    if (!boot_files && w != origin) || w < origin {
        report.violations.push(
            Clause::here(),
            format!(
                "life {life_index}: new life walks from {w}, the named files end at {origin} \
                 (boot files: {boot_files})"
            ),
        );
    }
    for addr in &truth.outside {
        report.violations.push(
            Clause::here(),
            format!("life {life_index}: slot {addr} outside every catalogue file"),
        );
    }
    for f in table.live_set().files() {
        let named = truth.files.get(&f.id).copied().unwrap_or_default();
        check_file(f, named, entries, report, life_index);
    }
}

/// One live-set file against the slots that name it (see [`check_live_set`]).
fn check_file(
    f: &FileLiveSet,
    named: Named,
    entries: &WrittenEntries,
    report: &mut RecoveryReport,
    life_index: u64,
) {
    if f.dead_bytes > f.data_len {
        report.violations.push(
            Clause::here(),
            format!(
                "life {life_index}: file {} dead {} exceeds its {} bytes",
                f.id, f.dead_bytes, f.data_len
            ),
        );
    }
    let entry = entries.get(&f.id).copied().filter(|_| f.recovered);
    for breach in [miscount(f, named), lost(f, entry)].into_iter().flatten() {
        report.violations.push(Clause::here(), format!("life {life_index}: {breach}"));
    }
    if f.recovered {
        let longer = past_entry(f, entry).is_some_and(|past| past > 0);
        report.longer_files_restored += u64::from(longer);
        report.exact_files_restored += u64::from(f.is_byte_exact() && !f.is_dead());
    } else {
        report.boot_files_censused += 1;
    }
    report.trace_hash = hash64(
        &[u64::from(f.id).to_le_bytes(), f.live_count.to_le_bytes(), f.dead_bytes.to_le_bytes()]
            .concat(),
        report.trace_hash,
    );
}

/// The counters of a running node's sealed files, with no walk out: a file whose
/// range the walk's watermark cuts is judged once it is flushed whole.
pub(super) fn audit_counts(
    life: &mut Life,
    disk: &SimDisk,
    when: &str,
    report: &mut RecoveryReport,
) {
    // Under the id of the last walk, so no stamp of a slot that goes next moves.
    let walk_id = life.table.walk_ckpt_id().unwrap_or(0);
    let truth = slot_truth(&mut life.table, (disk, &life.flush), walk_id);
    let sealed = |f: &&FileLiveSet| life.flush.sealed().iter().any(|meta| meta.id == f.id);
    for f in life.table.live_set().files().iter().filter(sealed) {
        if f.base + f.data_len <= truth.watermark {
            let named = truth.files.get(&f.id).copied().unwrap_or_default();
            if let Some(breach) = miscount(f, named) {
                report.violations.push(Clause::here(), format!("{when}: {breach}"));
            }
        }
    }
}

/// What a file's counters say against the records its slots name: no dead byte
/// more than those leave, and none less where the count is called exact, as each
/// of this life's files is. Answers the breach, if any.
fn miscount(file: &FileLiveSet, named: Named) -> Option<String> {
    let (id, len, dead) = (file.id, file.data_len, file.dead_bytes + file.settled_bytes);
    let live = named.bytes;
    if file.recovered && file.live_count != named.slots {
        let (count, slots) = (file.live_count, named.slots);
        return Some(format!("file {id} live count {count} but the index holds {slots}"));
    }
    if !file.recovered && !file.is_byte_exact() {
        return Some(format!("file {id} of this life is not byte-exact"));
    }
    let breach = if dead + live > len {
        "LIVE-SET-OVER-COUNT"
    } else if file.is_byte_exact() && dead + live < len {
        "LIVE-SET-SHORT"
    } else {
        return None;
    };
    Some(format!(
        "{breach}: file {id} counts {dead} dead bytes beside the {live} its slots name, of {len}"
    ))
}

/// A restored file that counts fewer dead bytes than its entry and the bytes
/// past the entry give.
fn lost(file: &FileLiveSet, entry: Option<WrittenEntry>) -> Option<String> {
    let past = past_entry(file, entry)?;
    let (dead, least) = (file.dead_bytes, entry?.dead_bytes + past);
    (dead < least).then(|| {
        format!(
            "LIVE-SET-LOST: file {} restored {dead} dead bytes of the {least} its entry and the \
             {past} bytes past the entry give",
            file.id
        )
    })
}

/// The file's bytes past its entry; `None` with no entry it could restore.
pub(super) fn past_entry(file: &FileLiveSet, entry: Option<WrittenEntry>) -> Option<u64> {
    file.data_len.checked_sub(entry?.data_len)
}

#[cfg(test)]
mod tests {
    use crate::{RecoveryScenario, run_recovery_scenario};

    /// The draw the byte oracle needs: a boot restores an entry onto a file
    /// longer than it within a few seeds, and breaks no rule.
    #[test]
    fn a_boot_restores_an_entry_onto_a_longer_file() {
        for seed in 0..8 {
            let report = run_recovery_scenario(&RecoveryScenario::m4_recovery(seed));
            assert!(report.ok(), "seed {seed}: {:?}", report.violations);
            if report.longer_files_restored > 0 {
                return;
            }
        }
        panic!("VACUOUS: no restored file was longer than its entry");
    }
}
