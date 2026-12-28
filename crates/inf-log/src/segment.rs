//! Segment lifecycle (M2-S02): `seg-NNNNNN.ilog` files preallocated and
//! rotated off the hot path, sealed at a size (or optional time) bound,
//! owned by exactly one cell (L1).
//!
//! The load-bearing property: the *next* segment is created and
//! preallocated in a MAINTAIN slice ([`SegmentRotor::maintain`]) well
//! before the active one seals, so rotation on the append path is a
//! pointer swap. Preallocation failure surfaces **before** any write needs
//! the space (`ENOSPC` discipline): [`SegmentRotor::space_exhausted`] tells
//! the store layer to stop admitting durable writes with a named error
//! while memory namespaces continue untouched (degrade loudly, never
//! corrupt).
//!
//! Appends use a two-step protocol that makes base/bytes mismatches
//! unrepresentable: [`SegmentRotor::begin_frame`] performs any rotation
//! and reserves the frame's base LSN (returned in a must-use
//! [`FrameSlot`]), the caller finalizes its `FrameBuilder` against
//! `slot.first_record_lsn()` under `slot.layout()`, then
//! [`SegmentRotor::commit_frame`] writes the bytes at the reserved base.
//!
//! **I/O mode and barrier class** (M4.5-S34, ADR-0086): every segment
//! carries the [`SegmentIoMode`] it was created with. `Direct` segments
//! take 4 KiB-aligned v3 frames and, once **pre-zeroed**, write-through
//! (FUA-class) barriers. Pre-zeroing is the rotor's job and runs through
//! the driver (never a blocking write on the cell): the plane pulls zero
//! slices from [`SegmentRotor::next_zero_slice`], reports each
//! completion, issues the zero-fill barrier the rotor asks for, and the
//! next segment becomes *ready*. Pre-zeroed is **read, never
//! remembered** — `SegmentFile::fully_allocated` at every create/open —
//! so a sparse tail or a lost barrier degrades loudly to FLUSH-class
//! barriers instead of silently entering the unwritten-extent trap.

use core::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crate::frame::{FRAME_ALIGN, FRAME_HEADER_LEN, FrameBuilder, FrameLayout, FrameStamp};
use crate::fs::{SegmentDir, SegmentFile, SegmentFs, SegmentIoMode};
use crate::geometry::LogGeometry;
use crate::lsn::{Lsn, SegmentId};
use crate::scan::SegmentScan;

pub const DEFAULT_SEGMENT_BYTES: u32 = 256 << 20;

/// Default largest padded frame written write-through on a `Direct`
/// segment (ADR-0086 D1/D7): the reference device's probed crossover sits
/// between 256 KiB (FUA still 4× cheaper than FLUSH) and 1 MiB (FUA
/// loses); `io-properties.toml` overrides it per device.
pub const DEFAULT_FUA_MAX_FRAME_BYTES: u32 = 256 << 10;

/// Bytes per driver-ridden zero-fill write (ADR-0086 D4): large enough
/// to run near the device's sequential rate, small enough that a
/// write-through frame queued behind one slice waits ~0.25 ms and a
/// not-ready rotation waits at most one slice completion. The first
/// dev-tier A/B ran 1 MiB slices unpaced and paid for it in `always` p99
/// (8 → 19–23 ms at 4 cells): the zero-fill burst is background I/O on
/// the same device as the barrier.
pub const ZERO_FILL_SLICE_BYTES: u32 = 256 << 10;

/// Zero-fill head start (ADR-0086 D4 pacing): while the active segment
/// is pre-zeroed, the next segment's fill cursor may run ahead of
/// `2 × active.written + ZERO_FILL_HEAD_START` and no further — the fill
/// finishes at half the active segment's life with 2× headroom over the
/// log's own rate, spread across it instead of a burst. Derived from
/// bytes, not tuned from a clock (L7-neutral). An active segment that is
/// *not* pre-zeroed (a fresh cell, a reopened sparse tail, a not-ready
/// rotation) fills unpaced: the FLUSH class it is running costs more
/// than the burst.
pub const ZERO_FILL_HEAD_START: u32 = 16 << 20;

/// Recycle-pool bound (ADR-0090 D1, A7.2 as amended 2026-08-22): one
/// pooled segment per cell is the product default — campaign F measured
/// the one-slot arm at 2.20 → 1.42 accounted host bytes per log byte and
/// p99 0.20× with every correctness row green; its recovery gate was
/// non-discriminating (A6) and is S39d's question, not this constant's.
/// `0` = off (`infinityd --no-segment-recycle`, the A/B baseline arm).
pub const DEFAULT_RECYCLE_SLOTS: u8 = 1;

/// How the MAINTAIN prealloc behaves when recycling is on and the pool is
/// empty at rotation (ADR-0090 D9 as built, A8).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PreallocPolicy {
    /// Create a fresh next segment in the first MAINTAIN slice after
    /// rotation (the pre-D9 path byte-for-byte; `--recycle-wait off`).
    Immediate,
    /// Re-check the pool each slice until the active segment holds
    /// `bound` bytes, then fall back to a fresh prealloc. The miss the
    /// pool pays today is a *phase* (the feeding truncation lands 1–3 s
    /// into the new segment's life), so a bounded wait removes it where a
    /// larger pool only masks it.
    WaitForPool { bound: PoolWaitBound },
}

/// Where a pool wait expires, as a power-of-two fraction of the segment —
/// a fraction rather than bytes so one policy serves the 16 KiB sim
/// segments and the 256 MiB product ones alike.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PoolWaitBound {
    /// `segment_bytes / 4` — the D9 hypothesis (≈ 3.7 s at the row's rate,
    /// far beyond the 1–3 s feed slip; 75 % of the segment stays as
    /// ENOSPC admission headroom).
    Quarter,
    /// `segment_bytes / 8` — the amendment path if the fallback fill
    /// misses the rotation under `Quarter` (`rotations_unzeroed` rises).
    Eighth,
}

impl PoolWaitBound {
    /// The wait's expiry in bytes of the active segment. Exact: every
    /// `Direct` segment size is a multiple of `FRAME_ALIGN` (4 KiB).
    #[must_use]
    pub const fn bytes(self, segment_bytes: u32) -> u32 {
        segment_bytes / self.divisor()
    }

    /// The segment is this many waits long.
    pub(crate) const fn divisor(self) -> u32 {
        match self {
            PoolWaitBound::Quarter => 4,
            PoolWaitBound::Eighth => 8,
        }
    }
}

impl PreallocPolicy {
    /// The product default (ADR-0090 A8): wait up to a quarter segment.
    pub const DEFAULT: PreallocPolicy =
        PreallocPolicy::WaitForPool { bound: PoolWaitBound::Quarter };

    /// Parse the `--recycle-wait` spelling: `off | quarter | eighth`.
    #[must_use]
    pub fn parse(text: &str) -> Option<PreallocPolicy> {
        match text {
            "off" | "immediate" => Some(PreallocPolicy::Immediate),
            "quarter" => Some(PreallocPolicy::WaitForPool { bound: PoolWaitBound::Quarter }),
            "eighth" => Some(PreallocPolicy::WaitForPool { bound: PoolWaitBound::Eighth }),
            _ => None,
        }
    }
}

impl fmt::Display for PreallocPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PreallocPolicy::Immediate => f.write_str("off"),
            PreallocPolicy::WaitForPool { bound: PoolWaitBound::Quarter } => f.write_str("quarter"),
            PreallocPolicy::WaitForPool { bound: PoolWaitBound::Eighth } => f.write_str("eighth"),
        }
    }
}

/// File name of a segment: `seg-{:06}.ilog` (wider ids grow digits
/// naturally; the parser accepts 6–10 digits).
#[must_use]
pub fn segment_file_name(id: SegmentId) -> String {
    format!("seg-{:06}.ilog", id.0)
}

/// Strict parse of a segment file name. Accepts `seg-<6..=10 digits>.ilog`
/// with a value fitting `u32`; any leading-zero padding parses (so a
/// non-canonically padded duplicate is *detected* as a duplicate id by the
/// boot scan, not skipped). Returns `None` for anything else.
#[must_use]
pub fn parse_segment_file_name(name: &str) -> Option<SegmentId> {
    let digits = name.strip_prefix("seg-")?.strip_suffix(".ilog")?;
    if !(6..=10).contains(&digits.len()) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    u32::try_from(digits.parse::<u64>().ok()?).ok().map(SegmentId)
}

impl SegmentIoMode {
    /// How a frame sealed on a segment of this mode lies on the device
    /// (ADR-0086 D3): a `Buffered` segment packs (v2), an `O_DIRECT` one
    /// aligns (v3). The one place the mode picks the layout: the active
    /// segment, the segment a rotation lands on and the largest frame a
    /// geometry admits (`max_sealed_frame_bytes`) all read it here.
    #[must_use]
    pub const fn layout(self) -> FrameLayout {
        match self {
            SegmentIoMode::Buffered => FrameLayout::Packed,
            SegmentIoMode::Direct => FrameLayout::Aligned,
        }
    }
}

/// Lifecycle configuration. Values are per-cell config (M2 plan §4);
/// time-based sealing ships default-off (the M2 cut line — size sealing is
/// the load-bearing path).
#[derive(Copy, Clone, Debug)]
pub struct SegmentConfig {
    /// Preallocation size and seal threshold.
    pub segment_bytes: u32,
    /// Seal the active segment once this many milliseconds have passed
    /// since its first append (checked in MAINTAIN). `None` = size-only.
    /// Synchronous tier only: `maintain_deferred` never time-seals (the
    /// M2 cut line — no `DurableConfig` knob sets it).
    pub seal_after_ms: Option<u64>,
    /// I/O mode of every segment created from here on (ADR-0086 D1).
    /// `Buffered` is the M2 path byte-for-byte and the default until the
    /// reference-box A/B; under `Direct`, [`LogGeometry::new`] refuses a
    /// `segment_bytes` that is not a multiple of [`FRAME_ALIGN`].
    pub io_mode: SegmentIoMode,
    /// Largest padded frame written write-through on a pre-zeroed
    /// `Direct` segment; larger frames keep the linked fdatasync (the
    /// device-probed crossover, ADR-0086 D7).
    pub fua_max_frame_bytes: u32,
    /// Segment recycling (M4.5-S39b, ADR-0090 D1): how many sealed,
    /// pre-zeroed `Direct` segments the rotor may keep below the MANIFEST
    /// floor instead of unlinking them, to become the next segments by
    /// rename — the zero-fill paid once per generation. `0` = off (every
    /// covered segment is unlinked, the pre-S39b path byte-for-byte);
    /// the default is [`DEFAULT_RECYCLE_SLOTS`]. Disk attribution is
    /// `recycle_slots × segment_bytes` at most (`recycle_pool_bytes`).
    pub recycle_slots: u8,
    /// What the prealloc does with an empty pool (ADR-0090 D9): wait,
    /// bounded, for the feeding truncation, or create at once. Moot when
    /// `recycle_slots == 0` or the mode is `Buffered`.
    pub prealloc: PreallocPolicy,
}

