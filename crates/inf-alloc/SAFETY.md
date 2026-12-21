# SAFETY inventory — `inf-alloc`

One of the four audited unsafe-leaf crates. Every `unsafe` block in this crate is
listed here with its invariant and its test coverage. CI runs this crate's
unit tests under Miri.

| Location | Invariant | Coverage |
|----------|-----------|----------|
| `arena.rs::map_chunk` (`libc::mmap`) | anonymous private mapping, result checked against `MAP_FAILED` before use | unit tests + Miri (`storm_reconciles_byte_exact`) |
| `arena.rs::unmap_chunk` / `Drop` (`libc::munmap`) | base/len are exactly one live mapping owned by the arena; the entry is zeroed after unmap and its slot recycled by the next `map_chunk`, so a stale addr is always bounds-checked against the slot's *current* entry — the zeroed one (panic) or the successor's live mapping (a wrong read, never the dead pointer). No generation bits exist to close that ABA; the caller's index slot is updated in the step that frees | `huge_allocations_map_and_unmap`, `stale_huge_addr_panics_not_ub`, `stale_huge_addr_after_slot_recycle_reads_the_successor_never_a_dead_pointer`, `stale_huge_addr_after_a_smaller_recycle_panics` |
| `arena.rs::bytes`/`bytes_mut` (`from_raw_parts[_mut]`) | `offset.checked_add(len)` bounds-checked against the owning chunk's mapped length before the slice is formed (total: a `len` near `usize::MAX` cannot wrap under the bound; `bytes_refuses_a_wrapping_len` runs red on the plain add); `&self`/`&mut self` provide aliasing discipline; chunk memory lives until unmap/drop | whole arena test suite under Miri |
| `counting_allocator.rs::GlobalAlloc` (test/feature-only) | successful requests delegate the caller's pointer/layout contract unchanged to `System`; a thread-owned one-shot refusal returns null before delegation, preserving a failed realloc's old allocation; const TLS counters never allocate or unwind | `delegates_and_counts_allocations`, `refusal_is_one_shot_and_thread_owned`, `refused_realloc_preserves_original`, `freed_bytes_include_successful_realloc` + `inf-doc/tests/scalar_patch_alloc.rs`; Miri covers the unit-test arm |
| `pages.rs::host_page_bytes` (`libc::sysconf`) | no precondition; the result is asserted positive and a power of two before any range is rounded by it | every region and `pages` unit test on a host; not built under Miri |
| `pages.rs::release_pages` (`libc::madvise`) | the range is the host pages wholly inside the argument, rounded inward from its two ends; the argument is `&mut [MaybeUninit<T>]`, so the bytes are borrowed alone, no live value is in them, and whatever the kernel leaves there (zeros, the bytes as they were, a mapped file's) is a write the type allows, on any mapping; a refusal leaves the pages resident and is no error | `whole_pages_go_back_and_no_neighbours_byte_moves`, by `/proc/self/pagemap` on Linux and byte by byte outside the loan, with a canary for the call not made and one for the range rounded outward; under Miri the call de-initialises the slots instead, so a later read of one is an error |
| `region.rs::map_reservation` (`libc::mmap`, both cfg arms) | anonymous private mapping (PROT_NONE + NORESERVE; READ\|WRITE under Miri), no fixed address, result checked against `MAP_FAILED` before use | region unit tests under Miri (`commit_write_read_round_trip`, spans, recommit) |
| `region.rs::protect_read_write` / `release_and_protect_none` (`mprotect`/`madvise`) | syscall range rounded to host pages inside the live reservation (commit widens to the envelope, decommit shrinks to fully-covered host pages — identity on hosts whose page divides the region page); logical range asserted against the per-page commit bitmap by the callers; DONTNEED/FREE only on committed private anonymous pages; return codes asserted (a failed protect is a violated invariant, not an operating error) | Linux unit tests (`decommit_then_recommit_reuses_pages`, `commit_decommit_at_host_page_interior_offsets` — the latter exercises the 16 KiB-host rounding on macOS CI); elided under Miri (unsupported shims — the bitmap asserts still run) |
| `region.rs::bytes`/`bytes_mut` (`from_raw_parts[_mut]`) | offset+len bounds-checked against the reservation; touched pages committed (debug-asserted per page; release builds rely on the owner's watermark discipline, M4-S01); `&self`/`&mut self` provide aliasing discipline; mapping outlives the region | whole region test suite under Miri |
| `region.rs::Drop` (`libc::munmap`) | base/len are exactly the one live mapping created in `map_reservation`, owned for the region's lifetime | every region test's drop |
| `aligned.rs::AlignedPool::new` / `AlignedBox::new` (`alloc_zeroed`) | non-zero layout asserted before the call; result null-checked; zeroed so a never-filled buffer reads initialized bytes, never uninit | aligned unit tests under Miri |
| `aligned.rs::bytes`/`bytes_mut` (both types, `from_raw_parts[_mut]`) | id/len bounds-checked always-on before the offset is formed; allocation lives for the owner's lifetime; `&self`/`&mut self` provide aliasing discipline | aligned unit tests under Miri (`every_buffer_is_aligned_and_disjoint`) |
| `aligned.rs::Drop` (both types, `dealloc`) | ptr/layout are exactly the live allocation made in `new`, owned for the value's lifetime | every aligned test's drop |
| `aligned.rs::buffers_mut` (`from_raw_parts_mut`, M4-S08 registration pass) | base/total are exactly the live allocation made in `new`; `&mut self` makes the iterator the only borrow of any buffer; `chunks_exact_mut` yields disjoint slices | `buffers_mut_yields_disjoint_registration_slices` under Miri |

`buffer_pool` remains 100% safe code.

Lifecycle errors fail loudly in every pool: `Arena::free` panics
on a classed double free at the free-list head in every profile, and on one
deeper in the list under `debug_assertions` (a per-slot tag in bytes 8..16
of the freed slot, cleared on reuse); a huge double free panics on the
zeroed entry (`unmap_chunk`). `BufferPool::release` panics on a send's
buffer between its op's submission and its completion (`InFlight`), so a
buffer the kernel may still read is never leased again; the drivers' unsafe
reads of pool buffers rely on that custody, which `buffer_pool`'s
state-machine tests check under Miri.

Rules:
- New `unsafe` requires: an entry here, a `// SAFETY:` comment at the block
  (clippy `undocumented_unsafe_blocks` is `deny`), and a Miri-covered test.
- mmap-backed arena chunks (M0-S13): pointer provenance must stay within the
  mapped region; chunk lifetime outlives every `ArenaAddr` handed out —
  enforced by the arena owning all chunks for its own lifetime and `ArenaAddr`
  being meaningless without the owning arena.
