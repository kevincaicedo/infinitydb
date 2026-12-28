//! Blob extents — out-of-line storage for values above the inline bound
//! (M4-S17, ADR-0061). One extent is exactly one `blob-NNNNNN.iblob`
//! file in the per-cell `cold/` directory: a 4 KiB header block, then
//! CRC32C frames under the ADR-0056 discipline (4092 payload + 4 CRC —
//! the `tier_frame_span`/`tier_extract` arithmetic is reused, not
//! duplicated). There is **no footer**: an extent is written once,
//! fdatasync'd once, then referenced — the referencing WAL frame's
//! group-commit ack is the extent's commit record.
//! [`finish`](ExtentWriter::finish) builds a [`SealedExtent`] after its
//! fdatasync, [`finish_deferred`](ExtentWriter::finish_deferred) before any
//! sync is issued. So the ordering "extent durable before referencing ack" is
//! kept by the barrier the deferred caller registers with the commit ledger,
//! not by the token (ADR-0061 D3).
//!
//! Fsync failure here is a **typed abort, not fail-stop** — the
//! ADR-0061 D3 narrower behavior §8.4 permits: at barrier time the
//! extent is referenced by nothing durable and nothing acked, the file
//! is abandoned (id quarantined, reclaimed by the orphan sweep), and
//! the fsyncgate poison — retrying the fsync and trusting a later
//! success — is structurally absent. WAL and tier-file fsync fatality
//! are untouched.
// ADR-0144 D2/D3: a decoder scope; docs/lint-scopes.tsv names its tier per lint family.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use inf_simd::crc32c;

use crate::fs::{BatchEnd, DirStream, NameBatch, OpenedDir, SegmentFile, SegmentFs, TierIoMode};
use crate::record::NsId;
use crate::tier::{
    FrameStaging, TIER_BATCH_FRAMES, TIER_FRAME_BYTES, TIER_FRAME_DATA, TierCorruption,
    TierDecodeError, tier_frame_span,
};

/// One extent-file header block (same block discipline as tier files).
pub const BLOB_HEADER_BYTES: usize = 4096;
/// Header bytes covered by the header CRC.
pub const BLOB_HEADER_CRC_COVER: usize = 32;
/// The chunk budget: one staged batch reaches the device as one write
/// (L3), and the S17 staging bound is stated against this number —
/// a 1 GiB round trip holds peak staging ≤ 2× this (plan §4.1).
pub const BLOB_CHUNK_BYTES: usize = TIER_BATCH_FRAMES * TIER_FRAME_BYTES;

const BLOB_MAGIC: &[u8; 4] = b"IBX0";

mod start;
mod unit;

pub use start::{
    StartExtentError, StartExtentIds, StartExtents, StartIo, StartIoSpent, discard_start_extents,
};
pub use unit::{
    Batch, DurableExtent, ExtentPlan, FailingOut, Name, UnitDefect, UnitEffect, UnitState,
    UnitStep, Unnamed, WriteOut,
};

/// An extent file's identity, as its name, its header and a stored
/// reference carry it. Two spaces that never meet (ADR-0257 D3): a life's
/// ([`LifeExtentId`]), whose cursor only grows, and a start's
/// ([`StartExtentIds`]), named by the checkpoint the start read.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ExtentId(pub u64);

/// The bit an id made by a start has and one made by a life has not.
const START_ID_BIT: u64 = 1 << 63;

/// The id of an extent a write of a life made: what a logged reference
/// names, so the log never names an extent that the next start of the same
/// checkpoint removes (ADR-0257 D3).
///
/// Width: 2^63 ids a namespace of a cell. The cursor stays at the last one,
/// whose second create the file system refuses, for the name is there.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct LifeExtentId(u64);

impl LifeExtentId {
    /// The first id a namespace's writes take.
    pub const FIRST: LifeExtentId = LifeExtentId(1);
    /// The last one.
    pub const LAST: LifeExtentId = LifeExtentId(START_ID_BIT - 1);

    /// `id` as a life's, `None` for a start's.
    #[must_use]
    pub fn of(id: ExtentId) -> Option<LifeExtentId> {
        (id.0 & START_ID_BIT == 0).then_some(LifeExtentId(id.0))
    }

    /// The id that follows, or the last one again.
    #[must_use]
    pub fn next(self) -> LifeExtentId {
        LifeExtentId(self.0.saturating_add(1)).min(LifeExtentId::LAST)
    }

    /// The id as a file's.
    #[must_use]
    pub fn id(self) -> ExtentId {
        ExtentId(self.0)
    }

    /// Canary: a client's extent under a start's id, `after` the greatest
    /// one there is.
    #[cfg(inf_canary_cursor_follows_starts)]
    #[must_use]
    pub fn planted(after: ExtentId) -> LifeExtentId {
        LifeExtentId(after.0 + 1)
    }
}

impl Default for LifeExtentId {
    fn default() -> LifeExtentId {
        LifeExtentId::FIRST
    }
}

impl core::fmt::Display for ExtentId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// `blob-NNNNNN.iblob` for extent `id` (zero-padded to at least six
/// digits, wider ids print in full — the tier-file naming rule).
#[must_use]
pub fn extent_file_name(id: ExtentId) -> String {
    format!("blob-{:06}.iblob", id.0)
}

/// Parses an extent file name back to its id; `None` for foreign names
/// (the boot listing must never guess — a name either parses or the
/// file is not an extent).
#[must_use]
pub fn parse_extent_file_name(name: &str) -> Option<ExtentId> {
    let digits = name.strip_prefix("blob-")?.strip_suffix(".iblob")?;
    if digits.len() < 6 || digits.len() > 20 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok().map(ExtentId)
}

/// `blob-NNNNNN.iblob.quarantine` — the boot-orphan quarantine twin
/// (ADR-0096 D2): same bytes, a name no read or listing resolves, so a
/// wrong orphan verdict is recoverable by rename instead of being an
/// `unlink(2)`.
#[must_use]
pub fn quarantined_file_name(id: ExtentId) -> String {
    format!("{}.quarantine", extent_file_name(id))
}

/// Parses a quarantined extent file name back to its id (`None` for
/// foreign names — the [`parse_extent_file_name`] rule).
#[must_use]
pub fn parse_quarantined_file_name(name: &str) -> Option<ExtentId> {
    parse_extent_file_name(name.strip_suffix(".quarantine")?)
}

/// Parsed v1 extent header — the ground truth the orphan sweep and every
/// read verifies against (ADR-0061 D1).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct ExtentHeaderV1 {
    /// Owning cell.
    pub cell: u32,
    /// Owning namespace.
    pub ns: NsId,
    /// The allocate-once extent id (must match the file name).
    pub extent_id: ExtentId,
    /// Exact value bytes in this extent — known at create, so the file
    /// is self-describing from block 0 (no footer; see module doc).
    pub data_len: u64,
}

/// Typed write failure on an extent (ADR-0061 D3). `Fsync` is a typed
/// **abort** — the extent is abandoned and never referenced; callers
/// surface the failure to the writer as an operating error. This is the
/// audited, ADR-defined narrower behavior of the §8.4 rule (see
/// `scripts/check-fsync-fail-stop.sh`); the file is never retried.
#[derive(Debug)]
pub enum ExtentWriteFailure {
    /// A device write failed (short writes included) — the append fails
    /// whole and the extent is abandoned.
    Write(io::Error),
    /// The durability barrier failed — the extent is abandoned; nothing
    /// durable references it, so no promised byte is lost.
    Fsync(io::Error),
}

