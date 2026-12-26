//! The stored records a boot moves to extents, as the operator meets them
//! (ADR-0257 D2): the line of a boot that moved some, the refusal of one
//! that could not, and the disk a refusing cell gives back.

use std::io;
use std::path::Path;

use inf_log::NsId;
use inf_log::blob::{StartExtentError, StartExtentIds, discard_start_extents};
use inf_log::fs::SegmentFs;
use inf_runtime::lines::say;
use inf_store::{Keyspace, ReplayError, ReplayRefusal};

use super::{RecoveringTiers, Recovery, io_invalid, io_msg};

/// The records a namespace's hand-over left in extents of this start: one at
/// least.
pub(super) struct MovedRecords {
    ns: NsId,
    records: u64,
    device_bytes: u64,
}

/// What the operator calls the namespace.
fn name_of(ks: &Keyspace, ns: NsId) -> String {
    ks.ns_get_by_id(ns)
        .map_or_else(|| ns.0.to_string(), |spec| String::from_utf8_lossy(&spec.name).into_owned())
}

/// `bytes` in MiB, to a tenth.
fn mib(bytes: u64) -> String {
    const TENTH: u64 = (1 << 20) / 10;
    let tenths = bytes.saturating_add(TENTH / 2) / TENTH;
    format!("{}.{} MiB", tenths / 10, tenths % 10)
}

impl MovedRecords {
    fn line(&self, ks: &Keyspace) -> Option<String> {
        let half = ks.tiered_store(self.ns)?.record_len_max().bytes();
        let (such, moved) = match self.records {
            1 => ("record", "was moved to a blob extent"),
            _ => ("records", "were moved to blob extents"),
        };
        let (name, records, size) = (name_of(ks, self.ns), self.records, mib(self.device_bytes));
        Some(format!(
            "ns {name}: {records} {such} longer than half its ring ({half} bytes) {moved}, {size}"
        ))
    }
}

/// The boot's refusal of a record `apply_record` refused. One whose extent
/// the device refused says what this cell's others had taken: what the rest
/// of the log needs is not known.
pub(super) fn record_refused<F: SegmentFs>(
    ks: &Keyspace,
    tiers: &RecoveringTiers<F>,
    shard_dir: &Path,
    error: ReplayError,
) -> io::Error {
    let ReplayError::Replay { ns, refusal } = &error else { return io_invalid(error) };
    let ReplayRefusal::LongUnwritten { cause, .. } = refusal else { return io_invalid(error) };
    let (records, bytes) = tiers.tiers.iter().fold((0u64, 0u64), |(records, bytes), tier| {
        let (more, their) = tier.replay.start_extents().standing();
        (records.saturating_add(more), bytes.saturating_add(their))
    });
    let remedy = match cause {
        StartExtentError::Io(e) if inf_log::fs::is_storage_exhausted(e) => {
            format!(" Free space under {} and start again.", shard_dir.display())
        }
        StartExtentError::Io(_) | StartExtentError::IdsSpent { .. } => String::new(),
    };
    let such = if records == 1 { "such record" } else { "such records" };
    let (name, taken) = (name_of(ks, *ns), mib(bytes));
    io_msg(format!(
        "ns {name}: {refusal}. {records} {such} had taken {taken} when it stopped.{remedy}"
    ))
}

impl<F: SegmentFs + Clone> Recovery<F> {
    /// Keeps what `ns` moved for [`say_moved`](Self::say_moved).
    pub(super) fn note_moved(&mut self, ns: NsId, (records, device_bytes): (u64, u64)) {
        if records > 0 {
            self.moved.push(MovedRecords { ns, records, device_bytes });
        }
    }

    /// The boot's lines, once nothing of it can refuse: a namespace that
    /// moved no record has none.
    pub(super) fn say_moved(&mut self, ks: &Keyspace) {
        for moved in std::mem::take(&mut self.moved) {
            if let Some(line) = moved.line(ks) {
                say(format!("cell {}: {line}", self.cell));
            }
        }
    }

    /// Removes the extents this start made, by name, for the boot refuses:
    /// the disk it took is given back. Best effort: what stays is removed by
    /// the next start of the same checkpoint. By the files, not by the
    /// machines, for a refused hand-over has already spent them.
    pub(super) fn give_back_extents(&self, ks: &Keyspace) {
        if cfg!(inf_canary_start_refusal_leaves_files) {
            // The planted canary leaves the disk as full as it made it.
            return;
        }
        let Some(ids) = self.mapped_ckpt.and_then(StartExtentIds::of) else { return };
        for (ns, _) in ks.tiered_namespaces() {
            discard_start_extents(&self.boot_reads, &self.ns_dir(ns), ids);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inf_foundation::{CellId, bounded::CapCensus};
    use inf_store::{AddressSpaceConfig, DemotionConfig, LogicalAddr, StoreConfig};

    /// The line a boot says: the namespace, the count and the disk it took.
    #[test]
    fn a_boot_says_what_it_moved() {
        let census = CapCensus::new(CellId(0)).0;
        let mut ks = Keyspace::new(StoreConfig::default(), &census);
        let demote = DemotionConfig::for_budget(3 << 20, 1 << 20);
        let space = AddressSpaceConfig {
            reserve_bytes: demote.ring_reserve_bytes().expect("valid"),
            page_bytes: 1 << 20,
            life_origin: LogicalAddr::ZERO,
        };
        ks.materialize_tiered(NsId(17), space, demote, 64, &census).expect("a table");
        let line = |ns, records| {
            MovedRecords { ns: NsId(ns), records, device_bytes: records << 20 }.line(&ks)
        };
        let ring = "longer than half its ring (2097152 bytes)";
        assert_eq!(
            line(17, 1).expect("a table"),
            format!("ns 17: 1 record {ring} was moved to a blob extent, 1.0 MiB")
        );
        assert_eq!(
            line(17, 2).expect("a table"),
            format!("ns 17: 2 records {ring} were moved to blob extents, 2.0 MiB")
        );
        assert_eq!(line(18, 1), None, "no such table");
    }

    #[test]
    fn a_size_is_said_to_a_tenth_of_a_mebibyte() {
        assert_eq!(mib(0), "0.0 MiB");
        assert_eq!(mib(8 << 10), "0.0 MiB");
        assert_eq!(mib(1 << 20), "1.0 MiB");
        assert_eq!(mib(3 * (3 << 20) + (1 << 19)), "9.5 MiB");
        assert_eq!(mib(u64::MAX), mib(u64::MAX - 1), "saturates");
    }
}
