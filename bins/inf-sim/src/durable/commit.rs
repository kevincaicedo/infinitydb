//! The checkpoint's commit, judged from outside its gate (ADR-0221 D1, D5):
//! what was staged when the footer was pushed, read as the log's queued end,
//! against the watermark of the step before the commit was read; and the
//! MANIFEST's list against the disk's own table of durable names, where it is
//! staged and where it is committed.

use crate::driver::Clause;
use std::path::{Path, PathBuf};

use inf_log::manifest::MANIFEST_STAGING_FILE;
use inf_log::meta::read_envelope;
use inf_log::{Lsn, Manifest, SegmentId, read_manifest, segment_file_name};
use inf_server::{DurableStats, SimDisk};

use super::{DurableReport, StepStats};

/// A footer's push, as its step was read.
#[derive(Clone, Copy)]
struct Footer {
    /// Frames sealed by then. The builder seals whole, one frame an
    /// iteration, so the next one holds the last record staged.
    frames_queued: u64,
    /// The log's queued end once that record is in a frame.
    end: Option<u64>,
}

/// A cell as the step before read it.
#[derive(Clone, Copy)]
struct CellCommits {
    footers: u64,
    published: u64,
    durable: u64,
    /// The last footer pushed since this oracle's first read of the cell.
    footer: Option<Footer>,
    /// No commit followed that footer yet.
    open: bool,
    /// `MANIFEST.new` stood at the last read.
    staged: bool,
}

/// One life's commits, a slot a cell: `None` until its plane is installed.
pub(super) struct CommitOracle {
    seed: u64,
    cells: Vec<Option<CellCommits>>,
}

/// Footers pushed: each asks for the log's sync. The canary that asks for
/// none counts them apart.
pub(super) fn footers(stats: &DurableStats) -> u64 {
    #[cfg(inf_canary_ckpt_footer_owes_no_sync)]
    return stats.ckpt_footers;
    #[cfg(not(inf_canary_ckpt_footer_owes_no_sync))]
    stats.ckpt_end_syncs
}

impl CommitOracle {
    pub(super) fn new(seed: u64, cells: u16) -> CommitOracle {
        CommitOracle { seed, cells: vec![None; usize::from(cells)] }
    }

    pub(super) fn sample(&mut self, step: &StepStats, disk: &SimDisk, report: &mut DurableReport) {
        for (cell, slot) in self.cells.iter_mut().enumerate() {
            let Some(stats) = step.cell(cell) else { continue };
            let queued = stats.last_durable_lsn + stats.watermark_lag_lsn;
            let commits = slot.get_or_insert(CellCommits {
                footers: footers(stats),
                published: stats.manifests_published,
                durable: stats.last_durable_lsn,
                footer: None,
                open: false,
                staged: false,
            });
            if footers(stats) > commits.footers {
                commits.footer = Some(Footer { frames_queued: stats.frames_queued, end: None });
                commits.open = true;
                report.ckpt_footers_past_durable +=
                    u64::from(stats.records_staged > 0 || queued > stats.last_durable_lsn);
            }
            if let Some(footer) = &mut commits.footer
                && footer.end.is_none()
                && (stats.records_staged == 0 || stats.frames_queued > footer.frames_queued)
            {
                footer.end = Some(queued);
            }
            // Where it is first read: a name that lands after it hides the
            // list from a reading at the commit.
            if commits.open {
                let staged = staged_list(disk, &shard_dir(cell));
                if let Some(list) = &staged
                    && !commits.staged
                {
                    report.ckpt_stagings_judged += 1;
                    if let Some(what) = judge_staged(cell, list, disk) {
                        report.violations.push(
                            Clause::here(),
                            format!("CKPT COMMIT seed {:#x} {what}", self.seed),
                        );
                    }
                }
                commits.staged = staged.is_some();
            }
            if stats.manifests_published > commits.published
                && let Some(footer) = commits.footer
            {
                report.ckpt_commits_judged += 1;
                if let Some((clause, what)) = judge(cell, footer.end, commits.durable, disk) {
                    report
                        .violations
                        .push(clause, format!("CKPT COMMIT seed {:#x} {what}", self.seed));
                }
            }
            commits.open &= stats.manifests_published == commits.published;
            commits.footers = footers(stats);
            commits.published = stats.manifests_published;
            commits.durable = stats.last_durable_lsn;
        }
    }
}