impl core::fmt::Display for ExtentWriteFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ExtentWriteFailure::Write(e) => write!(f, "extent write failed: {e}"),
            // fsync-fail-stop-allow: Display arm: renders, never handles
            ExtentWriteFailure::Fsync(e) => write!(f, "extent fsync failed (typed abort): {e}"),
        }
    }
}

impl std::error::Error for ExtentWriteFailure {}

impl ExtentWriteFailure {
    /// True when the write failed for space (M4-S21, ADR-0063 D4) — the
    /// caller surfaces `DISKFULL` instead of a generic write failure.
    /// Per-op by design: there is no blob latch (a latch would refuse
    /// the very attempts that are its only recovery probe).
    #[must_use]
    pub fn is_storage_full(&self) -> bool {
        match self {
            ExtentWriteFailure::Write(e) => crate::fs::is_storage_exhausted(e),
            // fsync-fail-stop-allow: is_retryable classifier: false — the ADR-0061 D3 typed abort
            // is never retried
            ExtentWriteFailure::Fsync(_) => false,
        }
    }
}

/// The token of a completely written extent (ADR-0061 D3): constructed by
/// [`ExtentWriter::finish`] after its fdatasync returned, and by
/// [`ExtentWriter::finish_deferred`] before any sync is issued (the caller
/// then owes the barrier). `TieredTable::insert_extent` takes this token; the
/// `StringSetExtent` effect holds a namespace, the key and three integers, not
/// the token, so the type does not make an unfsynced extent unrepresentable in
/// a staged frame. The token is consumed at stage time; it never outlives the
/// mutation that references it.
#[derive(Debug)]
pub struct SealedExtent {
    ns: NsId,
    extent_id: ExtentId,
    data_len: u64,
    device_bytes: u64,
}

impl SealedExtent {
    /// Owning namespace.
    #[must_use]
    pub fn ns(&self) -> NsId {
        self.ns
    }

    /// The durable extent's id.
    #[must_use]
    pub fn extent_id(&self) -> ExtentId {
        self.extent_id
    }

    /// Exact value bytes the extent holds.
    #[must_use]
    pub fn data_len(&self) -> u64 {
        self.data_len
    }

    /// Bytes the writer handed the device over the extent's whole life
    /// (header + frames) — the `blob_bytes` accounting input (ADR-0061
    /// D8; the writer is consumed by `finish`, so the figure rides the
    /// token).
    #[must_use]
    pub fn device_bytes(&self) -> u64 {
        self.device_bytes
    }
}

/// Chunked extent writer over the injected fs seam (the `TierWriter`
/// pattern — blocking writes driven from the plane, never from command
/// futures; the reactor-tier drive reuses the staged intents via
/// `IoOp::LogWrite`/`Fdatasync` plus the coverage-neutral commit-ledger
/// barrier named in ADR-0061 D3). Staging is bounded by construction:
/// one [`BLOB_CHUNK_BYTES`] batch window plus one frame-sized tail — the
/// value is never fully resident (L5; the S17 budget row asserts it).
pub struct ExtentWriter<F: SegmentFs> {
    file: F::File,
    path: PathBuf,
    ns: NsId,
    extent_id: ExtentId,
    /// Declared value length (the header wrote it; `finish` asserts it
    /// was reached exactly — a mismatch is a programmer error).
    data_len: u64,
    /// Value bytes appended so far.
    written: u64,
    /// Partial tail-frame payload (zero-padded on write).
    tail: Box<[u8]>,
    tail_fill: usize,
    /// Single-block window (header + partial tail frame).
    staging: FrameStaging,
    /// Multi-frame append batch (one device write per full window — L3).
    batch: FrameStaging,
    batch_frames: usize,
    batch_first_frame: u64,
    /// Bytes handed to the device (header + every frame write) — the
    /// `blob_bytes` accounting leg (ADR-0061 D8).
    device_bytes: u64,
}

/// Refuses a value length no extent file has.
fn check_extent_geometry(data_len: u64) -> io::Result<()> {
    if data_len == 0 || checked_extent_device_bytes(data_len).is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid extent geometry"));
    }
    Ok(())
}

impl<F: SegmentFs> ExtentWriter<F> {
    /// Creates `shard_dir/cold/blob-NNNNNN.iblob` in `mode` with its
    /// header block and dir-fsync barriers (the name must be durable
    /// before the content can be referenced — the segment-create rule;
    /// `dir_fsync_fail` covers the barrier).
    ///
    /// # Errors
    /// I/O failures from the fs seam — including the typed `Unsupported`
    /// refusal when `Direct` does not take effect (ADR-0054 D3) and
    /// ENOSPC surfaced typed (the S21 blob taxonomy: refusal, never
    /// corruption). `InvalidInput` for zero bytes or a length whose
    /// framed device size is unrepresentable; no file is created.
    pub fn create(
        fs: &F,
        shard_dir: &Path,
        id: ExtentId,
        cell: u32,
        ns: NsId,
        data_len: u64,
        mode: TierIoMode,
    ) -> io::Result<ExtentWriter<F>> {
        check_extent_geometry(data_len)?;
        let cold_dir = shard_dir.join("cold");
        fs.create_dir_all(&cold_dir)?;
        fs.sync_dir(shard_dir)?;
        let writer = ExtentWriter::create_unnamed(fs, &cold_dir, id, cell, ns, data_len, mode)?;
        if inf_foundation::fault::fire(crate::fault::DIR_FSYNC_FAIL) {
            return Err(crate::fault::injected(crate::fault::DIR_FSYNC_FAIL));
        }
        fs.sync_dir(&cold_dir)?;
        Ok(writer)
    }

    /// The file and its header, its name in the directory's cache alone:
    /// the caller owes the two directory syncs [`create`](Self::create)
    /// pays, and pays them before anything durable names the extent.
    fn create_unnamed(
        fs: &F,
        cold_dir: &Path,
        id: ExtentId,
        cell: u32,
        ns: NsId,
        data_len: u64,
        mode: TierIoMode,
    ) -> io::Result<ExtentWriter<F>> {
        check_extent_geometry(data_len)?;
        let path = cold_dir.join(extent_file_name(id));
        let mut file = fs.create_tier(&path, mode)?;
        let mut staging = FrameStaging::new(1);
        let header = staging.frame_mut();
        header.fill(0);
        header[0..4].copy_from_slice(BLOB_MAGIC);
        header[4..8].copy_from_slice(&1u32.to_le_bytes()); // format version
        header[8..12].copy_from_slice(&cell.to_le_bytes());
        header[12..16].copy_from_slice(&ns.0.to_le_bytes());
        header[16..24].copy_from_slice(&id.0.to_le_bytes());
        header[24..32].copy_from_slice(&data_len.to_le_bytes());
        let crc = crc32c(&header[..BLOB_HEADER_CRC_COVER]);
        header[32..36].copy_from_slice(&crc.to_le_bytes());
        file.write_at(0, header)?;
        Ok(ExtentWriter {
            file,
            path,
            ns,
            extent_id: id,
            data_len,
            written: 0,
            tail: vec![0u8; TIER_FRAME_DATA].into_boxed_slice(),
            tail_fill: 0,
            staging,
            batch: FrameStaging::new(TIER_BATCH_FRAMES),
            batch_frames: 0,
            batch_first_frame: 0,
            device_bytes: BLOB_HEADER_BYTES as u64,
        })
    }

