//! A loss's rebuild requests on this store: the settle at the guard's exit
//! and the tick's restarts (ADR-0216 D5, D6; ADR-0227 D13 step 3).

use super::CellIndexes;
use crate::index_maint::{RebuildRequest, RebuildUnapplied};
use crate::index_registry::{IndexId, ReplicaState};
use crate::instance::InstanceIssuer;

impl CellIndexes {
    /// The rebuild a lost bracket asked for `id`.
    pub(crate) fn rebuild_request(&self, id: IndexId) -> Option<RebuildRequest> {
        self.table.entry(id).map(|e| e.rebuild())
    }

    /// Settles each request a loss left owed, by this cell's replica at that
    /// loss (ADR-0227 D13 step 3): a replica `Ready` asks for the node-wide
    /// rebuild; a copy the loss itself parked or vetoed is the cell's to
    /// restart (ADR-0216 D5).
    pub(crate) fn settle_rebuild_requests(
        &mut self,
        replica: impl Fn(IndexId) -> Option<ReplicaState>,
    ) {
        if self.table.lost() == 0 {
            return;
        }
        self.table.settle_requests(replica);
    }

    /// The tick's restarts (ADR-0216 D5): answers how many it queued.
    pub(crate) fn restart_owed(
        &mut self,
        issuer: &mut InstanceIssuer,
        on_restart: &mut impl FnMut(IndexId),
    ) -> u32 {
        self.table.restart_owed(issuer, on_restart)
    }

    /// Whether any request here is asked: step (2)'s one load a store.
    pub(crate) fn rebuild_any_asked(&self) -> bool {
        self.table.asked() != 0
    }

    /// Step (2)'s write: `id`'s asked request moves `InFlight`; answers its
    /// generation.
    pub(crate) fn rebuild_begin(&mut self, id: IndexId) -> Option<u64> {
        self.table.rebuild_begin(id)
    }

    /// The program's recheck: `id`'s request reads `InFlight` at `generation`.
    pub(crate) fn rebuild_in_flight(&self, id: IndexId, generation: u64) -> bool {
        self.table.rebuild_in_flight(id, generation)
    }

    /// A cell's own program's end: an entry gone counts it overtaken on the
    /// store, whose fold outlives the entry.
    pub(crate) fn rebuild_end(&mut self, id: IndexId, generation: u64, end: RebuildUnapplied) {
        if !self.table.rebuild_end(id, generation, end) {
            self.store_counters.rebuild_request_overtaken += 1;
        }
    }

    /// The requests stuck and asked here (`INFO`'s gauges).
    pub(crate) fn rebuild_gauges(&self) -> (u64, u64) {
        self.table.rebuild_gauges()
    }
}
