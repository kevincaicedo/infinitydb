//! The store's side of the reconciliation (ADR-0250 D9): a run of a loaded
//! tree's rows, those of a noted ref out of it, and one ref's rows made again
//! from the documents that stand.

use core::num::NonZeroU32;

use inf_doc::path::EvalLimits;

use super::walk::insert_walked;
use super::{AliasCtx, CellIndexes};
use crate::death::EntryCharges;
use crate::index_alias::{AliasWalk, alias_view};
use crate::index_maint::IndexReplay;
use crate::index_maint::attach::{AttachState, StopCause};
use crate::index_maint::meter::{Skips, StateMeter};
use crate::index_reconcile::{NotedRefs, OwedRef, PutBack, TakeRun, Unreconciled};
use crate::index_registry::IndexTree;
use crate::ordered::{Keep, OrderedCursor, PkRef};

impl CellIndexes {
    /// Every loaded tree of the store vetoed with `cause` (ADR-0227 D19).
    pub(crate) fn discard_loaded(&mut self, cause: StopCause) {
        self.table.discard_loaded(cause);
    }

    /// The boot's edge between two phases (ADR-0250 D6).
    pub(crate) fn set_replay(&mut self, phase: IndexReplay) {
        self.replay = phase;
    }

    /// Tests: the store's phase.
    #[cfg(any(test, feature = "test-support"))]
    pub fn replay_for_tests(&self) -> IndexReplay {
        self.replay
    }

    /// The loaded trees, by ordinal.
    pub(crate) fn loaded_mask(&self) -> u64 {
        self.table.loaded_mask()
    }

    /// The cell's filter of dead refs could not be had.
    pub(crate) fn noted_lost(&self) -> bool {
        matches!(*self.cell.noted().borrow(), NotedRefs::Lost)
    }

    /// The first loaded tree at ordinal `ord` or past it.
    pub(crate) fn loaded_from(&self, ord: usize) -> Option<usize> {
        // In range: an ordinal is below 64, and `ord` at most one past.
        let past = self.loaded_mask().checked_shr(ord as u32).unwrap_or(0);
        (past != 0).then(|| ord + past.trailing_zeros() as usize)
    }

    /// The rows of the loaded trees, together.
    pub(crate) fn loaded_rows(&self) -> u64 {
        let loaded =
            self.table.entries().filter(|e| self.table.state(e.id()) == Some(AttachState::Loaded));
        loaded.filter_map(|e| self.table.tree(e.id())).map(IndexTree::len).sum()
    }

    /// Up to `rows_max` rows of the tree at `ord` past `cursor`, counted in
    /// `rows` and their bytes in `bytes` as each is read, for a stop ends the
    /// run between two: each whose ref is noted leaves the tree, once `owe`
    /// says that the ref will be asked. A clear bit costs the test alone.
    pub(crate) fn take_noted(
        &mut self,
        ord: usize,
        cursor: &mut OrderedCursor,
        rows_max: u32,
        (rows, bytes): (&mut u64, &mut u64),
        mut owe: impl FnMut(&[u8], PkRef) -> Result<OwedRef, Unreconciled>,
    ) -> Result<TakeRun, Unreconciled> {
        let CellIndexes { table, cell, .. } = self;
        let noted = cell.noted().borrow();
        let tree = table.tree_at(ord);
        // The plant: a resumed run starts one row past.
        if cfg!(inf_canary_reconcile_slice_skips_a_row) && !cursor.is_at_start() {
            let _ = tree.cursor_next(cursor);
        }
        for _ in 0..rows_max.max(1) {
            let Some((key, entry_ref)) = tree.cursor_next(cursor) else {
                return Ok(TakeRun { ended: true });
            };
            *rows += 1;
            *bytes += key.len() as u64 + 8;
            if noted.holds(entry_ref) {
                let owed = owe(key, entry_ref)?;
                let taken = tree.take(key, &owed);
                debug_assert!(taken, "the row the cursor just read");
            }
        }
        Ok(TakeRun { ended: false })
    }

    /// The rows `entry_ref`'s documents yield now, into each loaded tree that
    /// lacks them: every member of its group that is a document, one past its
    /// deadline and unreaped too, measured as a death's hook measures one
    /// (ADR-0227 D9). What cannot be decided or stored stops the store, and
    /// `put` counts what was done until then.
    pub(crate) fn put_back(
        &mut self,
        ctx: &AliasCtx<'_>,
        entry_ref: PkRef,
        max_matches: u32,
        put: &mut PutBack,
    ) -> Result<(), Unreconciled> {
        let ended = self.put_back_group(ctx, entry_ref, max_matches, put);
        self.scratch.release_death();
        ended
    }

    fn put_back_group(
        &mut self,
        ctx: &AliasCtx<'_>,
        entry_ref: PkRef,
        max_matches: u32,
        put: &mut PutBack,
    ) -> Result<(), Unreconciled> {
        let hash = entry_ref.to_raw();
        let (walk, _) = alias_view(ctx.index, hash, |_| false, |a| ctx.inspect(a, hash, |_| false));
        let AliasWalk::Complete(view) = walk else { return Err(Unreconciled) };
        let (limits, caps) = (EvalLimits { max_matches }, self.limits);
        for member in view.members() {
            let Some(root) = ctx.doc_root(member) else { continue };
            let mut meter = StateMeter::removal(&caps);
            let ended = self.put_back_member(&mut meter, (root, &limits), hash, put);
            // The plant: an evaluation's charges weigh nothing.
            if !cfg!(inf_canary_reconcile_charges_ignored) {
                put.charges += meter.charged();
            }
            ended?;
            // The plant: the group's first document stands for all.
            if cfg!(inf_canary_reconcile_first_member) {
                break;
            }
        }
        Ok(())
    }

    /// One document's rows into each loaded tree.
    fn put_back_member(
        &mut self,
        meter: &mut StateMeter,
        state: (inf_doc::MatchValue<'_>, &EvalLimits),
        hash: u64,
        put: &mut PutBack,
    ) -> Result<(), Unreconciled> {
        let mut ord = 0;
        while let Some(at) = self.loaded_from(ord) {
            ord = at + 1;
            put.rows += u64::from(self.put_back_into(at, meter, state, hash, &mut put.offered)?);
            // The plant: the first loaded tree alone is given its rows.
            if cfg!(inf_canary_reconcile_one_index) {
                break;
            }
        }
        Ok(())
    }

    /// One document's rows into the tree at `ord`: the fresh ones counted.
    fn put_back_into(
        &mut self,
        ord: usize,
        meter: &mut StateMeter,
        state: (inf_doc::MatchValue<'_>, &EvalLimits),
        hash: u64,
        offered: &mut EntryCharges,
    ) -> Result<u32, Unreconciled> {
        let CellIndexes { table, scratch, .. } = self;
        let Some(mut index) = table.measured_at(ord) else { return Err(Unreconciled) };
        // Silent: the walk is no write, so it moves no `idx_skipped_*`.
        scratch
            .collect_keys(&mut index, meter, hash, state, Skips::Silent)
            .map_err(|_| Unreconciled)?;
        // In range: a document's entries are at most the bracket's entry cap.
        let Some(rows) = NonZeroU32::new(scratch.death_entries.len() as u32) else {
            return Ok(0);
        };
        index.tree_mut().reserve(rows).map_err(|_| Unreconciled)?;
        let inserted = insert_walked(&mut index, scratch, hash, offered);
        index.tree_mut().close(Keep::Spare);
        inserted.map_err(|_| Unreconciled)
    }
}
