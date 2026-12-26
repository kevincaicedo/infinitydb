//! What covers a record at the tail (ADR-0260 D8). A checkpoint's walk leaves
//! out every record at or above its cut, so a record placed there must stand
//! somewhere else a boot reads: whoever places one says where.

use super::TieredTable;

/// The proof that a record at the tail is covered, which every placement
/// takes: a new one that names no cover does not compile. Nothing reads it,
/// and it is of no size, so an append carries no word for it.
pub(super) struct Covered(());

const _: () = assert!(size_of::<Covered>() == 0, "an append carries no word for its cover");
const _: () = assert!(size_of::<MoveRight>() == 0, "a move carries no word for its right");

impl Covered {
    /// By the log: the step that places the record stages its mutation too,
    /// as the whole value or an extent's reference. A mutation logged as a
    /// part of a value is not covered so, and may not say it is. A boot's own
    /// appends say it as well: no walk is out before the boot is done.
    pub(super) const fn logged() -> Covered {
        Covered(())
    }

    /// By what held the record before: a landed image or the log names the
    /// address this copy was read from. No walk that is out may leave such a
    /// copy out, so it takes the right to move one.
    pub(super) const fn moved(right: MoveRight) -> Covered {
        let MoveRight(()) = right;
        Covered(())
    }
}

/// The right to place one unlogged copy at the tail. Spent by value in the
/// call that asked for it, and neither `Clone` nor `Copy`, so that none
/// outlives the answer it stands for.
pub(super) struct MoveRight(());

impl TieredTable {
    /// The right to move one record, or none while a checkpoint's walk is
    /// out: the copy would lie at or above the walk's cut, so no name of the
    /// image and no record of the log would hold its key (ADR-0260 D8).
    #[inline]
    pub(super) fn move_right(&self) -> Option<MoveRight> {
        // The planted canary gives the right out under a walk.
        let walk_out = self.space.walk_watermark().is_some();
        let barred = walk_out && !cfg!(inf_canary_move_under_turn);
        (!barred).then_some(MoveRight(()))
    }
}
