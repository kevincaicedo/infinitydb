# inf-server SAFETY inventory

`inf-server` is `#![deny(unsafe_code)]`; exactly one module opts out
(M2-S08, ADR-0015 D4). Any new `unsafe` here needs an ADR first.

## `src/log_bytes.rs` — `sealed_frame`

One `unsafe` block: `StableBytes::new` over the sealed staging frame for
`IoOp::LogWrite` (ADR-0013 D1). The contract is *the bytes stay live,
stable, and unmodified until the op's terminal completion*; the proof is
the staging `FrameLease` custody chain:

1. `StagingRing::new` allocates both frame buffers once with capacity
   `capacity_bytes`; admission (`stage`) never lets `frame_len` exceed it,
   so the backing `Vec` can never reallocate — the pointer is stable for
   the cell's lifetime.
2. `seal` hands the buffer out as a `FrameLease`; the buffer is not reset
   (and cannot be re-sealed — at most one lease exists) until
   `release(lease)`.
3. The plane hands the lease to the ledger's frame queue
   (`GroupCommit::note_frame_queued`) when it queues the `LogWrite`; the
   queue entry holds it until that op's `LogWritten`, where
   `note_frame_written` hands it back and the REAP arm releases it — after
   the kernel is done with the bytes. An `Error` fail-stops the cell with
   the lease still held, so the bytes are never reused.

Copying the frame into a pool buffer instead would cost a full-frame copy
per iteration (rejected in ADR-0013: the zero-copy seal is the point of
the staging design). Verified by: the S05/S06 integration harness
(`inf-log/tests/`) exercising the identical custody chain, the M2-S08
durable e2e tests, and byte-identical replay assertions.

## `src/log_bytes.rs` — `ckpt_block` (M2-S10, ADR-0221 D10)

Second `unsafe` block, same contract class: `StableBytes::new` over a
sealed checkpoint block (`IckStream` header/section/footer) for a driver
`LogWrite` on the `.ick` fd. The proof is the `SectionLease` custody
chain:

1. `IckStream` is a double-buffered section pair. Sealing (`begin` /
   `seal_section` / `finish`) swaps the sealed buffer out of the staging
   rotation; while leased it is never appended to, cleared, or
   reallocated — only the *other* buffer accepts records (and may grow;
   growth never touches the leased buffer's heap storage).
2. At most one lease exists (`IckStream` asserts it); `release(lease)`
   only `clear()`s — capacity and pointer retained.
3. The plane stores the lease in `ckpt::Streaming::in_flight` when it
   queues the write and releases it **only** in the REAP arm for that
   op's terminal completion (`LogWritten` or the ckpt-abort `Error`
   path) — after the kernel is done with the bytes.
4. The `Streaming` state is boxed; moving the box (phase transitions)
   moves the pointer, never the `Vec`s' heap storage.

Verified by: the inf-log `ckpt` round-trip/corruption suites, the
S10 store-integration tests (dirty-under-checkpoint digest equality), and
the durable e2e checkpoint test on real io_uring.

## `src/log_bytes.rs` — `tier_round_bytes` (M4.5-S31, ADR-0084 D3)

Third `unsafe` block, same contract class: `StableBytes::new` over one
tier-flush round op's aligned window for a driver `LogWrite` on a tier
file fd. The proof is the round custody chain:

1. Windows are pool-owned `Vec<u8>` buffers inside the namespace's
   `TierFlush` (`WindowPool`), each one allocation reserved whole when the
   pipeline is built, zeroed once at its first take inside that capacity
   and never reallocated or dropped before the pipeline: heap storage
   never moves when the owning structs move, and a window taken by a round
   is written exactly once at stage time — error retries resubmit the
   same bytes, never rewrite them.
2. Windows return to the pool only in `finish_round`, which the plane
   calls strictly after **every** op of the round reached a terminal
   completion (`FlushRound::pending == 0` in `tier_cell`, success and
   error paths alike); the inf-log custody test
   (`a_held_completion_reads_its_own_window_until_the_round_ends`) holds
   a completion while the pool's next user writes every free window.
3. A namespace dropped mid-round parks whole in `TierCell::round_drain`
   under the same pending gate, so teardown can never free a window the
   driver may still read.

