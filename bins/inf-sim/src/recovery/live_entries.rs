//! A published image's live-set entries against the files a boot restores
//! them onto (ADR-0058 D4, D5; ADR-0247 A1). The pipeline files on between a
//! file's entry and its commit's seal, so a named file may be longer than its
//! entry: the bytes past the entry are dead at the boot, since no ref of the
//! image names one.

use std::collections::BTreeMap;

use inf_store::FileLiveSet;

/// What a walk wrote of one tier file in its image's 0x04 section.
#[derive(Copy, Clone, Debug)]
pub(super) struct WrittenEntry {
    pub(super) data_len: u64,
    pub(super) dead_bytes: u64,
}

/// The published image's entries, by file id.
pub(super) type WrittenEntries = BTreeMap<u32, WrittenEntry>;

/// A restored file's bytes, judged both ways: the entry gives the least that
/// are dead, the records its slots name (`live` bytes) the most. Answers the
/// breach, if any.
pub(super) fn breach(file: &FileLiveSet, live: u64, entry: Option<WrittenEntry>) -> Option<String> {
    let dead = file.dead_bytes;
    if dead + live > file.data_len {
        return Some(format!(
            "LIVE-SET-OVER-COUNT: file {} counts {dead} dead bytes beside the {live} its slots \
             name, of {}",
            file.id, file.data_len
        ));
    }
    let past = past_entry(file, entry)?;
    let least = entry.map_or(0, |entry| entry.dead_bytes) + past;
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