impl Default for SegmentConfig {
    fn default() -> Self {
        SegmentConfig::DEFAULT
    }
}

impl SegmentConfig {
    /// The shipped segment: 256 MiB `Buffered`, size-sealed, one recycle
    /// slot (inert until `Direct`), the bounded pool wait.
    pub const DEFAULT: SegmentConfig = SegmentConfig {
        segment_bytes: DEFAULT_SEGMENT_BYTES,
        seal_after_ms: None,
        io_mode: SegmentIoMode::Buffered,
        fua_max_frame_bytes: DEFAULT_FUA_MAX_FRAME_BYTES,
        recycle_slots: DEFAULT_RECYCLE_SLOTS,
        prealloc: PreallocPolicy::DEFAULT,
    };

    /// `W`: the bytes of the active segment past which this rotor never
    /// waits for its pool (ADR-0221 D3). The policy's bound where a wait
    /// can start at all (`Direct`, recycling on, no time seal), else 0.
    /// The one reading of the bound: the wait's start, its expiry and row
    /// 5 of [`LogGeometry::new`] take it here, so a wait never outlasts
    /// the room the geometry left for it.
    #[must_use]
    pub const fn pool_wait_bytes(self) -> u32 {
        match self.pool_wait() {
            Some(bound) => bound.bytes(self.segment_bytes),
            None => 0,
        }
    }

    /// The bound a pool wait runs to, where one can start at all.
    pub(crate) const fn pool_wait(self) -> Option<PoolWaitBound> {
        match (self.prealloc, self.io_mode) {
            (PreallocPolicy::WaitForPool { bound }, SegmentIoMode::Direct)
                if self.recycle_slots > 0 && self.seal_after_ms.is_none() =>
            {
                Some(bound)
            }
            (
                PreallocPolicy::WaitForPool { .. },
                SegmentIoMode::Direct | SegmentIoMode::Buffered,
            )
            | (PreallocPolicy::Immediate, SegmentIoMode::Direct | SegmentIoMode::Buffered) => None,
        }
    }
}

/// Non-recoverable fsync failure (§8.4, the fsyncgate rule): once an
/// fsync-class operation fails, the covered bytes may or may not be
/// durable and the page cache can no longer be trusted — the cell must
/// fail-stop. **No caller may catch this and continue**; CI greps for this
/// type in non-fatal match arms (M2 §3.3, enforced from M2-S17).
#[derive(Debug)]
// fsync-fail-stop-allow: the type itself — an fsync failure's identity; constructed only in this
// file
pub struct FsyncFailed {
    pub segment: SegmentId,
    pub source: io::Error,
}

// fsync-fail-stop-allow: Display for the typed error: renders, never recovers
impl fmt::Display for FsyncFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FATAL: fsync failed on {} — cell must stop: {}", self.segment, self.source)
    }
}

// fsync-fail-stop-allow: Error::source for the typed error: renders the chain, never recovers
impl std::error::Error for FsyncFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Typed lifecycle failures. `NoSpace` is the documented admission error
/// for durable namespaces; `Fsync` is fatal (see [`FsyncFailed`]).
#[derive(Debug)]
pub enum LogError {
    /// Segment space could not be reserved (`ENOSPC`): durable writes must
    /// be refused until space returns; memory namespaces are unaffected.
    NoSpace {
        segment: SegmentId,
    },
    /// Rotation is due but the next segment has a zero-fill slice or
    /// barrier in flight (ADR-0086 D4): the frame waits one completion.
    /// Retryable — the LOG step returns and re-tries next iteration.
    NextNotReady {
        segment: SegmentId,
    },
    // fsync-fail-stop-allow: the LogError variant declaration
    Fsync(FsyncFailed),
    Io {
        segment: SegmentId,
        source: io::Error,
    },
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LogError::NoSpace { segment } => {
                write!(f, "no space to preallocate {segment}: durable writes refused")
            }
            LogError::NextNotReady { segment } => {
                write!(f, "next segment {segment} has a zero-fill op in flight: frame waits")
            }
            // fsync-fail-stop-allow: Display arm: renders the failure, never handles it
            LogError::Fsync(err) => err.fmt(f),
            LogError::Io { segment, source } => write!(f, "log I/O error on {segment}: {source}"),
        }
    }
}

impl std::error::Error for LogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            // fsync-fail-stop-allow: Error::source arm: hands out the io::Error, never handles it
            LogError::Fsync(err) => Some(err),
            LogError::Io { source, .. } => Some(source),
            LogError::NoSpace { .. } | LogError::NextNotReady { .. } => None,
        }
    }
}

/// Reservation for exactly one frame append, produced by
/// [`SegmentRotor::begin_frame`]. Not `Copy`/`Clone`: one reservation, one
/// commit. `len` is the **on-device** length (padding included under
/// [`FrameLayout::Aligned`]); `barrier` is the class this frame may use.
#[derive(Debug)]
#[must_use = "a reserved frame slot must be committed"]
pub struct FrameSlot {
    base: Lsn,
    len: u32,
    layout: FrameLayout,
    write_through_ok: bool,
}

impl FrameSlot {
    /// LSN of the frame's first byte (its position in the segment).
    #[must_use]
    pub fn base(&self) -> Lsn {
        self.base
    }

    /// LSN of the first *record* — what `FrameBuilder::finalize` takes.
    #[must_use]
    pub fn first_record_lsn(&self) -> Lsn {
        self.base.advance(FRAME_HEADER_LEN as u32)
    }

    /// On-device frame length (padding included) — the append-cursor
    /// advance and the exclusive end the frame's barrier covers.
    #[must_use]
    #[allow(clippy::len_without_is_empty)] // a reservation is never empty
    pub fn len(&self) -> u32 {
        self.len
    }

    /// The layout the frame must be sealed under (the active segment's).
    #[must_use]
    pub fn layout(&self) -> FrameLayout {
        self.layout
    }

    /// True when this frame may be written write-through (ADR-0086 D1):
    /// the active segment is `Direct` **and** pre-zeroed, and the padded
    /// frame is inside `fua_max_frame_bytes`. Otherwise a due sync rides
    /// the linked fdatasync.
    #[must_use]
    pub fn write_through_ok(&self) -> bool {
        self.write_through_ok
    }
}

/// A frame reserved on a segment fits it (ADR-0191 D4): `len`, the frame's
/// largest on-device length in its rotor (`padded_bound`), is at most the
/// segment's `segment` bytes. The staging ring seals at most its capacity
/// (`StagingRing::stage`); the ring and the rotor are built from one
/// geometry, by construction and not by type (the server builds a cell's
/// rotor and its ring from one configuration); and that geometry holds a
/// segment of at least two of the largest frame its capacity seals under the
/// configured mode (`LogGeometry::new`, row 5), so no sealed frame reaches
/// the other branch.
/// Release, not debug: a frame reserved past the preallocation is written
/// past it, and recovery's scan, the recycle sentinel's block and the
/// reorder arithmetic no longer describe the file. The compare is the one
/// the reservation always made, and the message carries no operands: a
/// formatted message would keep both on the stack of every reservation.
fn assert_frame_fits(len: u32, segment: u32) {
    assert!(len <= segment, "frame exceeds the segment: the staging ring sealed past its geometry");
}

/// A segment leaving the rotor under **deferred seal** (M2-S05, ADR-0013
/// D4): rotation on the reactor tier must not fsync inline (a synchronous
/// fdatasync of up to one everysec window of dirty bytes is exactly the
/// foreground stall the S02 rotation AC forbids). The handoff carries the
/// old segment's write handle so the plane can issue the seal fdatasync
/// through `BackendDriver`; the commit ledger holds the file and drops it
/// when the sync completes — the seal is real, and the last write handle
/// gone, at the same moment. The rotor itself retains no path to the
/// segment either way.
#[derive(Debug)]
#[must_use = "a deferred seal must be fsynced through the driver and its handle held until Synced"]
pub struct SealHandoff<File> {
    segment: SegmentId,
    file: File,
    end_offset: u32,
}

impl<File: SegmentFile> SealHandoff<File> {
    #[must_use]
    pub fn segment(&self) -> SegmentId {
        self.segment
    }

    /// Exclusive end of the sealed segment's valid bytes, what the seal
    /// fsync covers. At 0 the segment holds none, and the watermark does not
    /// move to its start (ADR-0243 D6).
    #[must_use]
    pub fn end_offset(&self) -> u32 {
        self.end_offset
    }

    /// The fd the seal fdatasync targets (`None` only on in-memory tiers,
    /// which never reach the reactor path).
    #[must_use]
    pub fn raw_fd(&self) -> Option<std::os::fd::RawFd> {
        self.file.raw_fd()
    }

    /// A handoff without a rotation, for ledger unit tests only.
    #[cfg(test)]
    pub(crate) fn for_test(segment: SegmentId, file: File, end_offset: u32) -> SealHandoff<File> {
        SealHandoff { segment, file, end_offset }
    }
}

/// What [`SegmentRotor::begin_frame_deferred`] yields: the reserved frame
/// slot plus, when rotation happened, the deferred seal to fsync through
/// the driver (ADR-0013 D4).
pub type DeferredBegin<File> = (FrameSlot, Option<SealHandoff<File>>);

/// Lifecycle counters (cell-local, no atomics — L1). `inline_preallocs`
/// counts the slow path where rotation found no ready next segment; under
/// a healthy MAINTAIN cadence it stays zero.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct RotorStats {
    pub rotations: u64,
    pub preallocs: u64,
    pub inline_preallocs: u64,
    pub prealloc_failures: u64,
    pub time_seals: u64,
    /// Zero bytes written to pre-zero `Direct` segments (ADR-0086 D4) —
    /// the second write of every direct log byte, disclosed.
    pub zero_fill_bytes: u64,
    /// Rotations onto a `Direct` segment whose zero-fill had not finished
    /// (the active filled first): the segment runs FLUSH-class barriers.
    pub rotations_unzeroed: u64,
    /// Class-upgrade rotations (a pre-zeroed segment was ready while the
    /// active one was not) — how a fresh or recovered cell converges.
    pub rotations_upgrade: u64,
    /// A packed (v2, unaligned) tail reopened `Buffered` under a `Direct`
    /// rotor (ADR-0086 D4 as amended): the FLUSH→FUA transition on an
    /// existing log keeps packing until the next rotation instead of
    /// inserting alignment slack the reader cannot cross. 0 or 1 per boot.
    pub reopened_packed_tails: u64,
    /// Next segments produced by renaming a pooled sealed segment
    /// (ADR-0090 D1) — each one a zero-fill not paid.
    pub segments_recycled: u64,
    /// Preallocs that found the pool empty while recycling was on and
    /// the class was `Direct` — the zero-fill that follows is the miss's
    /// cost (`zero_fill_bytes`).
    pub recycle_misses: u64,
    /// Pooled segments that could not be reused as ready: the open or
    /// rename failed (fresh prealloc instead; the file keeps its old
    /// name for boot GC) or the file read not fully allocated at reuse
    /// (ADR-0086 D4: read, never assumed — it fills).
    pub recycle_fallbacks: u64,
    /// Covered sealed segments offered to a full pool (unlinked as before).
    pub recycle_pool_full: u64,
    /// Recycle sentinels written or issued (ADR-0090 A15): one per take
    /// of a fully allocated pooled file — the witness that keeps a
    /// recycled file's residue provable at every data end.
    pub recycle_sentinels: u64,
    /// Pool waits begun (ADR-0090 D9): rotations whose pool was empty and
    /// whose prealloc was eligible to wait. Each ends exactly once, as
    /// `recycle_waits_satisfied` or `recycle_waits_expired`.
    pub recycle_waits_started: u64,
    /// Waits the pool fed before the bound — the miss D9 removes. A fed
    /// wait whose take then fell back (`recycle_fallbacks`) ends here
    /// too: the pool delivered; what became of the file is the other row.
    pub recycle_waits_satisfied: u64,
    /// Waits that reached the bound and fell back to a fresh prealloc —
    /// each one a `recycle_miss` and a segment of zero-fill.
    pub recycle_waits_expired: u64,
    /// The largest `active.written` at which any wait ended — how deep
    /// into a segment the pool's feed arrives at the row's cadence.
    pub recycle_wait_active_bytes_max: u64,
}

