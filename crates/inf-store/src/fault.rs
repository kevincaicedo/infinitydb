//! Named fault points this crate declares (M4.5-S04, ADR-0139 D5;
//! registry and cost contract in `inf_foundation::fault` — compiled out
//! of release builds, armed by tests through dev-dependency feature
//! unification). `scripts/check-fault-points.sh` discovers this
//! inventory and fails CI on any declared-but-unwired or
//! declared-but-untested point.
//!
//! - point — site — documented failure path
//! - ---|---|---
//! - `idx_reserve_refuse` — `index_maint::Taking::reserve` (an admit's reservation, once a
//!   tree an insert reaches holds its share, before the record changes) — the reservation
//!   refuses: the write fails with a typed `Reserve`, every tree the admit reserved is given back
//!   whole, and document, index and accounting are all unchanged (ADR-0139 D5)
//! - `idx_apply_trip` — `CellIndexes::apply` (the bracket commit-half, after the mutation
//!   staged) — a mid-diff invariant trip: the index marks `degraded` (counted), the document
//!   mutation stands, and serving refuses typed until rebuild (ADR-0072 D7.2 — wrong results
//!   are never served)
//! - `idx_backfill_trip` — `CellIndexes::walk_doc` (the M4.5-S05 walk, ADR-0216 D18) — a
//!   walked document the tree has no headroom for: the index marks `degraded` (counted), the build
//!   parks — the cell never reports ready for an unservable tree; rebuild resets
//! - `idx_scratch_refuse` — `index_maint::grow` (every bracket and death-hook scratch growth the
//!   store does not already own, ADR-0139 D10) — the `try_reserve` fails: at the pre-half a typed
//!   `Reserve` refusal with nothing changed, but a building index's own share, whose failure is its
//!   stop, noted (ADR-0223 D17); in a death hook or the commit-half the index (or the participating
//!   set) degrades, counted
//! - `idx_new_side_build_refuse` — `CellIndexes::reserve_new_side` (step 1's reservation of the
//!   commit half's entry set: the building index's share, apart from the holders', once its
//!   pass wrote rows, where the share needs capacity the bracket does not already own) — the
//!   reservation refuses: the building index's stop is noted (`Shortage`), its rows cut, and
//!   the write goes on; the bracket's end parks it where a key changed, and a command that
//!   changes nothing leaves its build going (ADR-0223 D10, D17)
//! - `idx_admit_build_refuse` — step 4's growth of a never-kept building index's share of the
//!   entry set on top of the holders', where it needs capacity the bracket does not already
//!   own, at three sites: `MaintScratch::grow_build` for a move's stage and for the
//!   commit-half bound, and `measure_insert`'s push of its rows (`Growth::BuildStep4`, from
//!   `measure_sums`) — the growth refuses: the building index's stop is noted (`Shortage`),
//!   its rows of every write key cut, and the write goes on (ADR-0223 D10, D17).
//! - `idx_validate_refuse` — `Keyspace::idx_create_validate` and `Keyspace::idx_rebuild_validate`
//!   (a `CREATE`'s or a `REBUILD`'s validate leg, after its checks) — the cell refuses the leg
//!   `Reserve`, reserving nothing: the program's release fan, every cell and the catalog as
//!   before, and no cell holding a reservation once the ticket is dropped (ADR-0216 D3 step 2);
//!   a cell's own rebuild program so refused asks again after its cell's retry delay (D6)
//! - `idx_backing_refuse` — `ordered::table::reserve` (every chunk of an ordered map's node pools
//!   and suffix heap, every table of a pool's chunks, and the heap's list heads) — the
//!   allocator's refusal: a growing insert or append is the typed `NoMemory` with the tree
//!   unchanged, and a refused reservation returns every chunk it took, and the heads when it took
//!   them; a table it made larger stays, counted. A trim refused a smaller table keeps the larger
//! - `idx_heap_full` — `ordered::reserve` (an admit's take on a tree whose need draws a heap
//!   block, before anything is taken; an admit whose need the tree owns takes nothing and does
//!   not reach it) — the heap's ceiling: it names no chunk past those it holds, so the write
//!   fails with a typed `ReserveIds` (a limit, not memory: no retry passes until the index
//!   shrinks or is rebuilt), and document, index and accounting are unchanged (ADR-0139 A1.4)
//! - `idx_leg_freeze_fail` — `IndexView::write_stored` (a leg's write of a record's stored bytes
//!   into its reply frame; no command's read, log record or replay reaches it) — the freeze is
//!   bounded under every body, so a tree-form record's freeze fails once its header is written:
//!   the freeze's own error path cuts `out` back to its length before the call and the store's
//!   error is returned, so the leg answers the statement's error line with its frame cleared,
//!   nothing of it pasted

pub const IDX_RESERVE_REFUSE: &str = "idx_reserve_refuse";
pub const IDX_APPLY_TRIP: &str = "idx_apply_trip";
pub const IDX_BACKFILL_TRIP: &str = "idx_backfill_trip";
pub const IDX_SCRATCH_REFUSE: &str = "idx_scratch_refuse";
pub const IDX_BACKING_REFUSE: &str = "idx_backing_refuse";
pub const IDX_HEAP_FULL: &str = "idx_heap_full";
pub const IDX_NEW_SIDE_BUILD_REFUSE: &str = "idx_new_side_build_refuse";
pub const IDX_ADMIT_BUILD_REFUSE: &str = "idx_admit_build_refuse";
pub const IDX_VALIDATE_REFUSE: &str = "idx_validate_refuse";
pub const IDX_LEG_FREEZE_FAIL: &str = "idx_leg_freeze_fail";

/// Inventory for the CI coverage check.
pub const ALL: &[&str] = &[
    IDX_RESERVE_REFUSE,
    IDX_APPLY_TRIP,
    IDX_BACKFILL_TRIP,
    IDX_SCRATCH_REFUSE,
    IDX_BACKING_REFUSE,
    IDX_HEAP_FULL,
    IDX_NEW_SIDE_BUILD_REFUSE,
    IDX_ADMIT_BUILD_REFUSE,
    IDX_VALIDATE_REFUSE,
    IDX_LEG_FREEZE_FAIL,
];