    /// Appends one chunk of the value. Chunks arrive in order and the
    /// total must land exactly on the declared `data_len` by
    /// [`finish`](Self::finish) — both asserted (caller arithmetic, not
    /// operating conditions).
    ///
    /// # Errors
    /// I/O failures from the fs seam (`blob_short_write` injects here).
    ///
    /// # Panics
    /// Panics when the chunk would exceed the declared length.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: tail_fill < TIER_FRAME_DATA on entry to each pass (reset when it \
                  reaches it), take <= the room left in the tail, and written + take <= \
                  data_len by the assert above the loop"
    )]
    pub fn append_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        assert!(
            self.data_len.checked_sub(self.written).is_some_and(|room| bytes.len() as u64 <= room),
            "chunks must not exceed the declared extent length"
        );
        let mut bytes = bytes;
        while !bytes.is_empty() {
            let take = bytes.len().min(TIER_FRAME_DATA - self.tail_fill);
            self.tail[self.tail_fill..self.tail_fill + take].copy_from_slice(&bytes[..take]);
            self.tail_fill += take;
            self.written += take as u64;
            bytes = &bytes[take..];
            if self.tail_fill == TIER_FRAME_DATA {
                self.stage_full_frame()?;
                self.tail.fill(0);
                self.tail_fill = 0;
            }
        }
        Ok(())
    }

    /// Stages the (full) tail frame into the append batch; the batch
    /// reaches the device as one multi-frame write when the window fills
    /// (L3 — never one syscall per frame).
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: batch_frames < TIER_BATCH_FRAMES here — flush_batch zeroes it the \
                  moment it reaches the window — and the frame index is a u64 quotient"
    )]
    fn stage_full_frame(&mut self) -> io::Result<()> {
        debug_assert_eq!(self.tail_fill, TIER_FRAME_DATA, "staging a full frame");
        let frame_index = self.last_frame_index();
        if self.batch_frames == 0 {
            self.batch_first_frame = frame_index;
        }
        debug_assert_eq!(
            frame_index,
            self.batch_first_frame + self.batch_frames as u64,
            "batched frames are consecutive"
        );
        let crc = crc32c(&self.tail);
        let slot = self.batch.slot_mut(self.batch_frames);
        slot[..TIER_FRAME_DATA].copy_from_slice(&self.tail);
        slot[TIER_FRAME_DATA..].copy_from_slice(&crc.to_le_bytes());
        self.batch_frames += 1;
        if self.batch_frames == TIER_BATCH_FRAMES {
            self.flush_batch()?;
        }
        Ok(())
    }

    /// Index of the frame holding the last appended byte.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: every caller holds a non-empty tail (`tail_fill > 0`, tested in \
                  `finish*`, or == TIER_FRAME_DATA in `stage_full_frame`), and `append_chunk` \
                  adds to `written` whatever it adds to `tail_fill`, so written >= 1"
    )]
    fn last_frame_index(&self) -> u64 {
        const FRAME_DATA: u64 = TIER_FRAME_DATA as u64;
        (self.written - 1) / FRAME_DATA
    }

    /// Bytes handed to the device, summed. Saturating: the figure is
    /// bounded by `extent_device_bytes(data_len)`, which saturates too.
    fn account_device_bytes(&mut self, len: u64) {
        self.device_bytes = self.device_bytes.saturating_add(len);
    }

    /// One device write for the staged batch (aligned offset, aligned
    /// length, aligned memory — legal in both I/O modes).
    fn flush_batch(&mut self) -> io::Result<()> {
        if self.batch_frames == 0 {
            return Ok(());
        }
        let offset = extent_frame_offset(self.batch_first_frame);
        let count = self.batch_frames;
        self.batch_frames = 0;
        let bytes = self.batch.filled(count);
        let len = bytes.len() as u64;
        device_write(&mut self.file, offset, bytes)?;
        self.account_device_bytes(len);
        Ok(())
    }

    /// Final tail frame + fdatasync; the returned token is the **only**
    /// proof-of-durability object reference position accepts (ADR-0061
    /// D3 — the ordering rule made structural).
    ///
    /// # Errors
    /// [`ExtentWriteFailure`] — either class **abandons** the extent:
    /// the caller surfaces a typed error, quarantines the id (never
    /// reused, never referenced), and the orphan sweep reclaims the
    /// file. `blob_fsync_err` injects the barrier failure.
    ///
    /// # Panics
    /// Panics when fewer bytes than declared were appended.
    pub fn finish(mut self) -> Result<SealedExtent, ExtentWriteFailure> {
        assert_eq!(self.written, self.data_len, "an extent finishes at its declared length");
        self.flush_batch().map_err(ExtentWriteFailure::Write)?;
        if self.tail_fill > 0 {
            let offset = extent_frame_offset(self.last_frame_index());
            let frame = self.staging.frame_mut();
            frame.fill(0);
            frame[..self.tail_fill].copy_from_slice(&self.tail[..self.tail_fill]);
            let crc = crc32c(&frame[..TIER_FRAME_DATA]);
            frame[TIER_FRAME_DATA..].copy_from_slice(&crc.to_le_bytes());
            device_write(&mut self.file, offset, frame).map_err(ExtentWriteFailure::Write)?;
            self.account_device_bytes(TIER_FRAME_BYTES as u64);
        }
        // ADR-0061 D3/D9 `blob_fsync_err`: the barrier fails — typed
        // abort; the extent is abandoned, nothing durable references it.
        if inf_foundation::fault::fire(crate::fault::BLOB_FSYNC_ERR) {
            // fsync-fail-stop-allow: blob_fsync_err injection: constructs and returns typed
            return Err(ExtentWriteFailure::Fsync(crate::fault::injected(
                crate::fault::BLOB_FSYNC_ERR,
            )));
        }
        // fsync-fail-stop-allow: the extent barrier: mapped to ExtentWriteFailure::Fsync and
        // propagated with `?`
        self.file.sync_data().map_err(ExtentWriteFailure::Fsync)?;
        Ok(SealedExtent {
            ns: self.ns,
            extent_id: self.extent_id,
            data_len: self.data_len,
            device_bytes: self.device_bytes,
        })
    }

    /// [`finish`](Self::finish) with the fdatasync deferred to the
    /// commit ledger (M4-S26 realizing ADR-0061 D3): writes the tail
    /// frame and returns the durability token **plus the open handle**.
    /// The caller MUST register the handle as a coverage-neutral ledger
    /// barrier (`GroupCommit::register_extent`) before staging the
    /// referencing record, in one synchronous block — the
    /// done-prefix rule then fences the referencing ack behind the
    /// extent's fdatasync, and a barrier failure freezes the durable
    /// plane (`on_fsync_error` — the ADR's failure half).
    ///
    /// # Errors
    /// Write failures (the fdatasync itself rides the driver).
    pub fn finish_deferred(mut self) -> Result<(SealedExtent, F::File), ExtentWriteFailure> {
        assert_eq!(self.written, self.data_len, "an extent finishes at its declared length");
        self.flush_batch().map_err(ExtentWriteFailure::Write)?;
        if self.tail_fill > 0 {
            let offset = extent_frame_offset(self.last_frame_index());
            let frame = self.staging.frame_mut();
            frame.fill(0);
            frame[..self.tail_fill].copy_from_slice(&self.tail[..self.tail_fill]);
            let crc = crc32c(&frame[..TIER_FRAME_DATA]);
            frame[TIER_FRAME_DATA..].copy_from_slice(&crc.to_le_bytes());
            device_write(&mut self.file, offset, frame).map_err(ExtentWriteFailure::Write)?;
            self.account_device_bytes(TIER_FRAME_BYTES as u64);
        }
        let sealed = SealedExtent {
            ns: self.ns,
            extent_id: self.extent_id,
            data_len: self.data_len,
            device_bytes: self.device_bytes,
        };
        Ok((sealed, self.file))
    }

    /// Bytes handed to the device so far (header + frames) — the
    /// `blob_bytes` accounting input (ADR-0061 D8).
    #[must_use]
    pub fn device_bytes(&self) -> u64 {
        self.device_bytes
    }

    /// Resident staging capacity (batch window + block window + tail) —
    /// the L5 term the S17 staging-bound assert reads.
    #[must_use]
    pub fn staging_bytes(&self) -> usize {
        const FIXED_BYTES: usize = BLOB_CHUNK_BYTES + TIER_FRAME_BYTES;
        FIXED_BYTES.saturating_add(self.tail.len())
    }

    /// The extent file's path (tests and the plane's pin bookkeeping).
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The one device-write funnel for extent bytes — every value byte
/// reaches the fd here, so `blob_short_write` covers the whole surface.
fn device_write<File: SegmentFile>(file: &mut File, offset: u64, bytes: &[u8]) -> io::Result<()> {
    // ADR-0063 D4 `blob_write_nospace`: the device refuses the
    // allocation — no byte lands, the write fails `StorageFull`-typed;
    // the caller abandons the extent (per-op `DISKFULL`, never a latch).
    if inf_foundation::fault::fire(crate::fault::BLOB_WRITE_NOSPACE) {
        return Err(crate::fault::injected_nospace(crate::fault::BLOB_WRITE_NOSPACE));
    }
    // ADR-0061 D9 `blob_short_write`: the device accepts a prefix and
    // the write FAILS — the caller abandons the extent whole.
    if inf_foundation::fault::fire(crate::fault::BLOB_SHORT_WRITE) {
        let _ = crate::tier::write_torn_prefix(file, offset, bytes, bytes.len() / 2);
        return Err(crate::fault::injected(crate::fault::BLOB_SHORT_WRITE));
    }
    file.write_at(offset, bytes)
}