/// What one MAINTAIN slice did (observability + tests).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct MaintainReport {
    pub preallocated: Option<SegmentId>,
    pub prealloc_failed: bool,
    pub time_sealed: bool,
}

struct ActiveSegment<File> {
    id: SegmentId,
    file: File,
    written: u32,
    first_append_at_ms: Option<u64>,
    io_mode: SegmentIoMode,
    /// Every byte backed by written storage (ADR-0086 D4) — read at
    /// create/open, never assumed. Decides write-through eligibility.
    prezeroed: bool,
}

impl<File> ActiveSegment<File> {
    fn layout(&self) -> FrameLayout {
        self.io_mode.layout()
    }
}

/// Where a preallocated next segment stands on its way to ready
/// (ADR-0086 D4). `Buffered` segments are born `Ready { prezeroed: false }`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum NextState {
    /// Zero slices are being written through the driver; `in_flight` is
    /// the length of the slice awaiting its `LogWritten` (0 = none).
    Filling {
        cursor: u32,
        in_flight: u32,
    },
    /// Every zero byte landed; the barrier is owed (the plane registers
    /// and issues it).
    AwaitBarrier,
    /// The barrier is in flight.
    BarrierInFlight,
    Ready {
        prezeroed: bool,
    },
}

struct NextSegment<File> {
    id: SegmentId,
    file: File,
    io_mode: SegmentIoMode,
    state: NextState,
    /// `active.written` when this segment was created (ADR-0090 A8): the
    /// zero-fill pacing runs from here, so a fallback created at the
    /// wait's bound keeps ADR-0086 D4's 16 MiB head start instead of
    /// bursting the whole deferred allowance at once. 0 for an immediate
    /// prealloc — byte-identical to the pre-D9 pacing.
    fill_origin: u32,
    /// What the fill writes (ADR-0090 A15): zeros for a fresh file, the
    /// one-block sentinel for a recycled one.
    fill: FillSource,
}

/// Where the MAINTAIN prealloc stands while `next` is absent (ADR-0090
/// D9 as built, A8). Reset to `Immediate` at every rotation: each
/// generation decides afresh.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Prealloc {
    /// The next slice preallocates — pool first, else the wait or fresh.
    Immediate,
    /// The pool was empty at rotation and the wait was eligible: each
    /// slice re-checks the pool until `active.written` reaches the bound.
    WaitingForRecycle,
    /// The wait expired (or was never eligible) and the fresh path owns
    /// this generation; a pool arrival now is kept for the next one. A
    /// fresh prealloc that failed with `NoSpace` retries from here
    /// without a second wait or a second miss. `fill_origin` is where the
    /// fallback's zero-fill paces from: 0 when no wait ran (the pre-D9
    /// pacing, byte-identical), the active cursor at expiry otherwise.
    FreshFallback { fill_origin: u32 },
}

/// One fill write for the plane to issue (ADR-0086 D4): `fd` of the
/// next segment, absolute `offset`, `len` bytes — zeros from the cell's
/// aligned zero window, or the recycle sentinel image (ADR-0090 A15).
/// `offset` is the `u32` segment cursor it is built from, so its
/// `LogWrite` position converts totally (ADR-0167 D2).
#[derive(Copy, Clone, Debug)]
pub struct ZeroSlice {
    pub fd: std::os::fd::RawFd,
    pub offset: u32,
    pub len: u32,
    pub source: FillSource,
}

/// What a fill slice carries (ADR-0090 A15): the pre-zeroing of a fresh
/// segment, or the one-block sentinel a recycled file gets at take time
/// — a v3 frame stamped for the file's **old** id in its last block, so
/// the residue stays provable whatever the next life's data end
/// (`build_recycle_sentinel`).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum FillSource {
    Zeros,
    RecycleSentinel { old: SegmentId },
}

/// The key of the recycle sentinel's one record — a `Delete` no client
/// would name, so a misreplay (impossible: a foreign frame never
/// replays) would change nothing.
pub const RECYCLE_SENTINEL_KEY: &[u8] = b"INF-RECYCLE-SENTINEL";

/// The recycle sentinel image (ADR-0090 A15): one [`FRAME_ALIGN`]-byte v3
/// frame for the last block of a `segment_bytes` file, stamped for the
/// file's old id `old` at its own offset — self-located under the old
/// name, foreign under every later one. Built into `builder` (sized for
/// one block, so the bytes are an aligned `O_DIRECT` source); returns
/// the padded frame.
///
/// `segment_bytes` is a recycling rotor's segment size. Recycling runs on
/// `Direct` segments only (ADR-0090 D1), and a `Direct` geometry holds the
/// size at a multiple of [`FRAME_ALIGN`] of at least one block (rows 4 and
/// 5 of [`LogGeometry::new`]), so the block's base, `segment_bytes −
/// FRAME_ALIGN`, is exact; a debug build checks it.
pub fn build_recycle_sentinel(
    builder: &mut FrameBuilder,
    old: SegmentId,
    segment_bytes: u32,
) -> &[u8] {
    let base = recycle_sentinel_base(segment_bytes);
    builder.reset();
    builder.append(&crate::record::RecordView::Delete {
        ns: crate::record::NsId(0),
        key: RECYCLE_SENTINEL_KEY,
    });
    let first = Lsn::new(old, base + FRAME_HEADER_LEN as u32);
    let stamp = FrameStamp { epoch: 1, seq: 1, covered_lsn: 0 };
    let image = builder.finalize(first, stamp, FrameLayout::Aligned);
    debug_assert_eq!(image.len(), FRAME_ALIGN as usize, "the sentinel is one block");
    image
}

/// The sentinel's block: the segment's last (ADR-0090 A15). Its input is
/// proven, not a caller's claim: both sentinel sites exist only for a
/// pooled file, which only a recycling rotor takes, and recycling is
/// `recycle_slots > 0` under `Direct` (ADR-0090 D1), where the geometry
/// makes `segment_bytes` aligned and at least one block (ADR-0191 D1).
fn recycle_sentinel_base(segment_bytes: u32) -> u32 {
    debug_assert!(segment_bytes >= FRAME_ALIGN, "a recycled segment holds its sentinel block");
    debug_assert!(segment_bytes.is_multiple_of(FRAME_ALIGN), "a recycled segment is aligned");
    segment_bytes - FRAME_ALIGN
}

/// What the rotor remembers of a sealed segment (ADR-0090 D1): its id and
/// whether every byte of it was backed by written storage when it was
/// active — the fact that makes it a recycling candidate. Read from the
/// file at activation (ADR-0086 D4), carried here, and **re-read** at
/// reuse.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct SealedMeta {
    pub id: SegmentId,
    pub prezeroed: bool,
}

/// A covered sealed segment kept for reuse (ADR-0090 D1): the file still
/// sits in the log dir under its old name, below the MANIFEST floor (boot
/// GC re-collects it as stale if a crash intervenes).
#[derive(Clone, PartialEq, Eq, Debug)]
struct PooledSegment {
    id: SegmentId,
    path: PathBuf,
}

/// A sourced next file (`prealloc_source`): the created or taken handle
/// and, for a pool take, the pooled file's old id (the sentinel's stamp).
type Sourced<File> = (Result<File, LogError>, Option<SegmentId>);

/// What the pool answered a prealloc for the next id (ADR-0090 D1, A14).
enum PoolTake<File> {
    /// Recycling off, or the pool empty — a miss (the caller may wait).
    Empty,
    /// The oldest pooled file, opened under its old name `old` and
    /// renamed to the next id.
    Taken { file: File, old: SegmentId },
    /// The pooled file could not be opened or renamed. It still carries
    /// its below-floor name (an orphan for boot GC), so the next id is
    /// free and the generation falls back to a fresh prealloc.
    Failed,
}

/// What truncation does with a sealed segment it forgets
/// ([`SegmentRotor::forget_sealed`]): the rotor pooled it for reuse, or
/// the caller owns its unlink (the pre-S39b contract).
#[derive(Clone, PartialEq, Eq, Debug)]
#[must_use = "an unlinked path must be handed to the unlink queue"]
pub enum SealedDisposal {
    Recycled,
    Unlink(PathBuf),
}

/// Owner of one cell's active + preallocated-next segments. Sealed
/// segments retain **no write handle at all** — immutability is enforced
/// by construction (stronger than the plan's debug-only read-only reopen;
/// recorded in the M2 ledger).
pub struct SegmentRotor<F: SegmentFs> {
    fs: F,
    log_dir: PathBuf,
    cfg: SegmentConfig,
    active: ActiveSegment<F::File>,
    next: Option<NextSegment<F::File>>,
    /// The prealloc state machine (ADR-0090 D9); meaningful only while
    /// `next` is `None`.
    prealloc: Prealloc,
    sealed: Vec<SealedMeta>,
    /// The recycle pool (ADR-0090 D1): at most `cfg.recycle_slots`
    /// covered, pre-zeroed sealed segments awaiting reuse, FIFO.
    pool: Vec<PooledSegment>,
    /// The segment whose creation was last refused for space, by MAINTAIN's
    /// or a rotation's, until one of that id is made by either: the one state
    /// behind [`space_exhausted`](Self::space_exhausted). So no frame was
    /// written under its name, and a file there is the refused creation's own.
    refused: Option<SegmentId>,
    /// The log life frames appended through this rotor belong to
    /// (ADR-0031 D5): 1 on fresh logs; recovery derives max-observed + 1
    /// and stamps it via [`set_resume_epoch`](Self::set_resume_epoch).
    /// Carried here (the log writer's segment state) so cell assembly can
    /// wire `StagingRing::set_frame_epoch` without recovery signature
    /// churn.
    resume_epoch: u32,
    stats: RotorStats,
}

