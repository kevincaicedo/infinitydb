//! What the node's control plane says of its boot: each cell's barriers on
//! the [`RecoveryBoard`] (ADR-0243 D2), and the catalog's read.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use inf_log::fs::{SegmentFs, StdSegmentFs};
use inf_store::NsCatalog;

use super::{CellRecoverySlot, RecoveryBoard};
use crate::durable::boot::BootReport;

/// One cell's [`BootReport`]: its owner writes, any cell reads.
#[derive(Debug, Default)]
pub(super) struct BootSlot {
    durable: AtomicBool,
    ms: AtomicU64,
    run_segments: AtomicU32,
}

impl CellRecoverySlot {
    /// Publishes a sample of this cell's boot barriers (owning cell, each
    /// MAINTAIN while they are out and once when the last has returned).
    pub(crate) fn publish_boot(&self, report: BootReport) {
        self.boot.ms.store(report.ms, Ordering::Relaxed);
        self.boot.run_segments.store(report.run_segments, Ordering::Relaxed);
        self.boot.durable.store(report.durable, Ordering::Release);
    }

    /// This cell's boot barriers as it published them last.
    fn boot(&self) -> BootReport {
        BootReport {
            durable: self.boot.durable.load(Ordering::Acquire),
            ms: self.boot.ms.load(Ordering::Relaxed),
            run_segments: self.boot.run_segments.load(Ordering::Relaxed),
        }
    }
}

impl RecoveryBoard {
    /// The node's boot barriers: durable once every cell's have returned,
    /// the longest wait and the longest run of a cell. Bound: one pass over
    /// the cells.
    #[must_use]
    pub fn boot(&self) -> BootReport {
        let all = BootReport { durable: true, ..BootReport::default() };
        self.cells.iter().fold(all, |node, slot| {
            let cell = slot.boot();
            BootReport {
                durable: node.durable && cell.durable,
                ms: node.ms.max(cell.ms),
                run_segments: node.run_segments.max(cell.run_segments),
            }
        })
    }
}

/// Reads the catalog (`None` = fresh node). Corruption is a typed error,
/// never guessed around. A judge's read and a test's: a boot opens a
/// [`DurableCatalog`], which syncs the name it read (ADR-0243 D2).
pub fn load_catalog(data_dir: &Path) -> std::io::Result<Option<NsCatalog>> {
    load_catalog_from(&StdSegmentFs, data_dir)
}

/// [`load_catalog`] over an injected filesystem tier (M2-S19: the sim
/// boots its catalog from the `SimDisk` surviving image).
///
/// # Errors
/// Envelope or schema corruption — fail-stop, never guess.
pub fn load_catalog_from<F: SegmentFs>(
    fs: &F,
    data_dir: &Path,
) -> std::io::Result<Option<NsCatalog>> {
    NsCatalog::read(fs, data_dir)
}