/// Device offset of extent frame `frame` (header block first — the tier
/// arithmetic with the blob header).
///
/// Saturating: a frame index no file can hold addresses `u64::MAX`, never a
/// wrapped real frame. Every consumer stays bounded by bytes its caller
/// holds: the writers and the synchronous reader address frames of bytes
/// their caller appended or assembled, where a saturated position fails
/// typed, and the cold read path's `ColdReads::enqueue` refuses any
/// position above the driver's range, `u64::MAX` included (ADR-0167 D6,
/// ADR-0165).
#[must_use]
pub fn extent_frame_offset(frame: u64) -> u64 {
    frame.saturating_mul(TIER_FRAME_BYTES as u64).saturating_add(BLOB_HEADER_BYTES as u64)
}

/// On-disk size of a complete extent holding `data_len` value bytes:
/// the header block plus whole CRC frames. The disk-budget accounting's
/// per-extent term (M4-S19, ADR-0062 D5) — one formula, shared with the
/// writer's cumulative figure so the two can never drift.
///
/// Saturating accounting: header parsing and writer creation refuse
/// unrepresentable geometry. Callers folding these terms must saturate
/// too, so a full device cannot wrap into available admission headroom.
#[must_use]
pub fn extent_device_bytes(data_len: u64) -> u64 {
    checked_extent_device_bytes(data_len).unwrap_or(u64::MAX)
}

fn checked_extent_device_bytes(data_len: u64) -> Option<u64> {
    data_len
        .div_ceil(TIER_FRAME_DATA as u64)
        .checked_mul(TIER_FRAME_BYTES as u64)?
        .checked_add(BLOB_HEADER_BYTES as u64)
}

/// Parses a v1 extent header block from untrusted bytes (ADR-0061 D9,
/// L9 — typed, bounded; `extent_decode` fuzzes exactly this).
///
/// # Errors
/// [`TierDecodeError`] naming the first check that failed (`Geometry`
/// for a zero `data_len` or an unrepresentable framed device size).
pub fn parse_extent_header(block: &[u8]) -> Result<ExtentHeaderV1, TierDecodeError> {
    if block.len() < BLOB_HEADER_CRC_COVER + 4 {
        return Err(TierDecodeError::TooShort);
    }
    if &block[0..4] != BLOB_MAGIC {
        return Err(TierDecodeError::BadMagic);
    }
    let version = u32::from_le_bytes(block[4..8].try_into().expect("4 bytes"));
    if version != 1 {
        return Err(TierDecodeError::BadVersion(version));
    }
    let stored = u32::from_le_bytes(block[32..36].try_into().expect("4 bytes"));
    if crc32c(&block[..BLOB_HEADER_CRC_COVER]) != stored {
        return Err(TierDecodeError::BadCrc);
    }
    let cell = u32::from_le_bytes(block[8..12].try_into().expect("4 bytes"));
    let ns = NsId(u32::from_le_bytes(block[12..16].try_into().expect("4 bytes")));
    let extent_id = ExtentId(u64::from_le_bytes(block[16..24].try_into().expect("8 bytes")));
    let data_len = u64::from_le_bytes(block[24..32].try_into().expect("8 bytes"));
    if data_len == 0 || checked_extent_device_bytes(data_len).is_none() {
        return Err(TierDecodeError::Geometry);
    }
    Ok(ExtentHeaderV1 { cell, ns, extent_id, data_len })
}

/// Reads and verifies an extent file's header — exactly one block read
/// (the orphan sweep and the reopen path both use this; content frames
/// verify lazily, on read, exactly like tier files).
///
/// # Errors
/// I/O failures from the fs seam; `InvalidData` wrapping the typed
/// decode error when the header does not verify.
pub fn probe_extent_file<F: SegmentFs>(fs: &F, path: &Path) -> io::Result<ExtentHeaderV1> {
    let file = fs.open_read(path)?;
    let mut block = vec![0u8; BLOB_HEADER_BYTES];
    let got = read_full(&file, 0, &mut block)?;
    parse_extent_header(&block[..got])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{path:?}: {e}")))
}

/// What [`inspect_extent_bytes`] found — verification's view of one
/// extent-file image.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ExtentSummary {
    /// The verified header.
    pub header: ExtentHeaderV1,
    /// Whole frames present in the image.
    pub frames: u64,
    /// Frames the declared `data_len` requires.
    pub expected_frames: u64,
    /// Every expected frame is present and CRC-valid — the shape every
    /// *referenced* extent has by the ordering rule; anything else is an
    /// orphan the sweep reclaims without reading it.
    pub complete: bool,
    /// First expected frame whose CRC fails, if any.
    pub first_bad_frame: Option<u64>,
}