impl<F: SegmentFs> fmt::Debug for SegmentRotor<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SegmentRotor")
            .field("log_dir", &self.log_dir)
            .field("active", &self.active.id)
            .field("written", &self.active.written)
            .field("io_mode", &self.active.io_mode)
            .field("prezeroed", &self.active.prezeroed)
            .field("next", &self.next.as_ref().map(|next| (next.id, next.state)))
            .field("prealloc", &self.prealloc)
            .field("sealed", &self.sealed)
            .field("pool", &self.pool)
            .field("stats", &self.stats)
            .finish()
    }
}

impl<F: SegmentFs> SegmentRotor<F> {
    /// First boot of a cell: create `seg-000000.ilog` preallocated in an
    /// existing (already dir-fsynced — see `create_cell_dirs`) log dir.
    /// The rotor runs `geometry.segment()`, a segment the geometry proved
    /// holds every frame its staging ring can seal (ADR-0191 D3).
    pub fn create_fresh(fs: F, log_dir: PathBuf, geometry: LogGeometry) -> Result<Self, LogError> {
        let cfg = geometry.segment();
        let id = SegmentId(0);
        let file = create_prealloc(&fs, &log_dir, id, &cfg)?;
        let active = activate(id, file, 0, cfg.io_mode, cfg.segment_bytes)?;
        Ok(SegmentRotor {
            fs,
            log_dir,
            cfg,
            active,
            next: None,
            prealloc: Prealloc::Immediate,
            sealed: Vec::new(),
            pool: Vec::new(),
            refused: None,
            resume_epoch: 1,
            stats: RotorStats::default(),
        })
    }

    /// [`create_fresh`](Self::create_fresh) with **no blocking syncs**
    /// (M2.5-S01): neither the segment file nor its directory entry is
    /// fsynced here — the caller registers boot barriers (driver-ridden
    /// fdatasyncs on the log-dir handle and the active segment fd) at the
    /// head of the group-commit ledger, fencing every durable ack behind
    /// them. `PREALLOC_NO_SPACE` still fires: ENOSPC admission is not a
    /// durability side effect.
    /// Under `Direct` (ADR-0086 D4) segment 0 is created sparse — zero
    /// boot cost, no boot-path blocking — and runs FLUSH-class barriers
    /// until the class-upgrade rotation onto the first pre-zeroed next
    /// segment MAINTAIN produces.
    pub fn create_fresh_deferred(
        fs: F,
        log_dir: PathBuf,
        geometry: LogGeometry,
    ) -> Result<Self, LogError> {
        let cfg = geometry.segment();
        let id = SegmentId(0);
        let file = create_prealloc_deferred(&fs, &log_dir, id, &cfg)?;
        let active = activate(id, file, 0, cfg.io_mode, cfg.segment_bytes)?;
        Ok(SegmentRotor {
            fs,
            log_dir,
            cfg,
            active,
            next: None,
            prealloc: Prealloc::Immediate,
            sealed: Vec::new(),
            pool: Vec::new(),
            refused: None,
            resume_epoch: 1,
            stats: RotorStats::default(),
        })
    }

    /// The exclusive end of everything appended so far — the boot-barrier
    /// coverage floor (M2.5-S01): a barrier registered at this LSN orders
    /// before every future frame and sync in the commit ledger.
    #[must_use]
    pub fn append_cursor(&self) -> Lsn {
        Lsn::new(self.active.id, self.active.written)
    }

    /// Recovery hands the derived log life here (max epoch observed across
    /// the valid prefix and every validating beyond-frame, + 1 — ADR-0031
    /// D5) so cell assembly can wire `StagingRing::set_frame_epoch`.
    pub fn set_resume_epoch(&mut self, epoch: u32) {
        assert!(epoch > 0, "frame epoch 0 is reserved (ADR-0031 D1)");
        self.resume_epoch = epoch;
    }

    /// The log life frames appended through this rotor must stamp
    /// (1 unless recovery derived a later one).
    #[must_use]
    pub fn resume_epoch(&self) -> u32 {
        self.resume_epoch
    }

    /// Reopen after a boot scan: the highest-numbered segment is the tail;
    /// recovery (M2-S13/S14) computes `tail_offset` — the byte after the
    /// last valid frame (the aligned successor when that frame was v3) —
    /// and hands it here. The tail reopens in the configured mode
    /// (ADR-0086 D4 as amended 2026-08-21): `Direct` requires an aligned
    /// `tail_offset`; a **packed tail** (the last frame was v2, its end
    /// unaligned) reopens `Buffered` and keeps packing — the rotor never
    /// inserts alignment slack into an active segment, because the reader
    /// stops at the first zero word after a v2 frame and a frame written
    /// past such a gap is unreachable on the next boot (its own
    /// `covered_lsn` cannot attest it: a frame sealed right after a fully
    /// covered tail stamps exactly the gap offset, and the ADR-0031 D4
    /// rule reads "at or past" as un-covered residue — an acked record
    /// lost). The class upgrades at the next rotation, onto the first
    /// pre-zeroed `Direct` segment MAINTAIN produces (the
    /// `create_fresh_deferred` convergence path; `reopened_packed_tails`
    /// counts it). A `Direct` tail is pre-zeroed only if the file says so.
    pub fn open_existing(
        fs: F,
        log_dir: PathBuf,
        geometry: LogGeometry,
        scan: &SegmentScan,
        tail_offset: u32,
    ) -> Result<Self, LogError> {
        let Some(tail) = scan.tail() else {
            return Self::create_fresh(fs, log_dir, geometry);
        };
        let cfg = geometry.segment();
        let path = log_dir.join(segment_file_name(tail));
        let packed_tail = !tail_offset.is_multiple_of(FRAME_ALIGN);
        let tail_mode = match cfg.io_mode {
            SegmentIoMode::Direct if !packed_tail => SegmentIoMode::Direct,
            SegmentIoMode::Direct | SegmentIoMode::Buffered => SegmentIoMode::Buffered,
        };
        let file = fs
            .open_segment_append(&path, tail_mode)
            .map_err(|source| LogError::Io { segment: tail, source })?;
        let active = activate(tail, file, tail_offset, tail_mode, cfg.segment_bytes)?;
        // Sealed segments of an earlier life: never recycling candidates
        // (whether their bytes were all written is not known here, and
        // the pool refills from this life's seals within one checkpoint
        // cycle — ADR-0090 D3's "first generation after a crash").
        let sealed = scan
            .segments()
            .split_last()
            .map(|(_, rest)| rest.iter().map(|&id| SealedMeta { id, prezeroed: false }).collect())
            .unwrap_or_default();
        let mut stats = RotorStats::default();
        if cfg.io_mode == SegmentIoMode::Direct && packed_tail {
            stats.reopened_packed_tails += 1;
        }
        Ok(SegmentRotor {
            fs,
            log_dir,
            cfg,
            active,
            next: None,
            prealloc: Prealloc::Immediate,
            sealed,
            pool: Vec::new(),
            refused: None,
            resume_epoch: 1,
            stats,
        })
    }

    /// The active segment's I/O mode.
    #[must_use]
    pub fn active_io_mode(&self) -> SegmentIoMode {
        self.active.io_mode
    }

    /// The layout the next frame seals under if no rotation intervenes
    /// (the active segment's) — M4.5-S39a asks it before the reservation.
    #[must_use]
    pub fn active_layout(&self) -> FrameLayout {
        self.active.layout()
    }

    /// The layout a frame takes on the segment a due rotation lands it
    /// in: the preallocated next segment's, else the configured class's
    /// (a fresh segment is created in the configured mode).
    #[must_use]
    pub fn next_layout(&self) -> FrameLayout {
        self.next.as_ref().map_or(self.cfg.io_mode, |next| next.io_mode).layout()
    }

    /// True while the active segment writes write-through frames for
    /// due syncs (`Direct` and pre-zeroed — ADR-0086 D4): the
    /// `barrier_class` observable.
    #[must_use]
    pub fn active_write_through(&self) -> bool {
        self.active.io_mode == SegmentIoMode::Direct && self.active.prezeroed
    }

    /// True when the *configured* class is write-through (`Direct`):
    /// the `io_class_configured` observable (M4.5-S42 follow-up) — a
    /// fresh cell reports `barrier_class:flush` until its class-upgrade
    /// rotation while this already says `fua`; read both.
    #[must_use]
    pub fn configured_write_through(&self) -> bool {
        self.cfg.io_mode == SegmentIoMode::Direct
    }

    /// True when `next_zero_slice` would hand out a slice now — a pure
    /// peek (M4.5-S36, ADR-0088 D5): the device budget is consulted
    /// *before* a slice is marked in flight, because a slice taken and
    /// never issued is a phantom the rotation would wait on forever (the
    /// `m2-device-budget` sweep found exactly that shape: an acked
    /// `everysec` record behind a rotation that never came).
    #[must_use]
    pub fn zero_fill_pending(&self) -> bool {
        let Some(next) = self.next.as_ref() else { return false };
        let NextState::Filling { cursor, in_flight: 0 } = next.state else { return false };
        let paced = self.active.prezeroed && next.fill == FillSource::Zeros;
        if paced && cursor >= fill_allowed(self.active.written, next.fill_origin) {
            return false;
        }
        next.file.raw_fd().is_some()
    }

    /// The next zero-fill write to issue, when the next segment is
    /// filling and no slice is in flight (ADR-0086 D4). Marks the slice
    /// in flight; the plane reports it back through
    /// [`note_zero_slice_written`](Self::note_zero_slice_written).
    /// `max_len` is the zero window's size.
    pub fn next_zero_slice(&mut self, max_len: u32) -> Option<ZeroSlice> {
        debug_assert!(max_len.is_multiple_of(FRAME_ALIGN), "zero window is aligned");
        let active_written = self.active.written;
        let next = self.next.as_mut()?;
        let NextState::Filling { cursor, in_flight: 0 } = next.state else { return None };
        // A one-block sentinel (ADR-0090 A15) is never paced.
        let paced = self.active.prezeroed && next.fill == FillSource::Zeros;
        if paced && cursor >= fill_allowed(active_written, next.fill_origin) {
            return None;
        }
        let fd = next.file.raw_fd()?;
        let remaining =
            self.cfg.segment_bytes.checked_sub(cursor).expect("fill cursor within the segment");
        let len = max_len.min(remaining);
        debug_assert!(len > 0, "a filling segment has bytes left");
        next.state = NextState::Filling { cursor, in_flight: len };
        if next.fill != FillSource::Zeros {
            debug_assert_eq!(len, FRAME_ALIGN, "the sentinel is one block");
            self.stats.recycle_sentinels += 1;
        }
        Some(ZeroSlice { fd, offset: cursor, len, source: next.fill })
    }

    /// The in-flight zero slice's `LogWritten` arrived.
    ///
    /// # Panics
    /// If no slice was in flight — a completion-routing bug.
    pub fn note_zero_slice_written(&mut self) {
        let next = self.next.as_mut().expect("zero slice written with no next segment");
        let NextState::Filling { cursor, in_flight } = next.state else {
            panic!("zero slice written while not filling")
        };
        assert!(in_flight > 0, "zero slice written with none in flight");
        let cursor = cursor + in_flight;
        if next.fill == FillSource::Zeros {
            self.stats.zero_fill_bytes += u64::from(in_flight);
        }
        next.state = if cursor == self.cfg.segment_bytes {
            NextState::AwaitBarrier
        } else {
            NextState::Filling { cursor, in_flight: 0 }
        };
    }