Verified by: the inf-log reactor-round unit tests, the inf-store
seam-vs-reactor equivalence storm (`tiered_flush_reactor.rs`, the same
bytes in both drives' tier files), the crash-matrix cut-window tests, and the
`m4-tiered` DST scenario (full plane over the sim driver, power cuts
with rounds in flight).

## `src/log_bytes.rs` — `zero_window` (M4.5-S34, ADR-0086 D4)

Fourth `unsafe` block, same contract class: `StableBytes::new` over a
prefix of the cell's zero window for a zero-fill `LogWrite` on the next
segment's fd (the pre-zeroing that makes `O_DIRECT` write-through frames
fast). The proof is simpler than the lease chains above:

1. The window is one `inf_alloc::AlignedBox` (4 KiB-aligned, zeroed at
   birth) owned by `DurableCell` for the cell's whole life; nothing ever
   writes to it, so there is no writer to race — immutability is the
   stability argument.
2. `SegmentRotor::next_zero_slice` hands out at most one slice at a time
   and the next only after the previous slice's `LogWritten`
   (`note_zero_slice_written`), so every op's terminal completion
   precedes the next submission.
3. The box is freed with the durable plane, and no end of a cell's thread
   frees the plane over an op in its ring: a clean stop's
   `CellLoop::release` frees it after the ring is closed, or leaves it to
   the process's end while a file write or read is in flight; a panic
   ends the process before the cell's loop or plane drops
   (`EndsOnPanic`); every other end is the process's exit, which runs no
   destructor.

Verified by: the segment-lifecycle direct-mode tests (tempdir, real
`O_DIRECT`), the `m2-durable` DST scenarios with `Direct` segments on
the sim disk (zero-fill slices, barrier, power cuts in between), and the
crash-matrix `fua_in_flight` rows.

## `src/log_bytes.rs` — `root_frame` (ADR-0225 D5)

Fifth `unsafe` block, same contract class: `StableBytes::new` over a
sealed root frame for the `LogWrite` of the root lane's chain. The proof
is the lease's custody in the lane's states:

1. The bytes are one `Vec<u8>` (`inf_log::root::RootFrameBuffer`),
   reserved whole at the lane's construction: no state of the buffer
   grows or shrinks it, so it never reallocates, and moving the lane's
   state moves the vector's three words and never its heap storage. A
   vector, not a boxed slice: moving a box is a use of its unique pointer,
   which ends the address a driver op took from it.
2. A sealed frame has no writer: `seal` consumes the whole frame, and
   `RootFrameLease` offers no mutable access, so a resend pushes the same
   bytes.
3. The lease is freed only by `release` or with the state that owns it.
   The lane holds it by value in `FrameSent` from the push to the sync
   token's completion, and in `FrameOwed` between two pushes, with no op
   in flight. It frees it at a landing, and at a stop's close of a held
   frame, which is taken from `FrameOwed` alone. The sync token's is the
   chain's last completion, and the lane asserts the write token's before
   it (`FrameSent::read`): a chain ends by a `SyncEnded` and nothing else.
4. A lane is dropped as its cell's plane is: no end of a cell's thread
   frees the plane over an op in its ring (`zero_window`, point 3). A
   panic's unwind frees a deeper frame's locals before `EndsOnPanic` ends
   the process, so no call takes a chain in flight out of the lane and
   then runs what can panic: `reap` reads a completion in place and
   asserts there, and `step` moves a sent state and calls nothing.

No plane starts a lane yet, so point 4 has no site to read: the change
that gives the lane its owner holds it in the plane, and says so here.

Verified by: the lane's table test and its property test against a
plain reference (`root_lane::tests`), which push every frame through
this construction and read the op's length; no kernel reads the bytes
until a plane starts a lane.

`pushed`, a test's alone (`cfg(test)`), is the sixth block: a test
driver's read of an op's bytes, as a kernel's write reads them. It is
called inside the push of the op that carries them, where point 3 holds
the lease, and copies them out before that push returns; the cell's root
tests write a simulated file with it (`root_cell::tests`).

## `src/log_bytes.rs` — `landing::land_read` (`#[cfg(test)]`)

- **What:** a test rig that stands in for the driver copies the disk's bytes
  into a `TierRead`'s buffer.
- **Why it is sound:** the buffer is leased to the op from its issue until
  the rig records its completion (`ColdReads::record_completion`), so nothing
  else reads or writes it meanwhile; the copy is asserted to fit the window.
- **Reach:** no shipping build compiles it.