/// The untrusted-input decoder (ADR-0061 D9, L9 — `extent_decode`
/// drives exactly this): header parse, geometry, then frame-CRC
/// verification over the expected range. Iterative, bounded by the
/// input length, never panicking on any byte pattern.
///
/// # Errors
/// [`TierDecodeError`] from the header parse only — an incomplete or
/// corrupt body is a *summary* fact (`complete == false`), because an
/// unreferenced extent in any state is the same thing: garbage.
pub fn inspect_extent_bytes(bytes: &[u8]) -> Result<ExtentSummary, TierDecodeError> {
    if bytes.len() < BLOB_HEADER_BYTES {
        return Err(TierDecodeError::TooShort);
    }
    let header = parse_extent_header(&bytes[..BLOB_HEADER_BYTES])?;
    let body = &bytes[BLOB_HEADER_BYTES..];
    let frames = (body.len() / TIER_FRAME_BYTES) as u64;
    let expected_frames = header.data_len.div_ceil(TIER_FRAME_DATA as u64);
    let mut first_bad_frame = None;
    let checkable = usize::try_from(frames.min(expected_frames)).unwrap_or(usize::MAX);
    for (frame, block) in body.chunks_exact(TIER_FRAME_BYTES).take(checkable).enumerate() {
        let stored = u32::from_le_bytes(block[TIER_FRAME_DATA..].try_into().expect("4 bytes"));
        if crc32c(&block[..TIER_FRAME_DATA]) != stored {
            first_bad_frame = Some(frame as u64);
            break;
        }
    }
    let complete = frames >= expected_frames && first_bad_frame.is_none();
    Ok(ExtentSummary { header, frames, expected_frames, complete, first_bad_frame })
}

/// Chunked, CRC-verified extent reads over one open file. The window is
/// bounded by [`BLOB_CHUNK_BYTES`] plus one frame — the reader never
/// holds more, which is the read half of the S17 staging bound (L5).
pub struct ExtentReader<File: SegmentFile> {
    file: File,
    data_len: u64,
    window: Vec<u8>,
}

impl<File: SegmentFile> ExtentReader<File> {
    /// Opens a reader over an already-verified extent (`data_len` from
    /// the header probe or the record's reference — the pair assertion
    /// happens at [`read`](Self::read) bounds).
    pub fn new(file: File, data_len: u64) -> ExtentReader<File> {
        ExtentReader { file, data_len, window: Vec::new() }
    }

    /// The underlying raw fd, when the tier has real fds — the plane's
    /// async blob-read path targets it with `IoOp::TierRead` while this
    /// reader (held across the await) keeps the handle open (M4-S26).
    #[must_use]
    pub fn raw_fd(&self) -> Option<std::os::fd::RawFd> {
        self.file.raw_fd()
    }

    /// Reads `[offset, offset + len)` of the value into `out`
    /// (appended), verifying every covering frame's CRC. One call reads
    /// at most [`BLOB_CHUNK_BYTES`] — callers stream larger ranges in
    /// chunks (the whole point of extents).
    ///
    /// # Errors
    /// I/O failures from the fs seam; `Ok(Err(TierCorruption))` when a
    /// covering frame fails its CRC — served-data corruption, typed
    /// (§3.1: the durable copy is authoritative only when it verifies).
    ///
    /// # Panics
    /// Panics when the requested range exceeds the extent's `data_len`
    /// or the chunk budget — caller arithmetic, not operating
    /// conditions.
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        reason = "bound: len <= BLOB_CHUNK_BYTES (asserted), so tier_frame_span returns at most \
                  TIER_BATCH_FRAMES + 2 frames (a u32) and a skip < TIER_FRAME_DATA; taken <= len \
                  because each take is capped by len - taken"
    )]
    pub fn read(
        &mut self,
        offset: u64,
        len: usize,
        out: &mut Vec<u8>,
    ) -> io::Result<Result<(), TierCorruption>> {
        assert!(len <= BLOB_CHUNK_BYTES, "extent reads are chunk-bounded (stream larger ranges)");
        assert!(
            self.data_len.checked_sub(offset).is_some_and(|room| len as u64 <= room),
            "extent read inside the value range (offset {offset} + len {len} > {})",
            self.data_len
        );
        if len == 0 {
            return Ok(Ok(()));
        }
        let (first_frame, frame_count, skip) = tier_frame_span(offset, len);
        let window_len = frame_count as usize * TIER_FRAME_BYTES;
        // Exact growth, never amortized doubling: the window is the
        // reader's whole resident staging and the AC 2 bound is checked
        // against its capacity — a doubled allocation would double the
        // reported term for zero benefit.
        if self.window.capacity() < window_len {
            self.window = Vec::new();
            self.window.reserve_exact(window_len);
        }
        self.window.resize(window_len, 0);
        let device_at = extent_frame_offset(first_frame);
        let got = read_full(&self.file, device_at, &mut self.window)?;
        if got < window_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "extent shorter than its declared frames",
            ));
        }
        // Verify-then-append per frame, straight into the caller's
        // buffer: streamed reads compose (append, never replace) and the
        // reader's resident staging is exactly one window — the ≤ 2×
        // chunk-budget bound holds with the caller's own chunk counted
        // (AC 2; `tier_extract` replaces its output, so it is not usable
        // here).
        let mut taken = 0usize;
        let mut in_frame = skip;
        for (frame, block) in self.window.chunks_exact(TIER_FRAME_BYTES).enumerate() {
            let stored = u32::from_le_bytes(block[TIER_FRAME_DATA..].try_into().expect("4 bytes"));
            if crc32c(&block[..TIER_FRAME_DATA]) != stored {
                return Ok(Err(TierCorruption { window_frame: frame as u32 }));
            }
            let take = (len - taken).min(TIER_FRAME_DATA - in_frame);
            out.extend_from_slice(&block[in_frame..in_frame + take]);
            taken += take;
            in_frame = 0;
        }
        debug_assert_eq!(taken, len, "the window covers the requested span");
        Ok(Ok(()))
    }

    /// Resident window capacity — the L5 read-side staging term
    /// (bounded by the chunk budget plus one frame).
    #[must_use]
    pub fn staging_bytes(&self) -> usize {
        self.window.capacity()
    }
}

/// Lists extent ids present in `shard_dir/cold/`, ascending — **names
/// only**, no content reads (ADR-0061 D6's collection, for the tests, the
/// crash matrix and the simulator's oracle). Every batch of the directory's
/// listing is collected: a whole listing, so a call names `cold/`'s bound
/// beside it. A missing `cold/` directory is an empty list, not an error.
///
/// # Errors
/// I/O failures from the directory listing itself.
pub fn list_extent_ids<F: SegmentFs>(fs: &F, shard_dir: &Path) -> io::Result<Vec<ExtentId>> {
    cold_ids(fs, shard_dir, parse_extent_file_name)
}