    /// Whether the next segment's zero-fill barrier is owed now — a pure
    /// peek of [`take_zero_fill_barrier`](Self::take_zero_fill_barrier),
    /// for a plane that asks the ledger's class before it takes one.
    #[must_use]
    pub fn zero_fill_barrier_owed(&self) -> bool {
        self.next.as_ref().is_some_and(|next| {
            next.state == NextState::AwaitBarrier && next.file.raw_fd().is_some()
        })
    }

    /// The next segment's fd when its zero-fill barrier is owed (every
    /// zero byte landed, barrier not yet issued). Marks it in flight; the
    /// plane registers the ledger entry and issues the fdatasync.
    #[must_use]
    pub fn take_zero_fill_barrier(&mut self) -> Option<std::os::fd::RawFd> {
        let next = self.next.as_mut()?;
        if next.state != NextState::AwaitBarrier {
            return None;
        }
        let fd = next.file.raw_fd()?;
        next.state = NextState::BarrierInFlight;
        Some(fd)
    }

    /// The zero-fill barrier's `Synced` arrived: the next segment is
    /// pre-zeroed and ready.
    ///
    /// # Panics
    /// If no barrier was in flight.
    pub fn note_zero_fill_synced(&mut self) {
        let next = self.next.as_mut().expect("zero-fill synced with no next segment");
        assert_eq!(next.state, NextState::BarrierInFlight, "zero-fill synced out of order");
        next.state = NextState::Ready { prezeroed: true };
    }

    /// A class-upgrade rotation is due (ADR-0086 D4): the active segment
    /// cannot write write-through frames and a pre-zeroed next segment is
    /// ready. Checked at `begin_frame_deferred` — rotation happens only
    /// while no frame is in flight (ADR-0087 D4).
    fn upgrade_due(&self) -> bool {
        self.cfg.io_mode == SegmentIoMode::Direct
            && !self.active.prezeroed
            && self
                .next
                .as_ref()
                .is_some_and(|next| next.state == NextState::Ready { prezeroed: true })
    }

    /// MAINTAIN slice: preallocate the next segment if missing and perform
    /// a time-bound seal when due. Runs off the hot path (§5.1 step 5).
    pub fn maintain(&mut self, now_ms: u64) -> Result<MaintainReport, LogError> {
        let (report, _barrier) = self.maintain_inner(now_ms, false)?;
        Ok(report)
    }

    /// [`maintain`](Self::maintain) for the reactor tier (M2.5-S01): the
    /// next-segment prealloc runs **unsynced** — a blocking fsync here is
    /// the same reactor-stall class as the boot wedge — and the returned
    /// barrier (a log-dir handle) rides the driver as a ledger-fronted
    /// fdatasync. The prealloc file itself needs no separate sync: its
    /// first frame's linked fdatasync covers the data and the size needed
    /// to retrieve it, and an empty prealloc lost to a crash is a legal
    /// empty tail either way. Never time-seals (`seal_after_ms` is a
    /// synchronous-tier feature).
    pub fn maintain_deferred(&mut self, now_ms: u64) -> Result<DeferredMaintain<F>, LogError> {
        self.maintain_inner(now_ms, true)
    }

    fn maintain_inner(
        &mut self,
        now_ms: u64,
        deferred: bool,
    ) -> Result<DeferredMaintain<F>, LogError> {
        let mut report = MaintainReport::default();
        // Time seals are a synchronous-tier feature (the M2 cut line): the
        // synchronous `rotate()` blocks on the seal fdatasync, hands no
        // `SealHandoff` to the ledger and takes no drained-ring guard
        // (ADR-0087 D4), so on the reactor tier it would swap the active
        // segment under an in-flight frame (review 2026-08-30, L02).
        if !deferred && self.time_seal_due(now_ms) {
            self.rotate()?;
            self.stats.time_seals += 1;
            report.time_sealed = true;
        }
        if self.next.is_some() {
            return Ok((report, None));
        }
        let id = self.active.id.next();
        let Some((created, recycled_from)) = self.prealloc_source(id, deferred) else {
            return Ok((report, None)); // waiting for the pool (ADR-0090 D9)
        };
        let mut barrier = None;
        match created {
            Ok(mut file) => {
                let io_mode = self.cfg.io_mode;
                let mut state;
                (barrier, state) = self.adopt(id, &file, recycled_from.is_none(), deferred)?;
                let mut fill = FillSource::Zeros;
                if let Some(old) = recycled_from {
                    // Read, never assumed (ADR-0086 D4): a pooled file
                    // that does not read fully allocated fills like
                    // a fresh one and is a fallback, not a recycle.
                    if state == (NextState::Ready { prezeroed: true }) {
                        self.stats.segments_recycled += 1;
                        // ADR-0090 A15: the take-time sentinel. The
                        // driver tier writes it as a one-block fill
                        // and is ready after the fill barrier; the
                        // synchronous tier (and an fd-less one) writes
                        // and syncs it here, like its frames.
                        if deferred && file.raw_fd().is_some() {
                            let cursor = recycle_sentinel_base(self.cfg.segment_bytes);
                            state = NextState::Filling { cursor, in_flight: 0 };
                            fill = FillSource::RecycleSentinel { old };
                        } else {
                            self.write_recycle_sentinel(&mut file, id, old)?;
                        }
                    } else {
                        self.stats.recycle_fallbacks += 1;
                    }
                }
                let fill_origin = match self.prealloc {
                    Prealloc::FreshFallback { fill_origin } => fill_origin,
                    Prealloc::Immediate | Prealloc::WaitingForRecycle => 0,
                };
                self.next = Some(NextSegment { id, file, io_mode, state, fill_origin, fill });
                self.stats.preallocs += 1;
                self.refused = None;
                report.preallocated = Some(id);
            }
            Err(LogError::NoSpace { .. }) => {
                self.stats.prealloc_failures += 1;
                self.refused = Some(id);
                report.prealloc_failed = true;
            }
            Err(other) => return Err(other),
        }
        Ok((report, barrier))
    }

    /// The synchronous tier's sentinel write (ADR-0090 A15): the image
    /// into the last block of the taken file `id`, then `sync_data` — a
    /// failed sync is the `FsyncFailed` class (§8.4), never caught.
    fn write_recycle_sentinel(
        &mut self,
        file: &mut F::File,
        id: SegmentId,
        old: SegmentId,
    ) -> Result<(), LogError> {
        let mut builder = FrameBuilder::with_capacity(FRAME_ALIGN as usize);
        let image = build_recycle_sentinel(&mut builder, old, self.cfg.segment_bytes);
        let base = recycle_sentinel_base(self.cfg.segment_bytes);
        file.write_at(u64::from(base), image)
            .map_err(|source| LogError::Io { segment: id, source })?;
        // fsync-fail-stop-allow: the sentinel's data barrier: mapped to LogError::Fsync and
        // returned
        file.sync_data().map_err(|source| LogError::Fsync(FsyncFailed { segment: id, source }))?;
        self.stats.recycle_sentinels += 1;
        Ok(())
    }

    /// Where the next segment `id` comes from — the pool by rename, or a
    /// fresh file — driven by the prealloc state machine (ADR-0090 D9);
    /// `None` while the prealloc waits for the pool. The `bool` says the
    /// file was recycled.
    ///
    /// ADR-0090 D1: a pooled segment becomes the next one by rename — no
    /// data write. Its directory entry needs the same barrier a fresh
    /// prealloc's does (D3 as amended: no frame of `id` may be
    /// acknowledged before the rename is durable — the deferred tier
    /// registers the barrier in this slice, ahead of every ticket the
    /// segment's frames will take; the synchronous tier syncs the dir
    /// inline, like `create_prealloc`). A pooled file that fails to open
    /// or rename falls through to a fresh prealloc and counts a fallback
    /// (ADR-0090 A5/A14); it keeps its below-floor name, an ordinary
    /// orphan for boot GC. A failed dir barrier is typed and propagated.
    fn prealloc_source(&mut self, id: SegmentId, deferred: bool) -> Option<Sourced<F::File>> {
        let take = match self.take_recycled(id, deferred) {
            Ok(take) => take,
            // The claimed name's barrier failed (§8.4): never a fallback.
            Err(err) => return Some((Err(err), Some(id))),
        };
        match take {
            PoolTake::Taken { file, old } => {
                if self.prealloc == Prealloc::WaitingForRecycle {
                    self.note_wait_end();
                    self.stats.recycle_waits_satisfied += 1;
                    self.prealloc = Prealloc::Immediate;
                }
                Some((Ok(file), Some(old)))
            }
            PoolTake::Failed => {
                // The pool fed this generation a file it could not use:
                // a wait ends here, satisfied (the take is the fallback
                // row), and the fresh path owns the generation from the
                // cursor the wait ran to — a NoSpace retry neither waits
                // nor misses again, exactly as after an expiry.
                self.stats.recycle_fallbacks += 1;
                let fill_origin = match self.prealloc {
                    Prealloc::WaitingForRecycle => {
                        self.note_wait_end();
                        self.stats.recycle_waits_satisfied += 1;
                        self.active.written
                    }
                    Prealloc::Immediate => 0,
                    Prealloc::FreshFallback { fill_origin } => fill_origin,
                };
                self.prealloc = Prealloc::FreshFallback { fill_origin };
                Some((self.create_next(id, deferred), None))
            }
            PoolTake::Empty => match self.prealloc {
                Prealloc::Immediate if self.wait_eligible() => {
                    self.prealloc = Prealloc::WaitingForRecycle;
                    self.stats.recycle_waits_started += 1;
                    None
                }
                Prealloc::WaitingForRecycle if !self.wait_expired() => None,
                Prealloc::WaitingForRecycle => {
                    self.note_wait_end();
                    self.stats.recycle_waits_expired += 1;
                    self.stats.recycle_misses += 1;
                    self.prealloc = Prealloc::FreshFallback { fill_origin: self.active.written };
                    Some((self.create_next(id, deferred), None))
                }
                Prealloc::Immediate => {
                    let recycling =
                        self.cfg.recycle_slots > 0 && self.cfg.io_mode == SegmentIoMode::Direct;
                    if recycling {
                        self.stats.recycle_misses += 1;
                    }
                    self.prealloc = Prealloc::FreshFallback { fill_origin: 0 };
                    Some((self.create_next(id, deferred), None))
                }
                // A `NoSpace` retry: the miss was counted when this
                // generation fell back, and a generation never waits twice.
                Prealloc::FreshFallback { .. } => Some((self.create_next(id, deferred), None)),
            },
        }
    }

