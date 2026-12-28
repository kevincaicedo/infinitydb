//! Named fault points this crate declares (M2-S16, §8.4). The registry —
//! arming, triggers, thread-locality, the compiled-out cost contract —
//! lives in `inf_foundation::fault`; this module owns the *names* and the
//! inventory the CI coverage check (`scripts/check-fault-points.sh`)
//! enforces: every name below must be exercised by at least one test, or
//! the build fails (coverage cannot rot).
//!
//! Each point fires at the code site that owns the mechanism and injects
//! its documented failure:
//!
//! - point — site — documented failure path
//! - ---|---|---
//! - `log_append_short_write` — `SegmentRotor::commit_frame` — write cut short, typed
//!   `LogError::Io` — the frame never fully lands and the caller must treat the append as failed
//! - `torn_frame` — `SegmentRotor::commit_frame` — prefix lands, call *succeeds*
//!   (lying-disk/power-cut physics) — meaningful only as the final write before a crash; recovery
//!   truncates the torn tail (M2-S14)
//! - `fsync_err` — `SegmentRotor::rotate` (seal fsync) — typed `LogError::Fsync` — non-recoverable
//!   by contract (§8.4 fsyncgate rule)
//! - `power_cut_after_seal` — `SegmentRotor::rotate`, after the seal fsync succeeded — typed error
//!   standing in for process death: the sealed segment is durable, nothing after it exists
//! - `manifest_rename_fail` — `meta::write_envelope` step 5 — swap aborts; the committed envelope
//!   (old recovery unit) remains authoritative
//! - `dir_fsync_fail` — `meta::sync_names` (a swap's last step, a boot's catalog),
//!   `segment::create_prealloc`,
//!   `scan::create_cell_dirs` — typed error at the barrier that makes a name durable
//! - `prealloc_no_space` — `segment::create_prealloc` — `LogError::NoSpace` — the S02 ENOSPC
//!   discipline: early surfacing, typed refusal, memory namespaces unaffected
//! - `recycle_open_fail` — `SegmentRotor::take_recycled` (the pooled file's open) — typed I/O error
//!   on the pooled file: the generation falls back to a fresh prealloc, counted
//!   (`recycle_fallbacks`), and the pooled file stays a below-floor orphan under its old name
//!   (ADR-0090 A5 / A14 — review 2026-08-30, F-L02-01)
//! - `tier_short_write` — `TierWriter::write_tail_frame` — frame write cut short, typed I/O error —
//!   the append fails whole (M4-S11, ADR-0056 D6)
//! - `tier_torn_frame` — `TierWriter::write_tail_frame` — prefix lands, call *succeeds* —
//!   final-write-before-crash physics; recovery truncates or CRC-refuses per ADR-0056 D5
//! - `tier_fsync_err` — `TierWriter::sync` / `TierWriter::seal` — typed
//!   [`TierWriteFailure::Fsync`](crate::TierWriteFailure) — fatal-by-default, the flushed watermark
//!   freezes (§8.4 applies to tier files)
//! - `tier_footer_torn` — `TierWriter::seal` — crash between data durability and footer durability:
//!   the file recovers as *unsealed* at the manifested watermark, the seal is redone by rule
//! - `tier_dir_open_fail` — `TierFlush::create_file_queued` (the reactor drive's directory holds)
//!   and `TierFlush::create_file` (the seam drive's create) — an I/O error with no errno
//!   (`io::Error::other`), standing in for descriptor exhaustion, before the new file exists: on
//!   the reactor drive before its header write is staged, so the round keeps only ops whose
//!   handles the pipeline owns and the creation retries next slice; on the seam drive the create
//!   refuses with no file left behind — at boot, the demote step's typed refusal (ADR-0174 D5)
//! - `tier_create_fail` — `SimDisk::create_tier`, before the file exists — typed I/O error with no
//!   file made: the shape of a `create_new` refused with no file (`EMFILE`, inode `ENOSPC`,
//!   `EACCES`). The create's residue is still owned and unlinked (`NotFound` answers it), since
//!   whether a file exists is never inferred from the error. It fires in the simulated disk only
//! - `tier_create_post_fail` — `SimDisk::create_tier`, after the file is made and named — typed
//!   I/O error with the file left on the disk and its handle closed: the shape of a real create
//!   whose `create_new` succeeded and whose `set_len`, `O_DIRECT` probe (a `/proc` open, so
//!   `EMFILE` reaches it) or `sync_all` failed. It fires in the simulated disk only, so every
//!   create path running on that disk meets it, and no other filesystem carries it
//! - `tier_open_fail` — `SimDisk::driver_open_tier`, a `TierOpen`'s end (ADR-0242 D7) — the number
//!   `SimDisk::answer_opens_with` set, `EIO` until then: no descriptor exists, and the file and its
//!   name stand. The two create points above fire on a `TierCreate` too, with the same number. It
//!   fires in the simulated disk only
//! - `tier_dir_sync_fail` — `SimDisk::driver_sync_directory_sent`, a `DirSync`'s end — `EIO`, and
//!   every name of the directory not yet durable is lost to a cut, one made after the sync was sent
//!   included; no later sync proves any (ADR-0255 D8). It fires in the simulated disk only
//! - `tier_close_fail` — `SimFile::close_reporting`, after the handle's fd left the disk's open
//!   table — `EIO`, Linux's order: the number is released, then the error reported. The final
//!   close of a retiring tier file's handle (ADR-0156 D3) reports it and never closes again; the
//!   disk logs the close with the point's name. It fires in the simulated disk only
//! - `tier_unlink_fail` — `SegmentFs::unlink_tier`, the trait's default and inside the simulated
//!   disk's own call, which logs the attempt — typed I/O error with no OS errno, **non-fatal and
//!   counted** (M4-S15, ADR-0059 D3): the durable truth already excludes the file — space is
//!   deferred, never durability; the owner's paced retry and the boot GC both re-drive it
//! - `blob_short_write` — `blob::device_write` — extent write cut short, typed I/O error — the
//!   append fails whole and the extent is abandoned (M4-S17, ADR-0061 D9)
//! - `blob_fsync_err` — `ExtentWriter::finish` — typed
//!   [`ExtentWriteFailure::Fsync`](crate::ExtentWriteFailure) — a **typed abort**, the ADR-0061 D3
//!   narrower behavior: nothing durable references the extent, the file is abandoned (never
//!   retried),
//!   the id is quarantined
//! - `blob_unlink_fail` — `blob::unlink_extent_file` — typed I/O error, **non-fatal and counted** —
//!   the `tier_unlink_fail` posture: reclaim defers, the sweep re-drives (M4-S17, ADR-0061 D5)
//! - `tier_write_nospace` — `tier::device_write` — `StorageFull`-kind write refusal, no byte lands
//!   (M4-S21, ADR-0063 D4): the flush slice fails typed, the store latches its device leg, MAINTAIN
//!   retries — a later success clears the latch (recovery is automatic). `FromNth` arming models
//!   "disk stays full"
//! - `blob_write_nospace` — `blob::device_write` — `StorageFull`-kind write refusal, no byte lands
//!   (M4-S21, ADR-0063 D4): the extent is abandoned typed (`DISKFULL` at the caller), never latched
//!   —
//!   the next attempt is its own recovery probe
//! - `replay_settle_read_fail` — `BootFlush::read_key_window` (the boot settle read of a cold
//!   record's key window, ADR-0174 D3) — typed I/O error on the held handle: the boot refuses
//!   typed, naming the namespace and the address; no boundary or cursor passed the unread record
//!   and a `DEL` has changed nothing
//! - `dir_listing_open_fail` — `MemFs::open_listing` and `SimDisk::open_listing` (the in-memory
//!   and simulated tiers' streams, ADR-0202 D5) — the registry's injected error from the open:
//!   every recovery consumer of a listing refuses the boot typed, as a listing error does; the std
//!   tier's errors are the kernel's
//! - `dir_listing_next_fail` — the same tiers' `next_batch` — the injected error from a batch, the
//!   batch left holding no name: the consumer refuses the boot typed, its stream dropped
//! - `ckpt_create_fail` — `SimDisk::create_meta` and `SimDisk::create_meta_direct` on a
//!   checkpoint's staging name (`ckpt-NNNNNN.ick.new`), before the file exists — typed I/O error
//!   with no file left (`EMFILE` or `ENOSPC` at the open): the walk aborts as on any failed create
//!   and publishes nothing, and the automatic trigger's next walk publishes. It fires in the
//!   simulated disk only, whose call log records each refusal beside the creates that succeed, so
//!   an oracle matches every attempt to a create
//! - `ckpt_commit_seal_cut` — the swap's gate (`ManifestCell::swap_slice`) and the seam drive's
//!   commit seal (`TieredTable::flush_commit_seal`), after a commit's last seal barrier and
//!   before its unit is written — stands in for process death (ADR-0247 D7): the sealed files
//!   are un-named, the unit before is the open's, and the open removes them
//!
//! **Torn-prefix physics (F-L04-14, ADR-0119 A1).** Every point that
//! lands a prefix (`*_torn_frame`, `*_short_write`) lands it on the
//! 512 B sector grid as whole 4 KiB blocks (`tier::write_torn_prefix`;
//! byte-granular only on a packed `Buffered` segment): the sectors
//! beyond the tear keep their prior on-device content. A sub-block
//! prefix is refused `EINVAL` by an `O_DIRECT` fd and asserted by the
//! sim on a `Direct` inode — the points once wrote one and never
//! injected on the default tier mode. `tier_footer_torn` lands the
//! whole footer block with its CRC cover torn (the probe's CRC-refuse
//! input).
//!
//! The reactor-tier analogs (driver `LogWrite`/`Fdatasync` failures) are
//! injected by the scripted driver today and by the M2-S18 sim disk,
//! which consumes this same registry for power-cut scheduling.