/// The ids `parse` reads from the names of `shard_dir/cold/`, every batch
/// of its listing, ascending; a name that is not UTF-8 is foreign and
/// parses as none. An absent directory lists none.
fn cold_ids<F: SegmentFs>(
    fs: &F,
    shard_dir: &Path,
    parse: fn(&str) -> Option<ExtentId>,
) -> io::Result<Vec<ExtentId>> {
    let OpenedDir::Open(mut stream) = fs.open_listing(&shard_dir.join("cold"))? else {
        return Ok(Vec::new());
    };
    let mut batch = NameBatch::new();
    let mut ids = Vec::new();
    // Bound: the directory's names; each `More` batch holds one at least.
    loop {
        let end = stream.next_batch(&mut batch)?;
        ids.extend(batch.iter().filter_map(OsStr::to_str).filter_map(parse));
        match end {
            BatchEnd::More => {}
            BatchEnd::End => break,
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

/// Fill `buf` from `offset`, looping over partial reads (the
/// `SegmentFile::read_at` contract: "partial reads are legal — readers
/// loop", F-L04-10). Returns the bytes read; short only at EOF, so a
/// short return is the honest "the file really is shorter".
fn read_full<File: SegmentFile>(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut read = 0usize;
    while read < buf.len() {
        let n = file.read_at(offset.saturating_add(read as u64), &mut buf[read..])?;
        if n == 0 {
            break;
        }
        read = crate::fs::advance_read(read, n, buf.len())?;
    }
    Ok(read)
}

/// Opens an existing extent for reading in `mode` (cold blob reads).
///
/// # Errors
/// I/O failures from the fs seam; `InvalidData` when the header does
/// not verify or names a different extent.
pub fn open_extent<F: SegmentFs>(
    fs: &F,
    shard_dir: &Path,
    id: ExtentId,
    mode: TierIoMode,
) -> io::Result<ExtentReader<F::File>> {
    let path = shard_dir.join("cold").join(extent_file_name(id));
    let header = probe_extent_file(fs, &path)?;
    if header.extent_id != id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("extent {path:?} header names id {} (expected {id})", header.extent_id),
        ));
    }
    let file = fs.open_tier(&path, mode)?;
    Ok(ExtentReader::new(file, header.data_len))
}

/// Unlinks one extent file (reclaim + orphan sweep). Failure is
/// **non-fatal and counted** (`blob_unlink_fail` — the `tier_unlink_fail`
/// posture, ADR-0061 D5): the durable truth never names a reclaimable
/// extent, so a failed unlink defers disk space, never durability; the
/// caller re-offers the candidate and the boot sweep re-drives it.
///
/// An already-absent file is **success**: a death replayed from the WAL
/// tail legitimately re-offers an extent unlinked in a prior life
/// (ADR-0061 D6 — the checkpoint restored the reference, the replayed
/// death killed it again), and "already gone" is the goal state.
///
/// # Errors
/// The typed I/O failure — callers count it and retry next round.
pub fn unlink_extent_file<F: SegmentFs>(fs: &F, shard_dir: &Path, id: ExtentId) -> io::Result<()> {
    if inf_foundation::fault::fire(crate::fault::BLOB_UNLINK_FAIL) {
        return Err(crate::fault::injected(crate::fault::BLOB_UNLINK_FAIL));
    }
    let path = shard_dir.join("cold").join(extent_file_name(id));
    #[allow(
        clippy::disallowed_methods,
        reason = "unlink: the primitive: its caller names the receipt"
    )]
    let removed = fs.remove_file(&path);
    match removed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Lists quarantined extent ids in `shard_dir/cold/`, ascending — names
/// only, the [`list_extent_ids`] rule (ADR-0096 D3: the boot collection
/// partitions the directory; both halves advance the id cursor), a whole
/// listing likewise.
///
/// # Errors
/// I/O failures from the directory listing itself.
pub fn list_quarantined_extent_ids<F: SegmentFs>(
    fs: &F,
    shard_dir: &Path,
) -> io::Result<Vec<ExtentId>> {
    cold_ids(fs, shard_dir, parse_quarantined_file_name)
}

/// Quarantines one boot-orphan extent file (ADR-0096 D2): an atomic
/// rename to the `.quarantine` twin — the bytes survive the life, reads
/// of the id fail typed, and the next boot delivers the second verdict.
/// No directory fsync: a rename lost to a crash re-lists the file as an
/// orphan and re-quarantines (idempotent). An already-absent source is
/// **success** — either the file is already quarantined (re-listed next
/// boot) or already gone.
///
/// # Errors
/// The typed I/O failure — callers defer the candidate and retry.
pub fn quarantine_extent_file<F: SegmentFs>(
    fs: &F,
    shard_dir: &Path,
    id: ExtentId,
) -> io::Result<()> {
    let cold = shard_dir.join("cold");
    #[allow(
        clippy::disallowed_methods,
        reason = "unlink: the primitive: its caller names the receipt"
    )]
    let renamed =
        fs.rename(&cold.join(extent_file_name(id)), &cold.join(quarantined_file_name(id)));
    match renamed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Revives one quarantined extent (ADR-0096 D3): renames the
/// `.quarantine` twin back so reads resolve again. `Ok(false)` when
/// there was nothing to revive (already revived, or the file is gone —
/// reads answer that typed); the caller counts `Ok(true)`.
///
/// # Errors
/// The typed I/O failure from the rename itself.
pub fn revive_extent_file<F: SegmentFs>(
    fs: &F,
    shard_dir: &Path,
    id: ExtentId,
) -> io::Result<bool> {
    let cold = shard_dir.join("cold");
    #[allow(
        clippy::disallowed_methods,
        reason = "unlink: the primitive: its caller names the receipt"
    )]
    let renamed =
        fs.rename(&cold.join(quarantined_file_name(id)), &cold.join(extent_file_name(id)));
    match renamed {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Unlinks one quarantined extent file — the second-verdict disposal
/// (ADR-0096 D4). Same contract as [`unlink_extent_file`]: non-fatal,
/// already-absent is success.
///
/// # Errors
/// The typed I/O failure — callers count it and retry next round.
pub fn unlink_quarantined_file<F: SegmentFs>(
    fs: &F,
    shard_dir: &Path,
    id: ExtentId,
) -> io::Result<()> {
    if inf_foundation::fault::fire(crate::fault::BLOB_UNLINK_FAIL) {
        return Err(crate::fault::injected(crate::fault::BLOB_UNLINK_FAIL));
    }
    let path = shard_dir.join("cold").join(quarantined_file_name(id));
    #[allow(
        clippy::disallowed_methods,
        reason = "unlink: the primitive: its caller names the receipt"
    )]
    let removed = fs.remove_file(&path);
    match removed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: a whole listing of a fixture directory")]
mod tests {
    use super::*;
    use crate::fs::mem::MemFs;
    use crate::fs::sim::SimDisk;
    use inf_foundation::fault::{self, FaultSpec};
    use std::path::Path;

    const SHARD: &str = "/shard-0";

    #[test]
    fn extent_geometry_refuses_unrepresentable_device_lengths() {
        let max_frames =
            (u128::from(u64::MAX) - BLOB_HEADER_BYTES as u128) / TIER_FRAME_BYTES as u128;
        let max_data = (max_frames * TIER_FRAME_DATA as u128) as u64;
        for (data_len, valid) in
            [(1, true), (max_data, true), (max_data + 1, false), (u64::MAX, false), (0, false)]
        {
            let mut block = [0u8; BLOB_HEADER_BYTES];
            block[..4].copy_from_slice(BLOB_MAGIC);
            block[4..8].copy_from_slice(&1u32.to_le_bytes());
            block[24..32].copy_from_slice(&data_len.to_le_bytes());
            let crc = crc32c(&block[..BLOB_HEADER_CRC_COVER]);
            block[32..36].copy_from_slice(&crc.to_le_bytes());
            let result = parse_extent_header(&block);
            if valid {
                assert_eq!(result.unwrap().data_len, data_len);
            } else {
                assert!(matches!(result, Err(TierDecodeError::Geometry)), "{data_len}");
            }
        }
        assert_eq!(extent_device_bytes(u64::MAX), u64::MAX);
        assert_eq!(extent_frame_offset(u64::MAX / TIER_FRAME_BYTES as u64 + 1), u64::MAX);
    }