    /// ADR-0090 A8: may this generation's prealloc wait for the pool?
    /// Every condition is a fact the rotor owns; the plane adds none. A
    /// wait that nothing can satisfy is never started: the pool is fed
    /// only by a sealed segment of this life that was pre-zeroed when
    /// active, so a fresh cell's generation 2 (sealed: the sparse segment
    /// 0) and a recovered cell's first generation (earlier lives' seals
    /// carry `prezeroed: false`) preallocate at once.
    fn wait_eligible(&self) -> bool {
        self.active.prezeroed
            && self.stats.rotations >= 1
            && self.sealed.iter().any(|meta| meta.prezeroed)
            && self.pool.is_empty()
            && self.active.written < self.cfg.pool_wait_bytes()
    }

    /// The wait's bound is reached (only asked while waiting).
    fn wait_expired(&self) -> bool {
        self.active.written >= self.cfg.pool_wait_bytes()
    }

    /// A wait ended here: record how deep into the segment it ran.
    fn note_wait_end(&mut self) {
        self.stats.recycle_wait_active_bytes_max =
            self.stats.recycle_wait_active_bytes_max.max(u64::from(self.active.written));
    }

    /// A fresh file for `id`. A taken name is removed and asked once more
    /// where this rotor's own creation of it was refused: that one may have
    /// made the name before the step that failed. A name nobody refused is
    /// someone else's, so it is an error with the file left as it is. The
    /// removal's refusal for space is the creation's.
    fn create_next(&self, id: SegmentId, deferred: bool) -> Result<F::File, LogError> {
        let create = || {
            if deferred {
                create_prealloc_deferred(&self.fs, &self.log_dir, id, &self.cfg)
            } else {
                create_prealloc(&self.fs, &self.log_dir, id, &self.cfg)
            }
        };
        match create() {
            Err(LogError::Io { source, .. })
                if source.kind() == io::ErrorKind::AlreadyExists && self.refused == Some(id) =>
            {
                #[allow(
                    clippy::disallowed_methods,
                    reason = "unlink: none needed: a name this life's refused create left, with \
                              no frame"
                )]
                self.fs
                    .remove_file(&self.log_dir.join(segment_file_name(id)))
                    .map_err(|source| creation_refused(id, source))?;
                create()
            }
            created => created,
        }
    }

    /// What the file made under `id`'s name needs to be the next segment: the
    /// log directory's handle on the reactor tier, whose barrier makes the
    /// name durable, and where the file starts. Refused either, a `fresh` name
    /// is taken back, so that its next creation finds it free; a recycled
    /// one's rename stands, as the pool has let the file go.
    fn adopt(
        &self,
        id: SegmentId,
        file: &F::File,
        fresh: bool,
        deferred: bool,
    ) -> Result<Adopted<F::File>, LogError> {
        let adopted = || {
            let opened = deferred.then(|| self.fs.open_dir(&self.log_dir)).transpose();
            let dir = opened.map_err(|source| LogError::Io { segment: id, source })?;
            let state = next_state(file, id, self.cfg.io_mode)?;
            Ok((dir.map(|dir| PreallocBarrier { segment: id, dir }), state))
        };
        let adopted = adopted();
        if adopted.is_err() && fresh {
            #[allow(
                clippy::disallowed_methods,
                reason = "unlink: none needed: a name this life made and did not adopt, with no \
                          frame"
            )]
            let _ = self.fs.remove_file(&self.log_dir.join(segment_file_name(id)));
        }
        adopted
    }

    /// ADR-0090 D1 / A14: take the oldest pooled segment as `id` — open
    /// it under its old name first, then rename. The handle survives the
    /// rename, and a failed open or rename leaves `id` unclaimed, so the
    /// fallback's create-new finds its name free (the pre-A14 order
    /// renamed first, and a failed open wedged every later prealloc on
    /// `AlreadyExists`). Once the name is claimed, the only remaining
    /// step is its dir barrier (synchronous tier), whose failure is the
    /// typed fail-stop error — never a fallback.
    fn take_recycled(
        &mut self,
        id: SegmentId,
        deferred: bool,
    ) -> Result<PoolTake<F::File>, LogError> {
        let recycling = self.cfg.recycle_slots > 0 && self.cfg.io_mode == SegmentIoMode::Direct;
        if !recycling || self.pool.is_empty() {
            return Ok(PoolTake::Empty);
        }
        let pooled = self.pool.remove(0);
        let opened = if inf_foundation::fault::fire(crate::fault::RECYCLE_OPEN_FAIL) {
            Err(crate::fault::injected(crate::fault::RECYCLE_OPEN_FAIL))
        } else {
            self.fs.open_segment_append(&pooled.path, SegmentIoMode::Direct)
        };
        let Ok(file) = opened else { return Ok(PoolTake::Failed) };
        let to = self.log_dir.join(segment_file_name(id));
        #[allow(
            clippy::disallowed_methods,
            reason = "unlink: a durable MANIFEST swap forgot the segment ahead of the pool"
        )]
        let renamed = self.fs.rename(&pooled.path, &to);
        if renamed.is_err() {
            return Ok(PoolTake::Failed);
        }
        if !deferred {
            sync_log_dir(&self.fs, &self.log_dir, id)?;
        }
        Ok(PoolTake::Taken { file, old: pooled.id })
    }

    /// True once preallocation has failed for lack of space and no next
    /// segment is ready: the store layer must refuse durable writes now,
    /// *before* the active segment fills (M2-S02 ENOSPC discipline).
    #[must_use]
    pub fn space_exhausted(&self) -> bool {
        self.refused.is_some()
    }

    /// Whether a frame of `frame_len` (unpadded) bytes has a segment: the
    /// next one is in hand, or the active one has room for it. Past the
    /// exhaustion row 5 of the geometry keeps a block for the frame of a
    /// checkpoint's begin marker, which asks this in the place of the
    /// space's verdict (ADR-0221 D3).
    #[must_use]
    pub fn frame_has_segment(&self, frame_len: u32) -> bool {
        self.next.is_some() || self.fits(frame_len)
    }

    /// Reserve space for one frame of `frame_len` (unpadded) bytes,
    /// rotating first if its padded length does not fit the active
    /// segment. Hot path: the fit check is one compare; rotation itself is
    /// a pointer swap onto the preallocated next segment.
    ///
    /// # Panics
    /// If the frame could not fit an empty segment — a frame the staging
    /// ring cannot seal under this rotor's geometry (see
    /// `assert_frame_fits`).
    pub fn begin_frame(&mut self, frame_len: u32, now_ms: u64) -> Result<FrameSlot, LogError> {
        assert_frame_fits(self.padded_bound(frame_len), self.cfg.segment_bytes);
        if !self.fits(frame_len) {
            self.rotate()?;
        }
        Ok(self.reserve(frame_len, now_ms))
    }

    /// `begin_frame` for the reactor tier (M2-S05): rotation, when due, is
    /// **deferred** — the pointer swap happens now, but the seal fdatasync
    /// rides `BackendDriver` via the returned [`SealHandoff`] instead of
    /// blocking the append path (ADR-0013 D4). Only the size seal rotates
    /// here; the reactor tier ships with `seal_after_ms = None` (the M2
    /// cut line — time seals remain a synchronous-tier feature until their
    /// config lands). A class-upgrade rotation (ADR-0086 D4) also lands
    /// here — callers establish no frame is in flight first
    /// (`rotation_due` + drain, ADR-0087 D4).
    ///
    /// # Panics
    /// As [`begin_frame`](Self::begin_frame), for a frame no segment of
    /// this rotor's geometry holds.
    pub fn begin_frame_deferred(
        &mut self,
        frame_len: u32,
        now_ms: u64,
    ) -> Result<DeferredBegin<F::File>, LogError> {
        assert_frame_fits(self.padded_bound(frame_len), self.cfg.segment_bytes);
        let handoff = if !self.fits(frame_len) || self.upgrade_due() {
            Some(self.rotate_deferred()?)
        } else {
            None
        };
        Ok((self.reserve(frame_len, now_ms), handoff))
    }

    /// Would `begin_frame_deferred` rotate for a frame of `frame_len`
    /// (unpadded) bytes — it does not fit the active segment, or a
    /// class-upgrade rotation is due (ADR-0086 D4)? The LOG step asks
    /// before reserving: rotation is a pipeline drain point (ADR-0087
    /// D4), so a frame that needs it waits until no frame is in flight.
    /// Pure: performs nothing.
    #[must_use]
    pub fn rotation_due(&self, frame_len: u32) -> bool {
        !self.fits(frame_len) || self.upgrade_due()
    }

    /// Would a frame of `frame_len` (unpadded) bytes be write-through
    /// eligible on the segment it will land in (ADR-0086 D1: `Direct` ∧
    /// pre-zeroed ∧ padded length ≤ `fua_max_frame_bytes`)? Asked before
    /// the seal so the barrier plan (ADR-0087 D3) is decided before any
    /// state moves. When a rotation is due the answer is for the *next*
    /// segment, which the reservation will also report in
    /// `FrameSlot::write_through_ok` — the two agree by construction
    /// (both read the same segment state; asserted at the plane).
    #[must_use]
    pub fn next_frame_write_through_ok(&self, frame_len: u32) -> bool {
        if self.rotation_due(frame_len) {
            let Some(next) = self.next.as_ref() else { return false };
            let prezeroed = next.state == NextState::Ready { prezeroed: true };
            let padded = FrameLayout::Aligned.padded_len(frame_len);
            return next.io_mode == SegmentIoMode::Direct
                && prezeroed
                && padded <= self.cfg.fua_max_frame_bytes;
        }
        let padded = self.active.layout().padded_len(frame_len);
        self.active_write_through() && padded <= self.cfg.fua_max_frame_bytes
    }

    /// The largest on-device length a frame of `frame_len` bytes can take
    /// in this rotor — the active layout's, or the aligned one when the
    /// configured mode could rotate it onto a `Direct` segment. Bounds the
    /// reservation's fit assertion, so a rotation never discovers a frame
    /// that fit the old segment but not the new.
    fn padded_bound(&self, frame_len: u32) -> u32 {
        let here = self.active.layout().padded_len(frame_len);
        match self.cfg.io_mode {
            SegmentIoMode::Direct => here.max(FrameLayout::Aligned.padded_len(frame_len)),
            SegmentIoMode::Buffered => here,
        }
    }

    /// Does a frame of `frame_len` (unpadded) bytes fit the active
    /// segment under its layout?
    fn fits(&self, frame_len: u32) -> bool {
        let padded = self.active.layout().padded_len(frame_len);
        self.active.written.saturating_add(padded) <= self.cfg.segment_bytes
    }

    /// The reservation itself: padded length under the active layout,
    /// write-through eligibility from the active segment's state.
    fn reserve(&mut self, frame_len: u32, now_ms: u64) -> FrameSlot {
        if self.active.first_append_at_ms.is_none() {
            self.active.first_append_at_ms = Some(now_ms);
        }
        let layout = self.active.layout();
        let len = layout.padded_len(frame_len);
        debug_assert!(self.active.written.saturating_add(len) <= self.cfg.segment_bytes);
        if layout == FrameLayout::Aligned {
            debug_assert!(self.active.written.is_multiple_of(FRAME_ALIGN), "aligned cursor");
        }
        let write_through_ok = self.active_write_through() && len <= self.cfg.fua_max_frame_bytes;
        FrameSlot {
            base: Lsn::new(self.active.id, self.active.written),
            len,
            layout,
            write_through_ok,
        }
    }

    /// Advance the append cursor for a frame whose bytes ride the driver
    /// (`IoOp::LogWrite` at `slot.base()`, same bytes, same offset). The
    /// synchronous sibling is [`commit_frame`](Self::commit_frame).
    ///
    /// # Panics
    /// If the slot does not match the active segment tail — same LOG-step
    /// invariants as `commit_frame`.
    pub fn commit_frame_queued(&mut self, slot: FrameSlot) -> Lsn {
        assert_eq!(
            slot.base,
            Lsn::new(self.active.id, self.active.written),
            "frame slot is stale (out-of-order commit)"
        );
        self.active.written += slot.len;
        slot.base
    }

    /// Deferred rotation: swap in the next segment WITHOUT the seal fsync —
    /// the caller owns sealing through the driver. Sound only because the
    /// LOG step rotates exclusively while no write is in flight (rotation
    /// is a pipeline drain point, ADR-0087 D4: the plane checks
    /// `rotation_due` and waits for `StagingRing::drained`), so the
    /// handed-off segment is complete.
    ///
    /// A next segment still zero-filling is taken anyway once no zero
    /// slice is in flight (a slice could otherwise land over the first
    /// frame) — it then runs FLUSH-class barriers (`rotations_unzeroed`,
    /// ADR-0086 D4); while a slice is in flight the frame waits
    /// (`NextNotReady`).
    fn rotate_deferred(&mut self) -> Result<SealHandoff<F::File>, LogError> {
        let next = match self.next.take() {
            Some(next) => next,
            None => self.inline_prealloc()?,
        };
        let next = match next.state {
            NextState::Filling { in_flight, .. } if in_flight > 0 => {
                let id = next.id;
                self.next = Some(next);
                return Err(LogError::NextNotReady { segment: id });
            }
            NextState::BarrierInFlight => {
                // The fd has a sync in flight; taking it is harmless (the
                // barrier covers zeros only) but the ledger entry would
                // then name the *active* fd — keep the state machine
                // honest and wait one completion instead.
                let id = next.id;
                self.next = Some(next);
                return Err(LogError::NextNotReady { segment: id });
            }
            NextState::Filling { .. } | NextState::AwaitBarrier => {
                self.stats.rotations_unzeroed += 1;
                next
            }
            NextState::Ready { .. } => next,
        };
        if self.upgrade_due_for(&next) {
            self.stats.rotations_upgrade += 1;
        }
        let prezeroed = matches!(next.state, NextState::Ready { prezeroed: true });
        let old = core::mem::replace(
            &mut self.active,
            ActiveSegment {
                id: next.id,
                file: next.file,
                written: 0,
                first_append_at_ms: None,
                io_mode: next.io_mode,
                prezeroed,
            },
        );
        self.sealed.push(SealedMeta { id: old.id, prezeroed: old.prezeroed });
        self.stats.rotations += 1;
        self.prealloc = Prealloc::Immediate;
        Ok(SealHandoff { segment: old.id, file: old.file, end_offset: old.written })
    }

    /// The slow path: rotation found no preallocated next segment (a
    /// MAINTAIN cadence miss, counted). Under `Direct` the fresh file is
    /// sparse, so it starts `Filling` — and is taken un-zeroed right away
    /// by the caller (FLUSH class until the next upgrade).
    fn inline_prealloc(&mut self) -> Result<NextSegment<F::File>, LogError> {
        let id = self.active.id.next();
        let created = self.create_next(id, false);
        if matches!(created, Err(LogError::NoSpace { .. })) {
            self.refused = Some(id);
        }
        let file = created?;
        self.stats.inline_preallocs += 1;
        let io_mode = self.cfg.io_mode;
        let (_, state) = self.adopt(id, &file, true, false)?;
        self.refused = None;
        Ok(NextSegment { id, file, io_mode, state, fill_origin: 0, fill: FillSource::Zeros })
    }

    /// Was this rotation a class upgrade (active not pre-zeroed, next is)?
    fn upgrade_due_for(&self, next: &NextSegment<F::File>) -> bool {
        !self.active.prezeroed && next.state == NextState::Ready { prezeroed: true }
    }

    /// The active segment's platform fd for driver-tier writes (`None` on
    /// in-memory tiers, which never reach the reactor path).
    #[must_use]
    pub fn active_raw_fd(&self) -> Option<std::os::fd::RawFd> {
        self.active.file.raw_fd()
    }

    /// The prefix a torn/short injection lands (F-L04-14): byte-granular
    /// on a packed `Buffered` segment; sector-granular, whole aligned
    /// blocks on a `Direct` one (an `O_DIRECT` fd refuses anything else,
    /// and the sim asserts it) — `tier::write_torn_prefix`'s physics.
    fn write_torn(&mut self, offset: u64, frame: &[u8], cut: usize) -> io::Result<()> {
        match self.active.io_mode {
            SegmentIoMode::Buffered => self.active.file.write_at(offset, &frame[..cut]),
            SegmentIoMode::Direct => {
                crate::tier::write_torn_prefix(&mut self.active.file, offset, frame, cut)
            }
        }
    }

    /// Write a finalized frame at its reserved base. Returns the frame's
    /// base LSN.
    ///
    /// # Panics
    /// If `frame.len() != slot.len` or the slot does not match the active
    /// segment tail — internal invariants of the LOG step (a slot is used
    /// once, immediately, on the cell thread).
    pub fn commit_frame(&mut self, slot: FrameSlot, frame: &[u8]) -> Result<Lsn, LogError> {
        assert_eq!(u32::try_from(frame.len()), Ok(slot.len), "frame bytes differ from reservation");
        assert_eq!(
            slot.base,
            Lsn::new(self.active.id, self.active.written),
            "frame slot is stale (out-of-order commit)"
        );
        // M2-S16 `log_append_short_write`: the device accepts a prefix and
        // the append FAILS — the caller must treat the frame as never
        // written (the reactor tier's short-write resubmit contract is the
        // scripted driver's leg; this is the sync tier's).
        if inf_foundation::fault::fire(crate::fault::LOG_APPEND_SHORT_WRITE) {
            let cut = frame.len() / 2;
            let _ = self.write_torn(u64::from(slot.base.offset), frame, cut);
            return Err(LogError::Io {
                segment: self.active.id,
                source: crate::fault::injected(crate::fault::LOG_APPEND_SHORT_WRITE),
            });
        }
        // M2-S16 `torn_frame`: a prefix lands and the append *succeeds* —
        // lying-disk/power-cut physics. Only meaningful as the final write
        // before a crash (anything appended after it lands beyond a gap a
        // validating frame would turn into fail-stop corruption — exactly
        // the M2-S14 taxonomy).
        if inf_foundation::fault::fire(crate::fault::TORN_FRAME) {
            let cut = (frame.len() * 2 / 3).max(1);
            self.write_torn(u64::from(slot.base.offset), frame, cut)
                .map_err(|source| LogError::Io { segment: self.active.id, source })?;
            self.active.written += slot.len;
            return Ok(slot.base);
        }
        self.active
            .file
            .write_at(u64::from(slot.base.offset), frame)
            .map_err(|source| LogError::Io { segment: self.active.id, source })?;
        self.active.written += slot.len;
        Ok(slot.base)
    }

    /// Seal the active segment and swap in the next. The preallocated-next
    /// path is a pointer swap; the inline fallback is counted
    /// (`inline_preallocs`) and is where `NoSpace` surfaces if MAINTAIN's
    /// early warning was ignored.
    fn rotate(&mut self) -> Result<(), LogError> {
        // M2-S16 `fsync_err`: the seal fsync fails — typed, non-recoverable
        // by contract (§8.4: no caller may catch and continue).
        if inf_foundation::fault::fire(crate::fault::FSYNC_ERR) {
            // fsync-fail-stop-allow: fsync_err injection: constructs and returns typed — nothing
            // catches it
            return Err(LogError::Fsync(FsyncFailed {
                segment: self.active.id,
                source: crate::fault::injected(crate::fault::FSYNC_ERR),
            }));
        }
        // Seal: durably flush, then drop the write handle — a sealed
        // segment is immutable by construction.
        self.active
            .file
            .sync_data()
            // fsync-fail-stop-allow: the seal fsync: mapped to LogError::Fsync and propagated with
            // `?`
            .map_err(|source| LogError::Fsync(FsyncFailed { segment: self.active.id, source }))?;
        // M2-S16 `power_cut_after_seal`: the seal is durable; the process
        // dies before anything after it exists (the pointer swap, the next
        // segment's first frame). The typed error stands in for death —
        // tests drop the rotor here and recover the surviving image.
        if inf_foundation::fault::fire(crate::fault::POWER_CUT_AFTER_SEAL) {
            return Err(LogError::Io {
                segment: self.active.id,
                source: crate::fault::injected(crate::fault::POWER_CUT_AFTER_SEAL),
            });
        }
        let next = match self.next.take() {
            Some(next) => next,
            None => self.inline_prealloc()?,
        };
        // The synchronous tier never drives a zero-fill (no driver): a
        // `Direct` next segment is ready iff its tier is born allocated.
        let prezeroed = matches!(next.state, NextState::Ready { prezeroed: true });
        self.sealed.push(SealedMeta { id: self.active.id, prezeroed: self.active.prezeroed });
        self.active = ActiveSegment {
            id: next.id,
            file: next.file,
            written: 0,
            first_append_at_ms: None,
            io_mode: next.io_mode,
            prezeroed,
        };
        self.stats.rotations += 1;
        self.prealloc = Prealloc::Immediate;
        Ok(())
    }

    fn time_seal_due(&self, now_ms: u64) -> bool {
        let (Some(bound), Some(first)) = (self.cfg.seal_after_ms, self.active.first_append_at_ms)
        else {
            return false;
        };
        self.active.written > 0 && now_ms.saturating_sub(first) >= bound
    }

    #[must_use]
    pub fn active_segment(&self) -> SegmentId {
        self.active.id
    }

    /// The configured segment size (the sentinel image's block, ADR-0090 A15).
    #[must_use]
    pub fn segment_bytes(&self) -> u32 {
        self.cfg.segment_bytes
    }

    #[must_use]
    pub fn active_written(&self) -> u32 {
        self.active.written
    }

    /// The preallocated next segment, if any (ready or still filling).
    #[must_use]
    pub fn next_ready(&self) -> Option<SegmentId> {
        self.next.as_ref().map(|next| next.id)
    }

    /// True while the next segment is still being pre-zeroed (filling or
    /// awaiting its barrier) — the zero-fill observable.
    #[must_use]
    pub fn next_zero_filling(&self) -> bool {
        self.next.as_ref().is_some_and(|next| !matches!(next.state, NextState::Ready { .. }))
    }

    #[must_use]
    pub fn sealed(&self) -> &[SealedMeta] {
        &self.sealed
    }

    /// Sealed segments strictly below the truncation `floor` (M2-S11) —
    /// fully covered by a durable manifest, deletable. Ascending (the
    /// sealed list is append-ordered).
    #[must_use]
    pub fn sealed_below(&self, floor: SegmentId) -> &[SealedMeta] {
        let end = self.sealed.partition_point(|meta| meta.id < floor);
        &self.sealed[..end]
    }

    /// Truncation (M2-S11, ADR-0090 D1): forget one sealed segment. It
    /// leaves the live set first, so nothing later can resurrect it.
    /// Then either the rotor **pools** it for reuse — recycling on, the
    /// rotor in `Direct` mode, the segment pre-zeroed when sealed, a
    /// slot free — or the **caller** owns the unlink (the pre-S39b
    /// contract). On the reactor tier the unlink is delegated to the
    /// control thread (ADR-0221 D16): freeing a segment's pages is O(size)
    /// in the kernel, a measured multi-ms loop stall when done in
    /// MAINTAIN. No dir-fsync follows the unlink: a power cut may
    /// resurrect the file, but it stays below the durable manifest's
    /// floor and is re-collected as stale at the next boot — and so does
    /// a pooled file, which keeps its below-floor name until reuse.
    ///
    /// # Panics
    /// If `id` is not in the sealed list — truncating the active or next
    /// segment is an internal invariant violation.
    pub fn forget_sealed(&mut self, id: SegmentId) -> SealedDisposal {
        let pos = self
            .sealed
            .iter()
            .position(|meta| meta.id == id)
            .expect("forget_sealed targets a sealed segment");
        let meta = self.sealed.remove(pos);
        let path = self.log_dir.join(segment_file_name(id));
        let recycling = self.cfg.recycle_slots > 0 && self.cfg.io_mode == SegmentIoMode::Direct;
        if !recycling || !meta.prezeroed {
            return SealedDisposal::Unlink(path);
        }
        if self.pool.len() >= usize::from(self.cfg.recycle_slots) {
            self.stats.recycle_pool_full += 1;
            return SealedDisposal::Unlink(path);
        }
        self.pool.push(PooledSegment { id, path });
        SealedDisposal::Recycled
    }

    /// Disk held by the recycle pool (`recycle_pool_bytes`, ADR-0090 D4):
    /// `pooled × segment_bytes`, attributed beside the live log.
    #[must_use]
    pub fn recycle_pool_bytes(&self) -> u64 {
        self.pool.len() as u64 * u64::from(self.cfg.segment_bytes)
    }

    /// Pooled segment ids, oldest first (tests / INFO).
    #[must_use]
    pub fn pooled(&self) -> Vec<SegmentId> {
        self.pool.iter().map(|p| p.id).collect()
    }

    #[must_use]
    pub fn stats(&self) -> RotorStats {
        self.stats
    }

    /// Read access to a segment's bytes (test/dev tier; the real read path
    /// is M2-S04). Sealed segments open read-only.
    pub fn open_segment_read(&self, id: SegmentId) -> Result<F::File, LogError> {
        self.fs
            .open_read(&self.log_dir.join(segment_file_name(id)))
            .map_err(|source| LogError::Io { segment: id, source })
    }
}