use std::io;

pub const LOG_APPEND_SHORT_WRITE: &str = "log_append_short_write";
pub const TORN_FRAME: &str = "torn_frame";
pub const FSYNC_ERR: &str = "fsync_err";
pub const MANIFEST_RENAME_FAIL: &str = "manifest_rename_fail";
pub const DIR_FSYNC_FAIL: &str = "dir_fsync_fail";
pub const POWER_CUT_AFTER_SEAL: &str = "power_cut_after_seal";
pub const PREALLOC_NO_SPACE: &str = "prealloc_no_space";
pub const RECYCLE_OPEN_FAIL: &str = "recycle_open_fail";
pub const TIER_SHORT_WRITE: &str = "tier_short_write";
pub const TIER_TORN_FRAME: &str = "tier_torn_frame";
pub const TIER_FSYNC_ERR: &str = "tier_fsync_err";
pub const TIER_FOOTER_TORN: &str = "tier_footer_torn";
pub const TIER_UNLINK_FAIL: &str = "tier_unlink_fail";
pub const TIER_DIR_OPEN_FAIL: &str = "tier_dir_open_fail";
pub const TIER_CREATE_FAIL: &str = "tier_create_fail";
pub const TIER_CREATE_POST_FAIL: &str = "tier_create_post_fail";
pub const TIER_OPEN_FAIL: &str = "tier_open_fail";
pub const TIER_DIR_SYNC_FAIL: &str = "tier_dir_sync_fail";
pub const TIER_CLOSE_FAIL: &str = "tier_close_fail";
pub const BLOB_SHORT_WRITE: &str = "blob_short_write";
pub const BLOB_FSYNC_ERR: &str = "blob_fsync_err";
pub const BLOB_UNLINK_FAIL: &str = "blob_unlink_fail";
pub const TIER_WRITE_NOSPACE: &str = "tier_write_nospace";
pub const BLOB_WRITE_NOSPACE: &str = "blob_write_nospace";
pub const REPLAY_SETTLE_READ_FAIL: &str = "replay_settle_read_fail";
pub const DIR_LISTING_OPEN_FAIL: &str = "dir_listing_open_fail";
pub const DIR_LISTING_NEXT_FAIL: &str = "dir_listing_next_fail";
pub const CKPT_CREATE_FAIL: &str = "ckpt_create_fail";
pub const CKPT_COMMIT_SEAL_CUT: &str = "ckpt_commit_seal_cut";

