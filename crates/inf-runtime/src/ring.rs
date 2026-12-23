//! The shape of a cell's io_uring. Outside the driver, which exists only under the `uring`
//! feature, so its doctests run in every build.

use core::fmt;

use crate::limits::RING_BLOCK_MAX;

/// Bytes of one submission entry (`struct io_uring_sqe`).
const SQE_BYTES: u64 = 64;
/// Bytes of one completion entry (`struct io_uring_cqe`); a ring has two for each submission.
const CQE_BYTES: u64 = 16;
/// Bytes of the rings' head (`struct io_rings`), and of one entry of the submission index array.
const RINGS_HEAD_BYTES: u64 = 64;
const SQ_INDEX_BYTES: u64 = 4;
/// The least the kernel's page allocator gives.
const PAGE_BYTES: u64 = 4_096;

/// A ring's shape (ADR-0179 A1.1): its submission entries, and twice as many completion entries,
/// the kernel's default. `io_uring_setup` asks the page allocator for two blocks, each in one
/// piece, the submission entries and the rings. A shape with a block above [`RING_BLOCK_MAX`]
/// does not compile, so no ring asks for a block the kernel may refuse while memory is free.
///
/// ```
/// let shape = inf_runtime::RingEntries::of::<512>();
/// assert_eq!(shape.to_string(), "512 entries: two kernel blocks of 32 KiB");
/// ```
///
/// ```compile_fail,E0080
/// let shape = inf_runtime::RingEntries::of::<1024>();
/// assert_eq!(shape.to_string(), "1024 entries: two kernel blocks of 64 KiB");
/// ```
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RingEntries(u32);

impl RingEntries {
    /// The shape of `N` submission entries, `N` a power of two.
    #[must_use]
    pub const fn of<const N: u32>() -> RingEntries {
        const {
            assert!(N.is_power_of_two(), "a ring's entries: a power of two");
            let [submissions, rings] = RingEntries(N).blocks();
            assert!(submissions <= RING_BLOCK_MAX, "the submission entries' block: 32 KiB at most");
            assert!(rings <= RING_BLOCK_MAX, "the rings' block: 32 KiB at most");
        }
        RingEntries(N)
    }

    /// The submission entries.
    #[must_use]
    pub const fn submissions(self) -> u32 {
        self.0
    }

    /// Bytes of the ring's two blocks as the kernel sizes them, before it rounds each to a
    /// power of two of pages: the submission entries, and the rings.
    const fn blocks(self) -> [u64; 2] {
        let entries = self.0 as u64;
        let completions = 2 * entries * CQE_BYTES;
        [entries * SQE_BYTES, RINGS_HEAD_BYTES + completions + entries * SQ_INDEX_BYTES]
    }
}

/// The refusal line's form. A power of two of entries rounds both blocks to one size.
impl fmt::Display for RingEntries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [submissions, rings] = self.blocks();
        let block = submissions.max(rings).max(PAGE_BYTES).next_power_of_two();
        write!(f, "{} entries: two kernel blocks of {} KiB", self.0, block / 1_024)
    }
}

#[cfg(test)]
mod tests {
    use super::RingEntries;

    #[test]
    fn the_product_shape_is_two_blocks_of_order_three() {
        let shape = RingEntries::of::<512>();
        assert_eq!(shape.submissions(), 512);
        assert_eq!(shape.blocks(), [32_768, 18_496]);
        // The shape before it, by the same arithmetic: what the kernel refused.
        assert_eq!(RingEntries(4_096).blocks(), [262_144, 147_520]);
    }

    #[test]
    fn both_blocks_of_every_shape_round_to_the_size_its_line_names() {
        let line = |entries| RingEntries(entries).to_string();
        assert_eq!(line(1), "1 entries: two kernel blocks of 4 KiB");
        assert_eq!(line(64), "64 entries: two kernel blocks of 4 KiB");
        assert_eq!(line(128), "128 entries: two kernel blocks of 8 KiB");
        assert_eq!(line(512), "512 entries: two kernel blocks of 32 KiB");
        for entries in (0..=9).map(|power| 1 << power) {
            let rounded = RingEntries(entries).blocks().map(|b| b.max(4_096).next_power_of_two());
            assert_eq!(rounded[0], rounded[1], "{entries} entries");
        }
    }
}