fn shard_dir(cell: usize) -> PathBuf {
    PathBuf::from("node").join(format!("shard-{cell}"))
}

/// The list of the staged MANIFEST, where one stands whole.
pub(super) fn staged_list(disk: &SimDisk, shard: &Path) -> Option<Vec<SegmentId>> {
    let payload = read_envelope(disk, &shard.join(MANIFEST_STAGING_FILE)).ok()??;
    Some(Manifest::decode(&payload).ok()?.segments)
}

/// What a staged MANIFEST lists that the disk does not durably name.
pub(super) fn judge_staged(cell: usize, list: &[SegmentId], disk: &SimDisk) -> Option<String> {
    let owed = owed(&shard_dir(cell), list, disk)?;
    Some(format!(
        "ckpt-staged-owed: cell {cell}: the staged list names {owed:?}, whose directory entry \
         is owed"
    ))
}

/// The first segment of `list` whose name a cut can take.
fn owed(shard: &Path, list: &[SegmentId], disk: &SimDisk) -> Option<SegmentId> {
    let named = |id| disk.name_durable(&shard.join("log").join(segment_file_name(id)));
    list.iter().copied().find(|&id| !named(id))
}

/// What a commit says that its cell's log and disk do not hold, under the
/// clause of the line that decides it.
pub(super) fn judge(
    cell: usize,
    end: Option<u64>,
    durable: u64,
    disk: &SimDisk,
) -> Option<(Clause, String)> {
    let Some(end) = end else {
        let text = format!("ckpt-captured: cell {cell}: the footer's last record is in no frame");
        return Some((Clause::here(), text));
    };
    if durable < end {
        let text = format!(
            "ckpt-captured: cell {cell}: past the durable log: the footer's last record \
             ends at {end}, the log was durable through {durable}"
        );
        return Some((Clause::here(), text));
    }
    let shard = shard_dir(cell);
    let named = match read_manifest(disk, &shard) {
        Ok(Some(named)) => named,
        other => {
            return Some((Clause::here(), format!("ckpt-unnamed: cell {cell}: {other:?}")));
        }
    };
    let (listed, reach) = (named.segments.last().copied(), Lsn::from_u64(end).segment);
    if listed.is_none_or(|listed| listed < reach) {
        let text = format!(
            "ckpt-list-short: cell {cell}: the list ends at {listed:?}, the footer's last \
             record is in {reach:?}"
        );
        return Some((Clause::here(), text));
    }
    owed(&shard, &named.segments, disk).map(|id| {
        let text = format!(
            "ckpt-list-owed: cell {cell}: the list names {id:?}, whose directory entry is owed"
        );
        (Clause::here(), text)
    })
}

#[cfg(test)]
mod tests {
    use super::super::{DurableScenario, run_durable_scenario};

    /// The oracle reads commits, and footers whose log was behind them, in
    /// the sweep's own scenario.
    #[test]
    fn a_sweeps_commits_are_judged() {
        let (mut judged, mut staged, mut past) = (0u64, 0u64, 0u64);
        for seed in 0..24u64 {
            let report = run_durable_scenario(&DurableScenario::m2_durable(seed));
            assert!(report.violations.is_empty(), "seed {seed:#x}: {:?}", report.violations);
            judged += report.ckpt_commits_judged;
            staged += report.ckpt_stagings_judged;
            past += report.ckpt_footers_past_durable;
        }
        assert!(judged > 0, "VACUOUS ckpt-commit: no commit was judged");
        assert!(staged >= judged, "VACUOUS ckpt-staged: {staged} lists read for {judged} commits");
        assert!(past > 0, "VACUOUS ckpt-commit: no footer was pushed ahead of the log");
    }
}
