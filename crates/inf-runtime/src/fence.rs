//! The planted zero-index tax's fence (`inf_canary_zero_index_tax`, its
//! x86_64 build alone): `lfence` starts no later instruction until every
//! earlier one completes, so the work it brackets overlaps neither the work
//! before it nor the work after.

/// Issues `lfence`.
#[inline]
pub fn lfence() {
    // SAFETY: `_mm_lfence` needs SSE2, in the x86_64 baseline this module is
    // built for; it takes no operand and touches no memory.
    unsafe { core::arch::x86_64::_mm_lfence() };
}