    #[test]
    fn extent_geometry_refusal_precedes_file_creation() {
        let fs = MemFs::new();
        for data_len in [0, u64::MAX] {
            let result = ExtentWriter::create(
                &fs,
                Path::new(SHARD),
                ExtentId(1),
                0,
                NsId(7),
                data_len,
                TierIoMode::Buffered,
            );
            let error = result.err().expect("unrepresentable geometry refuses");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(fs.list_dir(Path::new(SHARD)).unwrap_err().kind(), io::ErrorKind::NotFound);
        }
    }

    /// An extent handed to its writer has its name on the device: no power
    /// cut takes it, and a refused directory sync refuses the extent.
    #[test]
    fn a_created_extents_name_survives_a_cut() {
        let create = |disk: &SimDisk| {
            let at = Path::new(SHARD);
            ExtentWriter::create(disk, at, ExtentId(1), 0, NsId(7), 1, TierIoMode::Buffered)
        };
        for seed in 0..16 {
            let disk = SimDisk::new();
            drop(create(&disk).expect("the extent"));
            disk.power_cut(seed);
            let left = list_extent_ids(&disk, Path::new(SHARD)).expect("lists");
            assert_eq!(left, [ExtentId(1)], "seed {seed}");
        }
        fault::arm(crate::fault::DIR_FSYNC_FAIL, FaultSpec::Nth(1));
        assert!(create(&SimDisk::new()).is_err(), "the directory's sync was refused");
        fault::disarm_all();
    }

