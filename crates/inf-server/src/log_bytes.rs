//! The **only** unsafe constructions in `inf-server` (M2-S08 ADR-0015 D4,
//! extended by M2-S10 ADR-0221 D10, M4.5-S31 ADR-0084 D3, M4.5-S34
//! ADR-0086 D4 and ADR-0225 D5; contract shape from ADR-0013 D1): erasing a sealed,
//! lease-guarded buffer's borrow lifetime so the kernel can read it after
//! the queueing borrow ends. Everything else in this crate is
//! `#![deny(unsafe_code)]`-clean; this module is the whole audit surface
//! (see `SAFETY.md`).
#![allow(unsafe_code)]

use inf_alloc::AlignedBox;
use inf_log::root::RootFrameLease;
use inf_log::{FrameLease, IckStream, SectionLease, StagingRing, TierOpView};
use inf_runtime::StableBytes;

/// Captures the sealed frame behind `lease` for a driver `LogWrite`.
///
/// The `FrameLease` is the stability proof (ADR-0013 D1): the staging
/// buffers are allocated once at `StagingRing::new` and admission never
/// lets a frame exceed their capacity, so the `Vec` never reallocates; the
/// sealed buffer is not reset until `release(lease)`, which the plane
/// calls only on the write's terminal completion (`LogWritten`/`Error`).
/// Callers hand the lease to the ledger's frame queue as they queue the
/// write (`GroupCommit::note_frame_queued`), which holds it until that
/// completion hands it back (`note_frame_written`) — the type system
/// enforces the lease's existence, the plane's REAP arm the timing.
pub(crate) fn sealed_frame(staging: &StagingRing, lease: &FrameLease) -> StableBytes {
    let bytes = staging.leased_frame(lease);
    // SAFETY: per the lease argument above — the pointee is stable (no
    // reallocation possible) and unmodified until the op's terminal
    // completion releases the lease held by the caller.
    unsafe { StableBytes::new(bytes) }
}

/// Captures a sealed checkpoint block behind `lease` for a driver
/// `LogWrite` on the `.ick` fd (M2-S10, ADR-0221 D10).
///
/// The `SectionLease` is the stability proof: `IckStream` seals a block by
/// swapping it out of the staging rotation — the leased buffer is never
/// appended to, never cleared, and never reallocated until
/// `release(lease)` (only the *other* buffer grows during the flight; a
/// `release` merely `clear()`s, retaining capacity). The plane stores the
/// lease in `Streaming::in_flight` and releases it only in the REAP arm
/// for the op's terminal completion (`LogWritten`/`Error`), and moving the
/// boxed `Streaming` state never moves the `Vec`'s heap storage.
pub(crate) fn ckpt_block(stream: &IckStream, lease: &SectionLease) -> StableBytes {
    let bytes = stream.leased_bytes(lease);
    // SAFETY: per the lease argument above — the pointee is stable and
    // unmodified until the op's terminal completion releases the lease
    // held in `Streaming::in_flight`.
    unsafe { StableBytes::new(bytes) }
}

/// Captures one tier-flush round op's window for a driver `LogWrite`
/// (M4.5-S31, ADR-0084 D3).
///
/// The round is the stability proof: windows are pool-owned buffers
/// inside the namespace's `TierFlush`, each reserved whole at the
/// pipeline's build and never reallocated — heap storage that never moves
/// when the owning structs move — staged once per round and never written
/// again (error retries resubmit byte-identical). They return
/// to the pool only in `finish_round`, which the plane calls strictly
/// after every op of the round reached a terminal completion (the
/// `FlushRound::pending` count in `tier_cell`), and a namespace dropped
/// mid-round parks whole in `round_drain` under the same rule.
pub(crate) fn tier_round_bytes(view: &TierOpView<'_>) -> StableBytes {
    // SAFETY: per the round argument above — the pointee is pool-owned,
    // heap-stable, and unmodified until `finish_round`, which is gated
    // on the terminal completion of every op in the round.
    unsafe { StableBytes::new(view.bytes()) }
}

/// Captures `len` bytes of the cell's zero window for a zero-fill
/// `LogWrite` (M4.5-S34, ADR-0086 D4).
///
/// The window is the stability proof: one `AlignedBox` owned by the
/// `DurableCell` for the cell's whole life — the zero window is zeroed
/// at birth and never written; the sentinel window (ADR-0090 A15) is
/// rewritten only between fills, before its op is pushed — so there is
/// no writer to race while an op is in flight, and the allocation never
/// moves. At most one fill slice is in flight per cell (`SegmentRotor`
/// hands out the next only after the previous `LogWritten`), and the box
/// outlives every op: a clean stop's `CellLoop::release` leaves the plane
/// to the process's end while one is in the ring.
pub(crate) fn zero_window(window: &AlignedBox, len: u32) -> StableBytes {
    let bytes = &window.bytes()[..len as usize];
    // SAFETY: per the window argument above — the pointee is immutable,
    // heap-stable for the cell's lifetime, and outlives the op.
    unsafe { StableBytes::new(bytes) }
}

/// Captures the sealed root frame behind `lease` for a driver `LogWrite`
/// on the root's fd (ADR-0225 D5).
///
/// The `RootFrameLease` is the stability proof: its bytes are one vector,
/// reserved whole at the lane's construction, which no state of the buffer
/// grows; a sealed frame has no writer; and the lease is freed only
/// by `release`. The root lane holds it by value from the push to the
/// chain's last completion, the sync token's, and between two pushes of
/// a held frame with no op in flight; it frees it at a landing, or at a
/// stop's close of a held frame, which is taken with no chain in flight.
pub(crate) fn root_frame(lease: &RootFrameLease) -> StableBytes {
    // SAFETY: per the lease argument above — the pointee is heap-stable
    // and unmodified until the chain's terminal completion, before which
    // the lane has no path that frees the lease.
    unsafe { StableBytes::new(lease.bytes()) }
}

/// A test driver's read of a pushed op's bytes: what the kernel would write.
/// Called inside the push of the op that carries `data`, where its lease is
/// held (`root_frame`'s argument), and copied out before that push returns.
#[cfg(test)]
pub(crate) fn pushed(data: &StableBytes) -> Vec<u8> {
    // SAFETY: the caller is the push of the op that carries `data`: the
    // lane holds the frame's lease across it, so the bytes are live, at
    // this address and unmodified for this read, which ends in the copy.
    unsafe { std::slice::from_raw_parts(data.as_ptr(), data.len() as usize) }.to_vec()
}

#[cfg(test)]
pub(crate) mod landing {
    /// Lands `bytes` in a cold read's buffer as the driver would, for a test
    /// rig that holds the op in the driver's place.
    pub(crate) fn land_read(buf: &inf_runtime::StableBytesMut, bytes: &[u8]) {
        assert!(bytes.len() <= buf.len() as usize, "the read overruns its window");
        // SAFETY: the pool's buffer stays leased to the op until the rig
        // records its completion, so it is live and nothing else reads or
        // writes it; the copy stays inside the op's window (asserted above).
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.as_mut_ptr(), bytes.len()) }
    }
}