/// Inventory for the CI coverage check and the S18 sim-disk scheduler.
pub const ALL: &[&str] = &[
    LOG_APPEND_SHORT_WRITE,
    TORN_FRAME,
    FSYNC_ERR,
    MANIFEST_RENAME_FAIL,
    DIR_FSYNC_FAIL,
    POWER_CUT_AFTER_SEAL,
    PREALLOC_NO_SPACE,
    RECYCLE_OPEN_FAIL,
    TIER_SHORT_WRITE,
    TIER_TORN_FRAME,
    TIER_FSYNC_ERR,
    TIER_FOOTER_TORN,
    TIER_UNLINK_FAIL,
    TIER_DIR_OPEN_FAIL,
    TIER_CREATE_FAIL,
    TIER_CREATE_POST_FAIL,
    TIER_OPEN_FAIL,
    TIER_DIR_SYNC_FAIL,
    TIER_CLOSE_FAIL,
    BLOB_SHORT_WRITE,
    BLOB_FSYNC_ERR,
    BLOB_UNLINK_FAIL,
    TIER_WRITE_NOSPACE,
    BLOB_WRITE_NOSPACE,
    REPLAY_SETTLE_READ_FAIL,
    DIR_LISTING_OPEN_FAIL,
    DIR_LISTING_NEXT_FAIL,
    CKPT_CREATE_FAIL,
    CKPT_COMMIT_SEAL_CUT,
];

/// The injected error a firing point surfaces (named, greppable).
pub(crate) fn injected(point: &'static str) -> io::Error {
    io::Error::other(format!("injected fault: {point}"))
}

/// The injected ENOSPC a `*_nospace` point surfaces — `StorageFull`
/// kind, so the M4-S21 classifiers key on exactly what a real device
/// returns (`fs.rs` injects the same kind).
pub(crate) fn injected_nospace(point: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::StorageFull, format!("injected fault: {point}"))
}