/// What one deferred MAINTAIN slice produced (M2.5-S01): the report plus
/// the prealloc's metadata barrier when a segment was preallocated.
pub type DeferredMaintain<F> = (MaintainReport, Option<PreallocBarrier<<F as SegmentFs>::File>>);

/// One deferred prealloc's metadata barrier (M2.5-S01): the log-dir handle
/// whose driver-ridden sync makes the new segment's directory entry
/// durable. Registered coverage-neutral in the commit ledger — a dir sync
/// promises no log-data coverage.
pub struct PreallocBarrier<File> {
    /// The preallocated segment (log line / debugging).
    pub segment: SegmentId,
    /// Log-dir handle: the ledger holds it until its `Synced` arrives.
    pub dir: SegmentDir<File>,
}

/// The barrier a next segment's name owes, and where its file starts.
type Adopted<File> = (Option<PreallocBarrier<File>>, NextState);

/// Unsynced prealloc for the reactor tier (M2.5-S01): no file sync, no
/// dir sync — see [`SegmentRotor::maintain_deferred`].
fn create_prealloc_deferred<F: SegmentFs>(
    fs: &F,
    log_dir: &Path,
    id: SegmentId,
    cfg: &SegmentConfig,
) -> Result<F::File, LogError> {
    let path = log_dir.join(segment_file_name(id));
    if inf_foundation::fault::fire(crate::fault::PREALLOC_NO_SPACE) {
        return Err(LogError::NoSpace { segment: id });
    }
    let created = match cfg.io_mode {
        SegmentIoMode::Buffered => fs.create_segment_unsynced(&path, u64::from(cfg.segment_bytes)),
        SegmentIoMode::Direct => fs.create_segment_direct(&path, u64::from(cfg.segment_bytes)),
    };
    created.map_err(|source| creation_refused(id, source))
}

