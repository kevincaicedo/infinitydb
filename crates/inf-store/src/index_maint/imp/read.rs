//! A statement's read of this store's indexes (ADR-0215 D5): the gate's
//! answer by state, and what a read's finding does to the index.

use super::CellIndexes;
use crate::index_maint::{IdxMaintRefusal, ServingIndex};
use crate::index_registry::IndexId;

impl CellIndexes {
    /// A read's gate (ADR-0215 D5): the serving parts, or the window's reply.
    pub(crate) fn read_gate(
        &self,
        id: IndexId,
    ) -> Option<Result<ServingIndex<'_>, IdxMaintRefusal>> {
        self.table.read_gate(id)
    }

    /// A read found an entry of `id` with no member: the lost path for that
    /// index on this store. The keyspace settles its request, then reads
    /// [`read_refusal`](Self::read_refusal).
    pub(crate) fn read_found_stale(&mut self, id: IndexId) {
        self.table.read_found_stale(id);
    }

    /// The window's reply for `id` as it stands: the gate's own answer.
    pub(crate) fn read_refusal(&self, id: IndexId) -> Option<IdxMaintRefusal> {
        self.table.read_gate(id)?.err()
    }

    /// A read's alias walk of `id` passed `limit`: the store's
    /// `idx_alias_walk_over` and the entry's own count; whether a log line
    /// is due.
    pub(crate) fn read_found_over(
        &mut self,
        id: IndexId,
        limit: crate::AliasLimit,
        now_ms: u64,
    ) -> bool {
        self.store_counters.alias_walk_over += 1;
        self.table.read_found_over(id, limit, now_ms)
    }
}
