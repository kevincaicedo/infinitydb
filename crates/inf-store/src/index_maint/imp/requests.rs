//! A loss's rebuild requests on this store: the settle at the guard's exit
//! and the tick's restarts (ADR-0216 D5, D6; ADR-0227 D13 step 3).

use super::CellIndexes;
use crate::index_maint::RebuildRequest;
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
}