/// A refused step of `segment`'s creation: for space, or for anything else.
fn creation_refused(segment: SegmentId, source: io::Error) -> LogError {
    if crate::fs::is_storage_exhausted(&source) {
        LogError::NoSpace { segment }
    } else {
        LogError::Io { segment, source }
    }
}

/// The zero-fill pacing bound (ADR-0086 D4, ADR-0090 A8): the cursor may
/// run to twice the active segment's progress **since the next segment
/// was created** plus the head start — an immediate prealloc paces from
/// 0 as before; a D9 fallback created at the wait's bound keeps the same
/// 16 MiB burst and finishes by `origin + segment/2 − 8 MiB`.
fn fill_allowed(active_written: u32, fill_origin: u32) -> u32 {
    debug_assert!(active_written >= fill_origin, "the active cursor never moves back");
    active_written
        .saturating_sub(fill_origin)
        .saturating_mul(2)
        .saturating_add(ZERO_FILL_HEAD_START)
}

/// Where a freshly created next segment starts (ADR-0086 D4): `Buffered`
/// is ready (and never write-through); `Direct` is ready only if the tier
/// says every byte is allocated — read, never assumed (an in-memory tier
/// is born allocated; a real sparse file needs the driver fill) — and
/// fd-less tiers cannot be filled at all.
fn next_state<File: SegmentFile>(
    file: &File,
    id: SegmentId,
    io_mode: SegmentIoMode,
) -> Result<NextState, LogError> {
    match io_mode {
        SegmentIoMode::Buffered => Ok(NextState::Ready { prezeroed: false }),
        SegmentIoMode::Direct => {
            let allocated =
                file.fully_allocated().map_err(|source| LogError::Io { segment: id, source })?;
            // Planted: a sparse file taken for a pre-zeroed one.
            #[cfg(inf_canary_through_into_holes)]
            let allocated = allocated || file.raw_fd().is_some();
            if allocated || file.raw_fd().is_none() {
                Ok(NextState::Ready { prezeroed: allocated })
            } else {
                Ok(NextState::Filling { cursor: 0, in_flight: 0 })
            }
        }
    }
}

/// Build the active-segment record, reading the pre-zeroed fact from the
/// file (ADR-0086 D4 — never assumed): storage behind every byte the segment
/// may take. A file of an earlier boot's smaller segment ends short of them,
/// and a frame past its end has no allocation to write through.
fn activate<File: SegmentFile>(
    id: SegmentId,
    file: File,
    written: u32,
    io_mode: SegmentIoMode,
    segment_bytes: u32,
) -> Result<ActiveSegment<File>, LogError> {
    let allocated = || -> std::io::Result<bool> {
        Ok(file.file_size()? >= u64::from(segment_bytes) && file.fully_allocated()?)
    };
    let prezeroed = match io_mode {
        SegmentIoMode::Buffered => false,
        SegmentIoMode::Direct => {
            allocated().map_err(|source| LogError::Io { segment: id, source })?
        }
    };
    Ok(ActiveSegment { id, file, written, first_append_at_ms: None, io_mode, prezeroed })
}

fn create_prealloc<F: SegmentFs>(
    fs: &F,
    log_dir: &Path,
    id: SegmentId,
    cfg: &SegmentConfig,
) -> Result<F::File, LogError> {
    let path = log_dir.join(segment_file_name(id));
    // M2-S16 `prealloc_no_space`: the S02 ENOSPC discipline — surfaced
    // before any write needs the space, typed refusal downstream, memory
    // namespaces unaffected (the re-bound S02 observation row).
    if inf_foundation::fault::fire(crate::fault::PREALLOC_NO_SPACE) {
        return Err(LogError::NoSpace { segment: id });
    }
    let created = match cfg.io_mode {
        SegmentIoMode::Buffered => fs.create_segment(&path, u64::from(cfg.segment_bytes)),
        SegmentIoMode::Direct => fs.create_segment_direct(&path, u64::from(cfg.segment_bytes)),
    };
    let file = created.map_err(|source| creation_refused(id, source))?;
    // The segment must exist durably before anything refers to it: sync
    // the directory entry now (M2-S16 `dir_fsync_fail`).
    sync_log_dir(fs, log_dir, id)?;
    Ok(file)
}

/// Blocking log-dir sync of the synchronous tier (`create_prealloc`, the
/// recycled rename): the directory entry is durable before anything
/// refers to the segment. Honours the M2-S16 `dir_fsync_fail` fault.
fn sync_log_dir<F: SegmentFs>(fs: &F, log_dir: &Path, id: SegmentId) -> Result<(), LogError> {
    if inf_foundation::fault::fire(crate::fault::DIR_FSYNC_FAIL) {
        // fsync-fail-stop-allow: dir_fsync_fail injection: constructs and returns typed
        return Err(LogError::Fsync(FsyncFailed {
            segment: id,
            source: crate::fault::injected(crate::fault::DIR_FSYNC_FAIL),
        }));
    }
    // fsync-fail-stop-allow: the dir barrier: mapped to LogError::Fsync and returned
    fs.sync_dir(log_dir).map_err(|source| LogError::Fsync(FsyncFailed { segment: id, source }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_names_are_canonical() {
        assert_eq!(segment_file_name(SegmentId(17)), "seg-000017.ilog");
        assert_eq!(segment_file_name(SegmentId(1_000_000)), "seg-1000000.ilog");
        assert_eq!(parse_segment_file_name("seg-000017.ilog"), Some(SegmentId(17)));
        assert_eq!(parse_segment_file_name("seg-1000000.ilog"), Some(SegmentId(1_000_000)));
        // Non-canonical padding still *parses* (duplicate detection), but
        // out-of-range, short, or foreign names do not.
        assert_eq!(parse_segment_file_name("seg-0000017.ilog"), Some(SegmentId(17)));
        assert_eq!(parse_segment_file_name("seg-4294967295.ilog"), Some(SegmentId(u32::MAX)));
        assert_eq!(parse_segment_file_name("seg-4294967296.ilog"), None);
        assert_eq!(parse_segment_file_name("seg-00017.ilog"), None);
        assert_eq!(parse_segment_file_name("seg-000017.ilog.tmp"), None);
        assert_eq!(parse_segment_file_name("MANIFEST"), None);
        assert_eq!(parse_segment_file_name("seg-00001x.ilog"), None);
    }
}