    fn value(len: usize, seed: u8) -> Vec<u8> {
        (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
    }

    fn write_extent(fs: &MemFs, id: u64, bytes: &[u8]) -> SealedExtent {
        let mut w = ExtentWriter::create(
            fs,
            Path::new(SHARD),
            ExtentId(id),
            0,
            NsId(7),
            bytes.len() as u64,
            TierIoMode::Buffered,
        )
        .expect("create");
        // Uneven chunking on purpose — the frame walk must not care.
        for chunk in bytes.chunks(1000) {
            w.append_chunk(chunk).expect("append");
        }
        w.finish().expect("finish")
    }

    #[test]
    fn extent_reader_refuses_an_overreporting_file() {
        let fs = MemFs::new();
        write_extent(&fs, 1, b"value");
        fs.overreport_reads();
        let path = Path::new(SHARD).join("cold").join(extent_file_name(ExtentId(1)));
        let error = probe_extent_file(&fs, &path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("read_at reported"));
    }

    /// F-L04-10: a filesystem that returns short reads (every `pread`
    /// may) must not turn an intact extent into "header does not verify"
    /// / "extent shorter than its declared frames" — both readers loop.
    #[test]
    fn short_reads_are_looped_never_reported_as_corruption() {
        let fs = MemFs::default();
        let bytes = value(2 * TIER_FRAME_DATA + 77, 9);
        let sealed = write_extent(&fs, 3, &bytes);
        assert_eq!(sealed.data_len(), bytes.len() as u64);
        for cap in [1usize, 7, 35, 36, 4095, 4096] {
            fs.set_read_cap(Some(cap));
            let mut reader = open_extent(&fs, Path::new(SHARD), ExtentId(3), TierIoMode::Buffered)
                .unwrap_or_else(|e| panic!("open under a {cap}-byte read cap: {e}"));
            let mut out = Vec::new();
            reader
                .read(0, bytes.len(), &mut out)
                .unwrap_or_else(|e| panic!("read under a {cap}-byte read cap: {e}"))
                .expect("crc");
            assert_eq!(out, bytes, "read cap {cap}");
        }
        fs.set_read_cap(None);
    }

    #[test]
    fn extent_round_trips_across_frame_boundaries() {
        // Goal: bytes written through chunked staging read back exactly,
        // at offsets that start mid-frame and spans that cross frames.
        let fs = MemFs::default();
        let bytes = value(3 * TIER_FRAME_DATA + 123, 5);
        let sealed = write_extent(&fs, 1, &bytes);
        assert_eq!(sealed.data_len(), bytes.len() as u64);
        let mut reader =
            open_extent(&fs, Path::new(SHARD), ExtentId(1), TierIoMode::Buffered).expect("open");
        for (offset, len) in [
            (0usize, bytes.len()),
            (0, 1),
            (4091, 3),
            (TIER_FRAME_DATA, TIER_FRAME_DATA),
            (7000, 9000),
        ] {
            if len > BLOB_CHUNK_BYTES || offset + len > bytes.len() {
                continue;
            }
            let mut out = Vec::new();
            reader.read(offset as u64, len, &mut out).expect("io").expect("crc");
            assert_eq!(out, &bytes[offset..offset + len], "range {offset}+{len}");
        }
        // Streamed reads COMPOSE: many small calls into one buffer
        // reproduce the value exactly (the read contract is append —
        // regression for the extract-replaces-output bug the AC1
        // crash row surfaced).
        let mut streamed = Vec::new();
        let mut offset = 0usize;
        while offset < bytes.len() {
            let take = (bytes.len() - offset).min(1000);
            reader.read(offset as u64, take, &mut streamed).expect("io").expect("crc");
            offset += take;
        }
        assert_eq!(streamed, bytes, "chunked reads append, never replace");
    }

    #[test]
    fn the_header_is_the_ground_truth_the_sweep_reads() {
        // Goal: probe + inspect agree with what the writer declared, and
        // a complete image says so.
        let fs = MemFs::default();
        let bytes = value(2 * TIER_FRAME_DATA, 9);
        write_extent(&fs, 42, &bytes);
        let path = Path::new(SHARD).join("cold").join(extent_file_name(ExtentId(42)));
        let header = probe_extent_file(&fs, &path).expect("probe");
        assert_eq!(header.extent_id, ExtentId(42));
        assert_eq!(header.ns, NsId(7));
        assert_eq!(header.data_len, bytes.len() as u64);
        let image = fs.contents(&path).expect("image");
        let summary = inspect_extent_bytes(&image).expect("inspect");
        assert!(summary.complete, "a finished extent is complete");
        assert_eq!(summary.expected_frames, 2);
        assert_eq!(summary.first_bad_frame, None);
    }

    #[test]
    fn a_torn_image_is_incomplete_never_a_panic() {
        // Goal: the decoder classifies truncated and corrupted images as
        // incomplete (orphan shapes) with typed errors only for the
        // header — never a panic on any byte pattern.
        let fs = MemFs::default();
        let bytes = value(3 * TIER_FRAME_DATA, 3);
        write_extent(&fs, 7, &bytes);
        let path = Path::new(SHARD).join("cold").join(extent_file_name(ExtentId(7)));
        let image = fs.contents(&path).expect("image");
        // Truncated mid-body: incomplete.
        let cut = BLOB_HEADER_BYTES + TIER_FRAME_BYTES + 100;
        let summary = inspect_extent_bytes(&image[..cut]).expect("header still parses");
        assert!(!summary.complete);
        // One flipped payload byte: the covering frame reports bad.
        let mut corrupt = image.clone();
        corrupt[BLOB_HEADER_BYTES + TIER_FRAME_BYTES + 10] ^= 0x40;
        let summary = inspect_extent_bytes(&corrupt).expect("header still parses");
        assert!(!summary.complete);
        assert_eq!(summary.first_bad_frame, Some(1));
        // Garbage header: typed.
        assert_eq!(inspect_extent_bytes(&[0u8; 4096]), Err(TierDecodeError::BadMagic));
    }

    #[test]
    fn names_parse_back_and_foreign_names_do_not() {
        assert_eq!(extent_file_name(ExtentId(3)), "blob-000003.iblob");
        assert_eq!(parse_extent_file_name("blob-000003.iblob"), Some(ExtentId(3)));
        assert_eq!(parse_extent_file_name("blob-1234567890.iblob"), Some(ExtentId(1_234_567_890)));
        assert_eq!(parse_extent_file_name("tier-000003.itier"), None);
        assert_eq!(parse_extent_file_name("blob-3.iblob"), None);
        assert_eq!(parse_extent_file_name("blob-00000a.iblob"), None);
        // ADR-0096: the quarantine twin's name parses back and never
        // aliases the live name (each parser refuses the other's form).
        assert_eq!(quarantined_file_name(ExtentId(3)), "blob-000003.iblob.quarantine");
        assert_eq!(parse_quarantined_file_name("blob-000003.iblob.quarantine"), Some(ExtentId(3)));
        assert_eq!(parse_quarantined_file_name("blob-000003.iblob"), None);
        assert_eq!(parse_extent_file_name("blob-000003.iblob.quarantine"), None);
    }

    /// ADR-0096 D2–D4 file lifecycle: quarantine renames (bytes intact,
    /// out of both the listing and `open_extent`'s reach), revive
    /// restores service, the second-verdict unlink returns the disk —
    /// every step idempotent under an already-absent source.
    #[test]
    fn quarantine_revive_and_second_verdict_lifecycle() {
        let fs = MemFs::default();
        let bytes = value(2000, 9);
        write_extent(&fs, 4, &bytes);
        quarantine_extent_file(&fs, Path::new(SHARD), ExtentId(4)).expect("quarantine");
        assert_eq!(list_extent_ids(&fs, Path::new(SHARD)).expect("ids"), Vec::new());
        assert_eq!(
            list_quarantined_extent_ids(&fs, Path::new(SHARD)).expect("ids"),
            vec![ExtentId(4)]
        );
        assert!(
            open_extent(&fs, Path::new(SHARD), ExtentId(4), TierIoMode::Buffered).is_err(),
            "a quarantined extent does not resolve"
        );
        quarantine_extent_file(&fs, Path::new(SHARD), ExtentId(4))
            .expect("re-quarantine is idempotent success");
        // Revive: the bytes serve again, byte-exact.
        assert!(revive_extent_file(&fs, Path::new(SHARD), ExtentId(4)).expect("revive"));
        let mut reader =
            open_extent(&fs, Path::new(SHARD), ExtentId(4), TierIoMode::Buffered).expect("open");
        let mut out = Vec::new();
        reader.read(0, bytes.len(), &mut out).expect("io").expect("crc");
        assert_eq!(out, bytes, "revival is loss-free");
        assert!(
            !revive_extent_file(&fs, Path::new(SHARD), ExtentId(4)).expect("nothing to revive"),
            "a second revive is a no-op, not an error"
        );
        // Second verdict: quarantine again, then unlink the twin.
        quarantine_extent_file(&fs, Path::new(SHARD), ExtentId(4)).expect("quarantine");
        unlink_quarantined_file(&fs, Path::new(SHARD), ExtentId(4)).expect("unlink twin");
        assert_eq!(list_quarantined_extent_ids(&fs, Path::new(SHARD)).expect("ids"), Vec::new());
        unlink_quarantined_file(&fs, Path::new(SHARD), ExtentId(4))
            .expect("already-absent is success");
    }

    #[test]
    fn listing_returns_extent_ids_only_and_tolerates_absence() {
        let fs = MemFs::default();
        assert_eq!(list_extent_ids(&fs, Path::new(SHARD)).expect("empty"), Vec::new());
        write_extent(&fs, 2, &value(10, 1));
        write_extent(&fs, 9, &value(10, 2));
        let ids = list_extent_ids(&fs, Path::new(SHARD)).expect("ids");
        assert_eq!(ids, vec![ExtentId(2), ExtentId(9)]);
    }

    #[test]
    fn unlink_reclaims_and_the_fault_defers_nonfatally() {
        let fs = MemFs::default();
        write_extent(&fs, 5, &value(10, 1));
        inf_foundation::fault::arm(
            crate::fault::BLOB_UNLINK_FAIL,
            inf_foundation::fault::FaultSpec::Nth(1),
        );
        let deferred = unlink_extent_file(&fs, Path::new(SHARD), ExtentId(5));
        assert!(deferred.is_err(), "the armed unlink fails typed");
        inf_foundation::fault::disarm_all();
        assert_eq!(list_extent_ids(&fs, Path::new(SHARD)).expect("ids"), vec![ExtentId(5)]);
        unlink_extent_file(&fs, Path::new(SHARD), ExtentId(5)).expect("retry succeeds");
        assert_eq!(list_extent_ids(&fs, Path::new(SHARD)).expect("ids"), Vec::new());
    }

    #[test]
    fn write_faults_abandon_the_extent_typed() {
        // Goal: blob_short_write and blob_fsync_err surface typed, and
        // `finish` returns no SealedExtent.
        let fs = MemFs::default();
        inf_foundation::fault::arm(
            crate::fault::BLOB_SHORT_WRITE,
            inf_foundation::fault::FaultSpec::Nth(1),
        );
        // A full batch window of frames forces a mid-append device
        // write — the funnel the fault covers.
        let big = value(TIER_BATCH_FRAMES * TIER_FRAME_DATA + 1, 4);
        let mut w = ExtentWriter::create(
            &fs,
            Path::new(SHARD),
            ExtentId(11),
            0,
            NsId(7),
            big.len() as u64,
            TierIoMode::Buffered,
        )
        .expect("create");
        let failed = w.append_chunk(&big);
        assert!(failed.is_err(), "short write fails the append whole");
        inf_foundation::fault::disarm_all();

        let bytes = value(2 * TIER_FRAME_DATA, 4);
        inf_foundation::fault::arm(
            crate::fault::BLOB_FSYNC_ERR,
            inf_foundation::fault::FaultSpec::Nth(1),
        );
        let mut w = ExtentWriter::create(
            &fs,
            Path::new(SHARD),
            ExtentId(12),
            0,
            NsId(7),
            bytes.len() as u64,
            TierIoMode::Buffered,
        )
        .expect("create");
        w.append_chunk(&bytes).expect("append");
        let aborted = w.finish();
        assert!(
            matches!(aborted, Err(ExtentWriteFailure::Fsync(_))),
            "fsync failure is a typed abort (ADR-0061 D3)"
        );
        inf_foundation::fault::disarm_all();
    }

    #[test]
    fn staging_stays_bounded_regardless_of_value_size() {
        // Goal: the writer's resident staging is a constant (window +
        // tail), independent of the declared length — the structural
        // half of the S17 ≤ 2× chunk-budget AC.
        let fs = MemFs::default();
        let w: ExtentWriter<MemFs> = ExtentWriter::create(
            &fs,
            Path::new(SHARD),
            ExtentId(20),
            0,
            NsId(7),
            1 << 30, // a declared GiB costs no more staging than a KiB
            TierIoMode::Buffered,
        )
        .expect("create");
        assert!(
            w.staging_bytes() <= 2 * BLOB_CHUNK_BYTES,
            "writer staging {} exceeds 2x chunk budget {}",
            w.staging_bytes(),
            2 * BLOB_CHUNK_BYTES
        );
    }
}
